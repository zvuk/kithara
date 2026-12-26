use std::{
    fmt::Display,
    fs::{self, OpenOptions, Permissions},
    hash::{DefaultHasher, Hash, Hasher},
    io::Write,
    os::unix::fs::PermissionsExt,
    path::PathBuf,
};

use kithara::platform::{
    CancelToken, thread,
    tokio::{
        self,
        sync::{
            mpsc::{self as tokio_mpsc, UnboundedReceiver, UnboundedSender},
            oneshot,
        },
        task::{self, JoinHandle},
    },
};
use tempfile::Builder;
use tracing::warn;
use url::Url;
use zbus::{Connection, connection::Builder as ConnectionBuilder};

use super::{
    super::bridge::{
        MediaAdapterError, MediaRemoteEvent, MediaSessionAdapter, ProjectedMediaState,
    },
    mpris::{MprisPlayer, MprisRoot, secs_to_us},
};
use crate::gui::LoopSpawner;

mod consts {
    pub(super) const MPRIS_PATH: &str = "/org/mpris/MediaPlayer2";
}

fn detect_image_ext(bytes: &[u8]) -> &'static str {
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

enum BusCmd {
    Publish(Box<ProjectedMediaState>, Option<String>),
    RefreshPosition(f64),
    Stop,
}

fn backend_err(error: impl Display) -> MediaAdapterError {
    error.to_string()
}

pub(crate) struct LinuxMprisAdapter {
    artwork: Option<PathBuf>,
    artwork_dir: Option<tempfile::TempDir>,
    thread: Option<thread::JoinHandle<()>>,
    commands: UnboundedSender<BusCmd>,
}

impl LinuxMprisAdapter {
    pub(crate) async fn new(
        remote: UnboundedSender<MediaRemoteEvent>,
        cancel: CancelToken,
        spawner: LoopSpawner,
    ) -> Result<Self, MediaAdapterError> {
        let (commands, command_rx) = tokio_mpsc::unbounded_channel();
        let (ready_tx, ready_rx) = oneshot::channel::<Result<(), MediaAdapterError>>();
        let thread = spawner(
            "kithara-mpris",
            Box::new(move |started| {
                let ready_tx = match started {
                    Ok(()) => ready_tx,
                    Err(error) => {
                        let _ = ready_tx.send(Err(backend_err(error)));
                        return Box::pin(std::future::ready(()))
                            as std::pin::Pin<Box<dyn Future<Output = ()> + Send>>;
                    }
                };
                Box::pin(serve_mpris(remote, cancel, command_rx, ready_tx))
                    as std::pin::Pin<Box<dyn Future<Output = ()> + Send>>
            }),
        );
        match ready_rx.await {
            Ok(Ok(())) => Ok(Self {
                artwork: None,
                artwork_dir: None,
                thread: Some(thread),
                commands,
            }),
            Ok(Err(error)) => {
                drop(thread);
                Err(error)
            }
            Err(_) => {
                drop(thread);
                Err(backend_err("mpris thread stopped"))
            }
        }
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
            let tmp_dir = Builder::new()
                .prefix("kithara-mpris-")
                .permissions(Permissions::from_mode(0o700))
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
        Url::from_file_path(&dest)
            .map(|u| Some(u.to_string()))
            .map_err(|()| backend_err(format!("invalid cover path: {}", dest.display())))
    }
}

impl MediaSessionAdapter for LinuxMprisAdapter {
    fn publish(&mut self, state: &ProjectedMediaState) -> Result<(), MediaAdapterError> {
        let art_url = match self.sync_artwork(state) {
            Ok(url) => url,
            Err(error) => {
                warn!(%error, "Linux MPRIS artwork sync failed; publishing without cover");
                None
            }
        };
        self.commands
            .send(BusCmd::Publish(Box::new(state.clone()), art_url))
            .map_err(|_| backend_err("mpris task stopped"))
    }

    fn refresh_position(&mut self, position_secs: f64) -> Result<(), MediaAdapterError> {
        self.commands
            .send(BusCmd::RefreshPosition(position_secs))
            .map_err(|_| backend_err("mpris task stopped"))
    }

    fn shutdown(&mut self) -> Option<JoinHandle<()>> {
        let _ = self.commands.send(BusCmd::Stop);
        self.artwork = None;
        self.artwork_dir = None;
        let thread = self.thread.take()?;
        Some(task::spawn_blocking(move || {
            let _ = thread.join();
        }))
    }
}

impl Drop for LinuxMprisAdapter {
    fn drop(&mut self) {
        let _ = self.commands.send(BusCmd::Stop);
    }
}

