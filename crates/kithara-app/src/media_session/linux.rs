mod consts {
    pub(super) const TRACK_ID_PREFIX: &str = "/io/kithara/track/";
    #[cfg(target_os = "linux")]
    pub(super) const MPRIS_PATH: &str = "/org/mpris/MediaPlayer2";
    #[cfg(target_os = "linux")]
    pub(super) const MPRIS_NAME: &str = "org.mpris.MediaPlayer2.kithara";
}

#[must_use]
pub(crate) fn format_track_id(deck_tag: u64, queue_rev: u64, idx: usize) -> String {
    let prefix = consts::TRACK_ID_PREFIX;
    format!("{prefix}{deck_tag:016x}/{queue_rev}/{idx}")
}

#[must_use]
pub(crate) fn parse_track_id(path: &str) -> Option<(u64, u64, usize)> {
    let rest = path.strip_prefix(consts::TRACK_ID_PREFIX)?;
    let mut parts = rest.split('/');
    let deck_tag = u64::from_str_radix(parts.next()?, 16).ok()?;
    let queue_rev = parts.next()?.parse().ok()?;
    let idx = parts.next()?.parse().ok()?;
    parts.next().is_none().then_some((deck_tag, queue_rev, idx))
}

#[must_use]
pub(crate) fn detect_image_ext(bytes: &[u8]) -> &'static str {
    if bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a]) {
        "png"
    } else if bytes.starts_with(&[0xff, 0xd8, 0xff]) {
        "jpg"
    } else if bytes.len() >= 12 && bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP") {
        "webp"
    } else {
        "bin"
    }
}

#[cfg(all(test, not(target_os = "linux")))]
const _: fn(&[u8]) -> &'static str = detect_image_ext;

#[cfg(target_os = "linux")]
mod adapter {
    use std::{
        fmt::Display,
        fs::{self, OpenOptions},
        hash::{DefaultHasher, Hash, Hasher},
        io::Write,
        os::unix::fs::PermissionsExt,
        path::PathBuf,
    };

    use kithara::platform::{
        CancelToken,
        tokio::{
            self,
            sync::mpsc::{self as tokio_mpsc, UnboundedReceiver, UnboundedSender},
            task::{self, JoinHandle},
        },
    };
    use tracing::warn;
    use zbus::connection;

    use super::{
        super::{
            bridge::{
                MediaAdapterError, MediaRemoteEvent, MediaSessionAdapter, ProjectedMediaState,
            },
            mpris::{MprisPlayer, MprisRoot},
        },
        consts, detect_image_ext,
    };

    enum BusCmd {
        Publish(Box<ProjectedMediaState>, Option<String>),
        Stop,
    }

    fn backend_err(error: impl Display) -> MediaAdapterError {
        MediaAdapterError::Backend(error.to_string())
    }

    pub(crate) struct LinuxMprisAdapter {
        commands: UnboundedSender<BusCmd>,
        task: Option<JoinHandle<()>>,
        artwork_dir: Option<tempfile::TempDir>,
        artwork: Option<PathBuf>,
    }

    impl LinuxMprisAdapter {
        pub(crate) async fn new(
            remote: UnboundedSender<MediaRemoteEvent>,
            cancel: CancelToken,
        ) -> Result<Self, MediaAdapterError> {
            let builder = connection::Builder::session()
                .name(consts::MPRIS_NAME)
                .serve_at(consts::MPRIS_PATH, MprisRoot)
                .serve_at(consts::MPRIS_PATH, MprisPlayer::new(remote));
            let connection = tokio::select! {
                biased;
                () = cancel.cancelled() => return Err(backend_err("mpris connect cancelled")),
                res = builder.build() => res.map_err(backend_err)?,
            };
            let (commands, command_rx) = tokio_mpsc::unbounded_channel();
            let task = task::spawn(run_bus(connection, cancel, command_rx));
            Ok(Self {
                commands,
                task: Some(task),
                artwork_dir: None,
                artwork: None,
            })
        }

