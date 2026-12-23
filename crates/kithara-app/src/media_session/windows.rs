use std::io::Cursor;

use image::{ImageFormat, ImageReader};
use kithara::platform::sync::Mutex;
use tracing::warn;

use super::bridge::{MediaAdapterError, ProjectedMediaState, TrackKey};

pub(crate) fn transcode_webp_to_png(bytes: &[u8]) -> Result<Vec<u8>, MediaAdapterError> {
    let image = ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|e| e.to_string())?
        .decode()
        .map_err(|e| e.to_string())?;
    let mut png = Vec::new();
    image
        .write_to(&mut Cursor::new(&mut png), ImageFormat::Png)
        .map_err(|e| e.to_string())?;
    Ok(png)
}

pub(crate) trait SmtcBackend {
    fn clear_thumbnail(&mut self) -> Result<(), MediaAdapterError>;
    fn set_metadata(&mut self, state: &ProjectedMediaState) -> Result<(), MediaAdapterError>;
    fn set_thumbnail_png(&mut self, png_bytes: &[u8]) -> Result<(), MediaAdapterError>;
    fn update(&mut self) -> Result<(), MediaAdapterError>;
}

pub(crate) fn publish_smtc<B: SmtcBackend>(
    backend: &mut B,
    state: &ProjectedMediaState,
    quiet: bool,
) -> Result<bool, MediaAdapterError> {
    backend.set_metadata(state)?;
    if let Some(artwork) = &state.metadata.artwork {
        let png = if artwork.starts_with(&[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a]) {
            Ok(artwork.to_vec())
        } else {
            transcode_webp_to_png(artwork)
        };
        match png {
            Ok(png) => match backend.set_thumbnail_png(&png) {
                Ok(()) => match backend.update() {
                    Ok(()) => return Ok(true),
                    Err(error) => {
                        if !quiet {
                            warn!(%error, "Windows SMTC artwork rejected; publishing without cover");
                        }
                    }
                },
                Err(error) => {
                    if !quiet {
                        warn!(%error, "Windows SMTC artwork rejected; publishing without cover");
                    }
                }
            },
            Err(error) => {
                if !quiet {
                    warn!(%error, "Windows SMTC artwork transcode failed; publishing without cover");
                }
            }
        }
    }
    backend.clear_thumbnail()?;
    backend.update()?;
    Ok(false)
}

pub(crate) fn publish_smtc_session<B: SmtcBackend>(
    backend: &mut B,
    published_track_key: &Mutex<Option<TrackKey>>,
    last_artwork_digest: &mut Option<u64>,
    warned_artwork_digest: &mut Option<u64>,
    state: &ProjectedMediaState,
) -> Result<(), MediaAdapterError> {
    let reuse_artwork = state.metadata.artwork.is_some()
        && state.metadata.artwork_digest.is_some()
        && state.metadata.artwork_digest == *last_artwork_digest;
    if reuse_artwork {
        backend.set_metadata(state)?;
        backend.update()?;
    } else {
        let quiet = state.metadata.artwork_digest.is_some()
            && state.metadata.artwork_digest == *warned_artwork_digest;
        if publish_smtc(backend, state, quiet)? {
            *last_artwork_digest = state
                .metadata
                .artwork
                .as_ref()
                .and(state.metadata.artwork_digest);
        } else {
            *last_artwork_digest = None;
            if !quiet && state.metadata.artwork.is_some() {
                *warned_artwork_digest = state.metadata.artwork_digest;
            }
        }
    }
    *published_track_key.lock() = state.track_key;
    Ok(())
}

#[cfg(target_os = "windows")]
mod smtc {
    use std::fmt::Display;

    use kithara::platform::{
        sync::{Arc, Mutex},
        tokio::{sync::mpsc::UnboundedSender, task::JoinHandle},
    };
    use num_traits::cast::AsPrimitive;
    use windows::{
        Foundation::{TimeSpan, TypedEventHandler},
        Media::{
            MediaPlaybackStatus, MediaPlaybackType, Playback::MediaPlayer,
            PlaybackPositionChangeRequestedEventArgs, SystemMediaTransportControls,
            SystemMediaTransportControlsButton as SmtcBtn,
            SystemMediaTransportControlsButtonPressedEventArgs as SmtcBtnArgs,
            SystemMediaTransportControlsTimelineProperties,
        },
        Storage::Streams::{DataWriter, InMemoryRandomAccessStream, RandomAccessStreamReference},
        core::{HSTRING, Ref},
    };

    use super::{
        super::bridge::{
            MediaAdapterError, MediaRemoteEvent, MediaSessionAdapter, PlaybackStatus,
            ProjectedMediaState, TrackKey,
        },
        SmtcBackend, publish_smtc_session,
    };
    use crate::engine::DeckCmd;

