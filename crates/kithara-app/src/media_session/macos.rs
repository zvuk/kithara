use std::ptr::NonNull;

use block2::RcBlock;
use kithara::platform::{
    CancelToken,
    sync::{Arc, Mutex},
    tokio::sync::mpsc::UnboundedSender,
};
use objc2::{AnyThread, Message, rc::Retained, runtime::AnyObject};
use objc2_app_kit::NSImage;
use objc2_foundation::{NSData, NSDictionary, NSMutableDictionary, NSNumber, NSSize, NSString};
use objc2_media_player::{
    MPChangePlaybackPositionCommandEvent, MPMediaItemArtwork, MPMediaItemPropertyAlbumTitle,
    MPMediaItemPropertyArtist, MPMediaItemPropertyArtwork, MPMediaItemPropertyPlaybackDuration,
    MPMediaItemPropertyTitle, MPNowPlayingInfoCenter, MPNowPlayingInfoPropertyElapsedPlaybackTime,
    MPNowPlayingInfoPropertyPlaybackRate, MPNowPlayingPlaybackState, MPRemoteCommand,
    MPRemoteCommandCenter, MPRemoteCommandEvent, MPRemoteCommandHandlerStatus,
};
use tracing::warn;

use super::bridge::{
    MediaAdapterError, MediaRemoteEvent, MediaSessionAdapter, PlaybackStatus, ProjectedMediaState,
    TrackKey,
};

type CommandHandler =
    RcBlock<dyn Fn(NonNull<MPRemoteCommandEvent>) -> MPRemoteCommandHandlerStatus>;
type ArtworkHandler = RcBlock<dyn Fn(NSSize) -> NonNull<NSImage>>;

struct CommandTarget {
    command: Retained<MPRemoteCommand>,
    token: Retained<AnyObject>,
    _handler: CommandHandler,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct ArtworkKey(Option<u64>, Option<TrackKey>, PlaybackStatus, u64);

type CachedArtwork = (Retained<MPMediaItemArtwork>, ArtworkHandler);

/// macOS `MPNowPlayingInfoCenter` and `MPRemoteCommandCenter` media-session adapter.
pub(crate) struct MacOsMediaAdapter {
    _cancel: CancelToken,
    targets: Vec<CommandTarget>,
    last_artwork_key: Option<ArtworkKey>,
    cached_artwork: Option<CachedArtwork>,
    published_track_key: Arc<Mutex<Option<TrackKey>>>,
}

// SAFETY: `MPNowPlayingInfoCenter` and `MPRemoteCommandCenter` are thread-safe
// MediaPlayer singletons; the `NSImage` captured by `ArtworkHandler` is never
// mutated after `initWithData`; and `MacOsMediaAdapter` is `!Sync` and owned
// exclusively by the single `MediaSessionBridge` task (`&mut self` serializes all calls).
unsafe impl Send for MacOsMediaAdapter {}

impl MacOsMediaAdapter {
    pub(crate) fn new(remote: UnboundedSender<MediaRemoteEvent>, cancel: CancelToken) -> Self {
        let mut adapter = Self {
            _cancel: cancel,
            targets: Vec::with_capacity(6),
            last_artwork_key: None,
            cached_artwork: None,
            published_track_key: Arc::new(Mutex::new(None)),
        };
        adapter.register_commands(remote);
        adapter
    }

    fn register_commands(&mut self, remote: UnboundedSender<MediaRemoteEvent>) {
        // SAFETY: `sharedCommandCenter` is the process-wide MediaPlayer singleton.
        let center = unsafe { MPRemoteCommandCenter::sharedCommandCenter() };

        // SAFETY: Command accessors return retained `MPRemoteCommand` objects.
        unsafe {
            let pairs = [
                (center.playCommand(), MediaRemoteEvent::Play),
                (center.pauseCommand(), MediaRemoteEvent::Pause),
                (center.togglePlayPauseCommand(), MediaRemoteEvent::PlayPause),
                (center.nextTrackCommand(), MediaRemoteEvent::Next),
                (center.previousTrackCommand(), MediaRemoteEvent::Previous),
            ];
            for (cmd, event) in pairs {
                self.register_simple(&cmd, remote.clone(), event);
            }
            self.register_seek(&center.changePlaybackPositionCommand(), remote);
        }
    }

    fn register_simple(
        &mut self,
        cmd: &MPRemoteCommand,
        remote: UnboundedSender<MediaRemoteEvent>,
        event: MediaRemoteEvent,
    ) {
        // SAFETY: `setEnabled` is a MediaPlayer command property write.
        unsafe { cmd.setEnabled(true) };
        let handler = RcBlock::new(move |_: NonNull<MPRemoteCommandEvent>| {
            send_status(remote.send(event).is_ok())
        });
        self.bind_handler(cmd, handler);
    }

    fn register_seek(&mut self, cmd: &MPRemoteCommand, remote: UnboundedSender<MediaRemoteEvent>) {
        // SAFETY: `setEnabled` is a MediaPlayer command property write.
        unsafe { cmd.setEnabled(true) };
        let published_track_key = Arc::clone(&self.published_track_key);
        let handler = RcBlock::new(move |event: NonNull<MPRemoteCommandEvent>| {
            // SAFETY: MediaPlayer keeps the event alive for the duration of the handler.
            let event_ref = unsafe { event.as_ref() };
            let Some(pos_event) = event_ref.downcast_ref::<MPChangePlaybackPositionCommandEvent>()
            else {
                return MPRemoteCommandHandlerStatus::CommandFailed;
            };
            // SAFETY: `positionTime` reads the live seek event.
            let position_secs = unsafe { pos_event.positionTime() };
            let ev = MediaRemoteEvent::SetPosition {
                track_key: *published_track_key.lock(),
                position_secs,
            };
            send_status(remote.send(ev).is_ok())
        });
        self.bind_handler(cmd, handler);
    }