async fn serve_mpris(
    remote: UnboundedSender<MediaRemoteEvent>,
    cancel: CancelToken,
    commands: UnboundedReceiver<BusCmd>,
    ready: oneshot::Sender<Result<(), MediaAdapterError>>,
) {
    const MPRIS_NAME: &str = "org.mpris.MediaPlayer2.kithara";
    let builder = ConnectionBuilder::session()
        .name(MPRIS_NAME)
        .serve_at(consts::MPRIS_PATH, MprisRoot)
        .serve_at(consts::MPRIS_PATH, MprisPlayer::new(remote));
    let connection = tokio::select! {
        biased;
        () = cancel.cancelled() => {
            let _ = ready.send(Err(backend_err("mpris connect cancelled")));
            return;
        }
        res = builder.build() => match res {
            Ok(connection) => connection,
            Err(error) => {
                let _ = ready.send(Err(backend_err(error)));
                return;
            }
        },
    };
    if ready.send(Ok(())).is_err() {
        let _ = connection.close().await;
        return;
    }
    run_bus(connection, cancel, commands).await;
}

async fn run_bus(
    connection: Connection,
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
                Some(BusCmd::RefreshPosition(position_secs)) => {
                    tokio::select! {
                        biased;
                        () = cancel.cancelled() => break,
                        result = apply_position_refresh(&connection, position_secs) => {
                            if let Err(e) = result {
                                warn!(%e, "mpris position refresh failed");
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
    connection: &Connection,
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

async fn apply_position_refresh(connection: &Connection, position_secs: f64) -> zbus::Result<()> {
    let iface = connection
        .object_server()
        .interface::<_, MprisPlayer>(consts::MPRIS_PATH)
        .await?;
    iface.get_mut().await.position_us = secs_to_us(position_secs);
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::fs;

    use ::kithara::{host::DeckId, platform::sync::Arc};
    use kithara_test_utils::kithara;

    use super::{BusCmd, LinuxMprisAdapter, ProjectedMediaState, UnboundedReceiver, tokio_mpsc};
    use crate::media_session::bridge::{MediaMetadata, MediaSessionAdapter, PlaybackStatus};

    const PNG_MAGIC: &[u8] = b"\x89PNG\r\n\x1a\n";

    fn channel_adapter() -> (LinuxMprisAdapter, UnboundedReceiver<BusCmd>) {
        let (commands, rx) = tokio_mpsc::unbounded_channel();
        (
            LinuxMprisAdapter {
                artwork: None,
                artwork_dir: None,
                thread: None,
                commands,
            },
            rx,
        )
    }

    fn projected(artwork_digest: u64) -> ProjectedMediaState {
        ProjectedMediaState {
            deck_id: DeckId::allocate().expect("deck id"),
            metadata: MediaMetadata {
                artwork: Some(Arc::new(PNG_MAGIC.to_vec())),
                artwork_digest: Some(artwork_digest),
                title: "track".to_owned(),
                ..MediaMetadata::default()
            },
            track_key: Some((0xabc, 1, 0)),
            status: PlaybackStatus::Playing,
            position_secs: 1.0,
            rate: 1.0,
            seek_seq: 0,
        }
    }

    fn published_art_url(rx: &mut UnboundedReceiver<BusCmd>) -> Option<String> {
        match rx.try_recv().expect("publish command") {
            BusCmd::Publish(_, art_url) => art_url,
            BusCmd::RefreshPosition(_) | BusCmd::Stop => panic!("expected publish"),
        }
    }

    #[kithara::test]
    fn published_cover_exists_until_shutdown() {
        let (mut adapter, mut rx) = channel_adapter();
        adapter.publish(&projected(1)).expect("publish");
        let uri = published_art_url(&mut rx).expect("cover URI");
        assert!(uri.starts_with("file://"));
        let path = super::Url::parse(&uri)
            .expect("file URI")
            .to_file_path()
            .expect("cover path");
        assert_eq!(fs::read(&path).expect("cover"), PNG_MAGIC);
        assert!(adapter.shutdown().is_none());
        assert!(!path.exists());
    }

    #[kithara::test]
    fn artwork_write_failure_still_publishes_without_cover() {
        let (mut adapter, mut rx) = channel_adapter();
        adapter
            .publish(&projected(1))
            .expect("first publish with cover");
        assert!(
            published_art_url(&mut rx)
                .expect("cover url")
                .starts_with("file:")
        );

        let dir = adapter.artwork_dir.as_ref().expect("artwork dir").path();
        let blocked = dir.join("cover-0000000000000002.png.tmp");
        fs::create_dir(&blocked).expect("block cover tmp path");

        adapter
            .publish(&projected(2))
            .expect("metadata publish after artwork failure");
        assert_eq!(published_art_url(&mut rx), None);
    }
}