    mod consts {
        pub(super) const TICKS_PER_SEC: f64 = 10_000_000.0;
    }

    fn win_err(error: impl Display) -> MediaAdapterError {
        error.to_string()
    }

    /// Windows `SystemMediaTransportControls` media-session adapter.
    pub(crate) struct WindowsSmtcAdapter {
        published_track_key: Arc<Mutex<Option<TrackKey>>>,
        player: MediaPlayer,
        button_token: Option<i64>,
        last_artwork_digest: Option<u64>,
        warned_artwork_digest: Option<u64>,
        seek_token: Option<i64>,
        thumbnail_stream: Option<InMemoryRandomAccessStream>,
        controls: SystemMediaTransportControls,
    }

    impl WindowsSmtcAdapter {
        pub(crate) fn new(
            remote: UnboundedSender<MediaRemoteEvent>,
        ) -> Result<Self, MediaAdapterError> {
            let player = MediaPlayer::new().map_err(win_err)?;
            player
                .CommandManager()
                .and_then(|m| m.SetIsEnabled(false))
                .map_err(win_err)?;
            let controls = player.SystemMediaTransportControls().map_err(win_err)?;
            controls.SetIsEnabled(true).map_err(win_err)?;
            controls.SetIsPlayEnabled(true).map_err(win_err)?;
            controls.SetIsPauseEnabled(true).map_err(win_err)?;
            controls.SetIsStopEnabled(true).map_err(win_err)?;
            controls.SetIsNextEnabled(true).map_err(win_err)?;
            controls.SetIsPreviousEnabled(true).map_err(win_err)?;

            let button_remote = remote.clone();
            let handler = TypedEventHandler::<SystemMediaTransportControls, SmtcBtnArgs>::new(
                move |_, args: Ref<SmtcBtnArgs>| {
                    if let Some(args) = args.as_ref()
                        && let Ok(button) = args.Button()
                    {
                        let event = match button {
                            SmtcBtn::Play => Some(MediaRemoteEvent::Deck(DeckCmd::Play)),
                            SmtcBtn::Pause => Some(MediaRemoteEvent::Deck(DeckCmd::Pause)),
                            SmtcBtn::Stop => Some(MediaRemoteEvent::Deck(DeckCmd::Stop)),
                            SmtcBtn::Next => Some(MediaRemoteEvent::Deck(DeckCmd::Next)),
                            SmtcBtn::Previous => Some(MediaRemoteEvent::Deck(DeckCmd::Prev)),
                            _ => None,
                        };
                        if let Some(event) = event {
                            let _ = button_remote.send(event);
                        }
                    }
                    Ok(())
                },
            );
            let button_token = controls.ButtonPressed(&handler).map_err(win_err)?;

            let published_track_key = Arc::new(Mutex::new(None));
            let seek_track_key = Arc::clone(&published_track_key);
            let seek_handler = TypedEventHandler::<
                SystemMediaTransportControls,
                PlaybackPositionChangeRequestedEventArgs,
            >::new(
                move |_, args: Ref<PlaybackPositionChangeRequestedEventArgs>| {
                    if let Some(args) = args.as_ref()
                        && let Ok(pos) = args.RequestedPlaybackPosition()
                        && let Some(key) = *seek_track_key.lock()
                    {
                        let _ = remote.send(MediaRemoteEvent::Seek {
                            anchor: Some(key),
                            seconds: ticks_to_secs(pos.Duration),
                        });
                    }
                    Ok(())
                },
            );
            let seek_token = controls
                .PlaybackPositionChangeRequested(&seek_handler)
                .map_err(win_err)?;

            Ok(Self {
                published_track_key,
                player,
                button_token: Some(button_token),
                last_artwork_digest: None,
                warned_artwork_digest: None,
                seek_token: Some(seek_token),
                thumbnail_stream: None,
                controls,
            })
        }
    }

    impl SmtcBackend for WindowsSmtcAdapter {
        fn clear_thumbnail(&mut self) -> Result<(), MediaAdapterError> {
            self.controls
                .DisplayUpdater()
                .and_then(|u| u.SetThumbnail(None::<&RandomAccessStreamReference>))
                .map_err(win_err)?;
            self.thumbnail_stream = None;
            Ok(())
        }