    fn bind_handler(&mut self, cmd: &MPRemoteCommand, handler: CommandHandler) {
        // SAFETY: `addTargetWithHandler` copies the block and returns an opaque token.
        let token = unsafe { cmd.addTargetWithHandler(&handler) };
        self.targets.push(CommandTarget {
            command: cmd.retain(),
            token,
            _handler: handler,
        });
    }

    fn resolve_artwork(
        &mut self,
        state: &ProjectedMediaState,
    ) -> Option<Retained<MPMediaItemArtwork>> {
        let key = ArtworkKey(
            state.metadata.artwork_digest,
            state.track_key,
            state.status,
            state.seek_seq,
        );
        if self.last_artwork_key != Some(key) {
            self.last_artwork_key = Some(key);
            self.cached_artwork = state
                .metadata
                .artwork
                .as_ref()
                .and_then(|bytes| build_artwork(bytes));
        }
        self.cached_artwork.as_ref().map(|(art, _)| art.clone())
    }
}

impl MediaSessionAdapter for MacOsMediaAdapter {
    fn publish(&mut self, state: &ProjectedMediaState) -> Result<(), MediaAdapterError> {
        *self.published_track_key.lock() = state.track_key;
        let artwork = self.resolve_artwork(state);
        let info = NSMutableDictionary::<NSString, AnyObject>::new();

        let m = &state.metadata;
        // SAFETY: MediaPlayer property keys are immutable process-lifetime globals,
        // `defaultCenter` is the process Now Playing publisher, and `info` uses matching types.
        unsafe {
            info.insert(
                MPMediaItemPropertyTitle,
                NSString::from_str(&m.title).as_ref(),
            );
            if let Some(artist) = &m.artist {
                info.insert(
                    MPMediaItemPropertyArtist,
                    NSString::from_str(artist).as_ref(),
                );
            }
            if let Some(album) = &m.album {
                info.insert(
                    MPMediaItemPropertyAlbumTitle,
                    NSString::from_str(album).as_ref(),
                );
            }
            if let Some(dur) = m.duration_secs {
                info.insert(
                    MPMediaItemPropertyPlaybackDuration,
                    NSNumber::new_f64(dur).as_ref(),
                );
            }
            let elapsed = NSNumber::new_f64(state.position_secs.max(0.0));
            info.insert(
                MPNowPlayingInfoPropertyElapsedPlaybackTime,
                elapsed.as_ref(),
            );
            info.insert(
                MPNowPlayingInfoPropertyPlaybackRate,
                NSNumber::new_f64(state.rate).as_ref(),
            );
            if let Some(art) = artwork.as_deref() {
                info.insert(MPMediaItemPropertyArtwork, art.as_ref());
            }

            let info_dict: &NSDictionary<NSString, AnyObject> = &info;
            let center = MPNowPlayingInfoCenter::defaultCenter();
            center.setNowPlayingInfo(Some(info_dict));
            center.setPlaybackState(match state.status {
                PlaybackStatus::Playing => MPNowPlayingPlaybackState::Playing,
                PlaybackStatus::Paused | PlaybackStatus::Waiting => {
                    MPNowPlayingPlaybackState::Paused
                }
                PlaybackStatus::Stopped => MPNowPlayingPlaybackState::Stopped,
            });
        }
        Ok(())
    }

    fn shutdown(&mut self) -> Option<::kithara::platform::tokio::task::JoinHandle<()>> {
        for target in self.targets.drain(..) {
            // SAFETY: `token` was returned by this command's `addTargetWithHandler:`.
            unsafe {
                target.command.removeTarget(Some(&target.token));
                target.command.setEnabled(false);
            }
        }
        // SAFETY: Clearing Now Playing info and marking playback stopped is the shutdown contract.
        unsafe {
            let info_center = MPNowPlayingInfoCenter::defaultCenter();
            info_center.setNowPlayingInfo(None);
            info_center.setPlaybackState(MPNowPlayingPlaybackState::Stopped);
        }
        self.cached_artwork = None;
        self.last_artwork_key = None;
        *self.published_track_key.lock() = None;
        None
    }
}

fn send_status(ok: bool) -> MPRemoteCommandHandlerStatus {
    if ok {
        MPRemoteCommandHandlerStatus::Success
    } else {
        MPRemoteCommandHandlerStatus::CommandFailed
    }
}

impl Drop for MacOsMediaAdapter {
    fn drop(&mut self) {
        let _ = self.shutdown();
    }
}

fn build_artwork(bytes: &Arc<Vec<u8>>) -> Option<CachedArtwork> {
    if bytes.is_empty() {
        return None;
    }
    let data = NSData::with_bytes(bytes.as_slice());
    let Some(image) = NSImage::initWithData(NSImage::alloc(), &data) else {
        warn!("macOS NowPlaying artwork bytes could not be decoded into NSImage");
        return None;
    };
    let size = image.size();
    if size.width <= 0.0 || size.height <= 0.0 {
        warn!("macOS NowPlaying artwork has zero dimensions");
        return None;
    }
    let handler = RcBlock::new(move |_: NSSize| NonNull::from(&*image));
    // SAFETY: `handler` retains the immutable `NSImage` for the lifetime of `artwork`.
    let artwork = unsafe {
        MPMediaItemArtwork::initWithBoundsSize_requestHandler(
            MPMediaItemArtwork::alloc(),
            size,
            &handler,
        )
    };
    Some((artwork, handler))
}
