use std::ptr::NonNull;

use block2::RcBlock;
use kithara::platform::{
    sync::{Arc, Mutex},
    tokio::{sync::mpsc::UnboundedSender, task::JoinHandle},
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
use crate::engine::DeckCmd;

type CommandHandler =
    RcBlock<dyn Fn(NonNull<MPRemoteCommandEvent>) -> MPRemoteCommandHandlerStatus>;
type ArtworkHandler = RcBlock<dyn Fn(NSSize) -> NonNull<NSImage>>;

struct CommandTarget {
    _handler: CommandHandler,
    command: Retained<MPRemoteCommand>,
    token: Retained<AnyObject>,
}

type CachedArtwork = (Retained<MPMediaItemArtwork>, ArtworkHandler);

/// macOS `MPNowPlayingInfoCenter` and `MPRemoteCommandCenter` media-session adapter.
pub(crate) struct MacOsMediaAdapter {
    published_track_key: Arc<Mutex<Option<TrackKey>>>,
    cached_artwork: Option<CachedArtwork>,
    last_artwork_digest: Option<u64>,
    targets: Vec<CommandTarget>,
}

// SAFETY: `MPNowPlayingInfoCenter` and `MPRemoteCommandCenter` are thread-safe
// MediaPlayer singletons; the `NSImage` captured by `ArtworkHandler` is never
// mutated after `initWithData`; and `MacOsMediaAdapter` is `!Sync` and owned
// exclusively by the single `MediaSessionBridge` task (`&mut self` serializes all calls).
unsafe impl Send for MacOsMediaAdapter {}

impl MacOsMediaAdapter {
    pub(crate) fn new(remote: UnboundedSender<MediaRemoteEvent>) -> Self {
        let mut adapter = Self {
            published_track_key: Arc::new(Mutex::new(None)),
            cached_artwork: None,
            last_artwork_digest: None,
            targets: Vec::with_capacity(7),
        };
        adapter.register_commands(remote);
        adapter
    }

    fn bind_handler(&mut self, cmd: &MPRemoteCommand, handler: CommandHandler) {
        // SAFETY: `addTargetWithHandler` copies the block and returns an opaque token.
        let token = unsafe { cmd.addTargetWithHandler(&handler) };
        self.targets.push(CommandTarget {
            _handler: handler,
            command: cmd.retain(),
            token,
        });
    }

    fn register_commands(&mut self, remote: UnboundedSender<MediaRemoteEvent>) {
        // SAFETY: `sharedCommandCenter` is the process-wide MediaPlayer singleton.
        let center = unsafe { MPRemoteCommandCenter::sharedCommandCenter() };

        // SAFETY: Command accessors return retained `MPRemoteCommand` objects.
        unsafe {
            let pairs = [
                (center.playCommand(), DeckCmd::Play),
                (center.pauseCommand(), DeckCmd::Pause),
                (center.stopCommand(), DeckCmd::Stop),
                (center.togglePlayPauseCommand(), DeckCmd::TogglePlay),
                (center.nextTrackCommand(), DeckCmd::Next),
                (center.previousTrackCommand(), DeckCmd::Prev),
            ];
            for (cmd, deck_cmd) in pairs {
                self.register_simple(&cmd, remote.clone(), MediaRemoteEvent::Deck(deck_cmd));
            }
            self.register_seek(&center.changePlaybackPositionCommand(), remote);
        }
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
            let Some(key) = *published_track_key.lock() else {
                return MPRemoteCommandHandlerStatus::CommandFailed;
            };
            // SAFETY: `positionTime` reads the live seek event.
            let seconds = unsafe { pos_event.positionTime() };
            let ev = MediaRemoteEvent::Seek {
                anchor: Some(key),
                seconds,
            };
            send_status(remote.send(ev).is_ok())
        });
        self.bind_handler(cmd, handler);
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
            send_status(remote.send(event.clone()).is_ok())
        });
        self.bind_handler(cmd, handler);
    }

    fn resolve_artwork(
        &mut self,
        state: &ProjectedMediaState,
    ) -> Option<Retained<MPMediaItemArtwork>> {
        let digest = state.metadata.artwork_digest;
        if self.last_artwork_digest != digest {
            self.last_artwork_digest = digest;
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
                NSNumber::new_f64(state.elapsed_rate()).as_ref(),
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

    fn shutdown(&mut self) -> Option<JoinHandle<()>> {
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
        self.last_artwork_digest = None;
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