        fn set_metadata(&mut self, state: &ProjectedMediaState) -> Result<(), MediaAdapterError> {
            let status = match state.status {
                PlaybackStatus::Playing => MediaPlaybackStatus::Playing,
                PlaybackStatus::Paused => MediaPlaybackStatus::Paused,
                PlaybackStatus::Waiting => MediaPlaybackStatus::Changing,
                PlaybackStatus::Stopped => MediaPlaybackStatus::Stopped,
            };
            self.controls.SetPlaybackStatus(status).map_err(win_err)?;
            self.controls
                .SetPlaybackRate(state.elapsed_rate())
                .map_err(win_err)?;

            let updater = self.controls.DisplayUpdater().map_err(win_err)?;
            updater.SetType(MediaPlaybackType::Music).map_err(win_err)?;
            let music = updater.MusicProperties().map_err(win_err)?;
            music
                .SetTitle(&HSTRING::from(state.metadata.title.as_str()))
                .map_err(win_err)?;
            music
                .SetArtist(&HSTRING::from(
                    state.metadata.artist.as_deref().unwrap_or_default(),
                ))
                .map_err(win_err)?;
            music
                .SetAlbumTitle(&HSTRING::from(
                    state.metadata.album.as_deref().unwrap_or_default(),
                ))
                .map_err(win_err)?;
            update_timeline(&self.controls, state)
        }

        fn set_thumbnail_png(&mut self, png_bytes: &[u8]) -> Result<(), MediaAdapterError> {
            let stream = InMemoryRandomAccessStream::new().map_err(win_err)?;
            let writer = DataWriter::CreateDataWriter(&stream).map_err(win_err)?;
            writer.WriteBytes(png_bytes).map_err(win_err)?;
            writer
                .StoreAsync()
                .and_then(|op| op.get())
                .map_err(win_err)?;
            writer
                .FlushAsync()
                .and_then(|op| op.get())
                .map_err(win_err)?;
            let _ = writer.DetachStream();
            stream.Seek(0).map_err(win_err)?;
            let thumb = RandomAccessStreamReference::CreateFromStream(&stream).map_err(win_err)?;
            self.controls
                .DisplayUpdater()
                .and_then(|u| u.SetThumbnail(&thumb))
                .map_err(win_err)?;
            self.thumbnail_stream = Some(stream);
            Ok(())
        }

        fn update(&mut self) -> Result<(), MediaAdapterError> {
            self.controls
                .DisplayUpdater()
                .map_err(win_err)?
                .Update()
                .map_err(win_err)
        }
    }

    impl MediaSessionAdapter for WindowsSmtcAdapter {
        fn publish(&mut self, state: &ProjectedMediaState) -> Result<(), MediaAdapterError> {
            let published_track_key = Arc::clone(&self.published_track_key);
            let mut last_artwork_digest = self.last_artwork_digest;
            let mut warned_artwork_digest = self.warned_artwork_digest;
            let result = publish_smtc_session(
                self,
                &published_track_key,
                &mut last_artwork_digest,
                &mut warned_artwork_digest,
                state,
            );
            self.last_artwork_digest = last_artwork_digest;
            self.warned_artwork_digest = warned_artwork_digest;
            result
        }

        fn shutdown(&mut self) -> Option<JoinHandle<()>> {
            *self.published_track_key.lock() = None;
            self.last_artwork_digest = None;
            self.warned_artwork_digest = None;
            let _ = self
                .button_token
                .take()
                .map(|t| self.controls.RemoveButtonPressed(t));
            let _ = self
                .seek_token
                .take()
                .map(|t| self.controls.RemovePlaybackPositionChangeRequested(t));
            if let Ok(u) = self.controls.DisplayUpdater() {
                let _ = (u.ClearAll(), u.Update());
            }
            let _ = self.controls.SetPlaybackStatus(MediaPlaybackStatus::Closed);
            let _ = self.controls.SetIsEnabled(false);
            self.thumbnail_stream = None;
            let _ = self.player.Close();
            None
        }
    }

    impl Drop for WindowsSmtcAdapter {
        fn drop(&mut self) {
            let _ = self.shutdown();
        }
    }

    fn update_timeline(
        controls: &SystemMediaTransportControls,
        state: &ProjectedMediaState,
    ) -> Result<(), MediaAdapterError> {
        let timeline = SystemMediaTransportControlsTimelineProperties::new().map_err(win_err)?;
        let pos = secs_to_ticks(state.position_secs);
        let dur = secs_to_ticks(state.metadata.duration_secs.unwrap_or(0.0));
        timeline
            .SetStartTime(TimeSpan { Duration: 0 })
            .map_err(win_err)?;
        timeline
            .SetMinSeekTime(TimeSpan { Duration: 0 })
            .map_err(win_err)?;
        timeline
            .SetPosition(TimeSpan { Duration: pos })
            .map_err(win_err)?;
        timeline
            .SetEndTime(TimeSpan { Duration: dur })
            .map_err(win_err)?;
        timeline
            .SetMaxSeekTime(TimeSpan { Duration: dur })
            .map_err(win_err)?;
        controls
            .UpdateTimelineProperties(&timeline)
            .map_err(win_err)
    }