        fn sync_artwork(
            &mut self,
            state: &ProjectedMediaState,
        ) -> Result<Option<String>, MediaAdapterError> {
            let Some(bytes) = state.metadata.artwork.as_ref() else {
                if let Some(path) = self.artwork.take() {
                    let _ = fs::remove_file(path);
                }
                return Ok(None);
            };
            let digest = state.metadata.artwork_digest.unwrap_or_else(|| {
                let mut h = DefaultHasher::new();
                bytes.hash(&mut h);
                h.finish()
            });
            let dir = if let Some(d) = self.artwork_dir.as_ref() {
                d.path()
            } else {
                let tmp_dir = tempfile::Builder::new()
                    .prefix("kithara-mpris-")
                    .permissions(fs::Permissions::from_mode(0o700))
                    .tempdir()
                    .map_err(backend_err)?;
                self.artwork_dir.insert(tmp_dir).path()
            };
            let base = format!("cover-{digest:016x}.{}", detect_image_ext(bytes));
            let (dest, tmp) = (dir.join(&base), dir.join(format!("{base}.tmp")));
            if self.artwork.as_ref() != Some(&dest) {
                let _ = fs::remove_file(&tmp);
                OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&tmp)
                    .and_then(|mut f| f.write_all(bytes))
                    .map_err(backend_err)?;
                fs::rename(&tmp, &dest).map_err(|e| {
                    let _ = fs::remove_file(&tmp);
                    backend_err(e)
                })?;
                if let Some(prev) = self.artwork.replace(dest.clone()) {
                    let _ = fs::remove_file(prev);
                }
            }
            url::Url::from_file_path(&dest)
                .map(|u| Some(u.to_string()))
                .map_err(|()| backend_err(format!("invalid cover path: {}", dest.display())))
        }
    }

    impl MediaSessionAdapter for LinuxMprisAdapter {
        fn publish(&mut self, state: &ProjectedMediaState) -> Result<(), MediaAdapterError> {
            let art_url = self.sync_artwork(state)?;
            self.commands
                .send(BusCmd::Publish(Box::new(state.clone()), art_url))
                .map_err(|_| backend_err("mpris task stopped"))
        }

        fn shutdown(&mut self) -> Option<JoinHandle<()>> {
            let _ = self.commands.send(BusCmd::Stop);
            self.artwork = None;
            self.artwork_dir = None;
            self.task.take()
        }
    }

    impl Drop for LinuxMprisAdapter {
        fn drop(&mut self) {
            let _ = self.shutdown();
        }
    }

    async fn run_bus(
        connection: zbus::Connection,
        cancel: CancelToken,
        mut commands: UnboundedReceiver<BusCmd>,
    ) {
        loop {
            tokio::select! {
                biased;
                () = cancel.cancelled() => break,
                cmd = commands.recv() => match cmd {
                    Some(BusCmd::Publish(state, art_url)) => {
                        tokio::select! {
                            biased;
                            () = cancel.cancelled() => break,
                            result = apply_publish(&connection, *state, art_url) => {
                                if let Err(e) = result {
                                    warn!(%e, "mpris publish failed");
                                }
                            }
                        }
                    }
                    Some(BusCmd::Stop) | None => break,
                },
            }
        }
        let _ = connection.close().await;
    }

    async fn apply_publish(
        connection: &zbus::Connection,
        state: ProjectedMediaState,
        art_url: Option<String>,
    ) -> zbus::Result<()> {
        let iface = connection
            .object_server()
            .interface::<_, MprisPlayer>(consts::MPRIS_PATH)
            .await?;
        let (status, metadata, rate, caps, seeked) = iface.get_mut().await.replace(state, art_url);
        let emitter = iface.signal_emitter();
        let player = iface.get().await;
        let pos_us = player.position_us;
        if status {
            player.playback_status_changed(emitter).await?;
        }
        if metadata {
            player.metadata_changed(emitter).await?;
        }
        if rate {
            player.rate_changed(emitter).await?;
        }
        if caps {
            player.emit_cap_changes(emitter).await?;
        }
        drop(player);
        if seeked {
            MprisPlayer::seeked(emitter, pos_us).await?;
        }
        Ok(())
    }
}

#[cfg(target_os = "linux")]
pub(crate) use adapter::LinuxMprisAdapter;