    fn secs_to_ticks(secs: f64) -> i64 {
        if secs.is_finite() {
            (secs.max(0.0) * consts::TICKS_PER_SEC).round().as_()
        } else {
            0
        }
    }

    fn ticks_to_secs(ticks: i64) -> f64 {
        let ticks: f64 = ticks.as_();
        ticks / consts::TICKS_PER_SEC
    }
}

#[cfg(target_os = "windows")]
pub(crate) use smtc::WindowsSmtcAdapter;

#[cfg(test)]
mod tests {
    use ::kithara::{host::DeckId, platform::sync::Arc};
    use kithara_test_utils::kithara;

    use super::{
        super::bridge::{MediaMetadata, PlaybackStatus},
        MediaAdapterError, Mutex, ProjectedMediaState, SmtcBackend, TrackKey, publish_smtc_session,
    };

    const PNG_MAGIC: &[u8] = b"\x89PNG\r\n\x1a\n";

    struct MockSmtcBackend {
        fail_metadata: bool,
        fail_update: bool,
    }

    impl SmtcBackend for MockSmtcBackend {
        fn clear_thumbnail(&mut self) -> Result<(), MediaAdapterError> {
            Ok(())
        }

        fn set_metadata(&mut self, _: &ProjectedMediaState) -> Result<(), MediaAdapterError> {
            if self.fail_metadata {
                Err("synthetic metadata error".to_owned())
            } else {
                Ok(())
            }
        }

        fn set_thumbnail_png(&mut self, png_bytes: &[u8]) -> Result<(), MediaAdapterError> {
            assert!(png_bytes.starts_with(PNG_MAGIC));
            Ok(())
        }

        fn update(&mut self) -> Result<(), MediaAdapterError> {
            if self.fail_update {
                Err("synthetic update error".to_owned())
            } else {
                Ok(())
            }
        }
    }

    fn projected(track_key: TrackKey, artwork_digest: Option<u64>) -> ProjectedMediaState {
        ProjectedMediaState {
            deck_id: DeckId::allocate().expect("deck id"),
            metadata: MediaMetadata {
                artwork: artwork_digest.map(|_| Arc::new(PNG_MAGIC.to_vec())),
                artwork_digest,
                title: "track".to_owned(),
                ..MediaMetadata::default()
            },
            track_key: Some(track_key),
            status: PlaybackStatus::Playing,
            position_secs: 1.0,
            rate: 1.0,
            seek_seq: 0,
        }
    }

    #[kithara::test]
    fn failed_smtc_publish_keeps_previous_track_anchor() {
        let published_track_key = Mutex::new(None);
        let mut last_artwork_digest = None;
        let mut warned_artwork_digest = None;
        let mut backend = MockSmtcBackend {
            fail_metadata: false,
            fail_update: false,
        };
        let first = projected((1, 1, 0), None);
        publish_smtc_session(
            &mut backend,
            &published_track_key,
            &mut last_artwork_digest,
            &mut warned_artwork_digest,
            &first,
        )
        .expect("first publish");
        assert_eq!(*published_track_key.lock(), Some((1, 1, 0)));

        backend.fail_metadata = true;
        let second = projected((2, 1, 0), None);
        publish_smtc_session(
            &mut backend,
            &published_track_key,
            &mut last_artwork_digest,
            &mut warned_artwork_digest,
            &second,
        )
        .expect_err("failed publish");
        assert_eq!(*published_track_key.lock(), Some((1, 1, 0)));
    }

    #[kithara::test]
    fn failed_smtc_artwork_reuse_keeps_previous_track_anchor() {
        let published_track_key = Mutex::new(None);
        let mut last_artwork_digest = None;
        let mut warned_artwork_digest = None;
        let mut backend = MockSmtcBackend {
            fail_metadata: false,
            fail_update: false,
        };
        let first = projected((1, 1, 0), Some(7));
        publish_smtc_session(
            &mut backend,
            &published_track_key,
            &mut last_artwork_digest,
            &mut warned_artwork_digest,
            &first,
        )
        .expect("first publish");
        assert_eq!(last_artwork_digest, Some(7));

        backend.fail_update = true;
        let second = projected((2, 1, 0), Some(7));
        publish_smtc_session(
            &mut backend,
            &published_track_key,
            &mut last_artwork_digest,
            &mut warned_artwork_digest,
            &second,
        )
        .expect_err("failed reuse publish");
        assert_eq!(*published_track_key.lock(), Some((1, 1, 0)));
        assert_eq!(last_artwork_digest, Some(7));
    }
}
