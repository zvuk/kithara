use std::hash::{DefaultHasher, Hash, Hasher};

use kithara::{
    host::DeckId,
    platform::{
        CancelToken,
        sync::Arc,
        time::{Duration, Instant},
        tokio::{
            self,
            sync::{
                mpsc::{UnboundedReceiver, UnboundedSender},
                watch,
            },
        },
    },
    queue::{TrackEntry, TrackStatus},
};
use tracing::warn;

use crate::{
    engine::{Command, DeckCmd, DeckSnapshot, EngineSnapshot, Envelope},
    gui::wake::UiWake,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PlaybackStatus {
    Playing,
    Paused,
    Waiting,
    Stopped,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct MediaMetadata {
    pub(crate) album: Option<String>,
    pub(crate) artist: Option<String>,
    pub(crate) artwork: Option<Arc<Vec<u8>>>,
    pub(crate) artwork_digest: Option<u64>,
    pub(crate) duration_secs: Option<f64>,
    pub(crate) title: String,
}

impl PartialEq for MediaMetadata {
    fn eq(&self, other: &Self) -> bool {
        self.title == other.title
            && self.artist == other.artist
            && self.album == other.album
            && self.duration_secs == other.duration_secs
            && self.artwork_digest == other.artwork_digest
    }
}

pub(crate) type TrackKey = (u64, u64, usize);

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ProjectedMediaState {
    pub(crate) deck_id: DeckId,
    pub(crate) metadata: MediaMetadata,
    pub(crate) track_key: Option<TrackKey>,
    pub(crate) status: PlaybackStatus,
    pub(crate) position_secs: f64,
    pub(crate) rate: f64,
    pub(crate) seek_seq: u64,
}

impl ProjectedMediaState {
    pub(crate) fn elapsed_rate(&self) -> f64 {
        if self.status == PlaybackStatus::Playing {
            self.rate
        } else {
            0.0
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum MediaRemoteEvent {
    Deck(DeckCmd),
    Seek {
        anchor: Option<TrackKey>,
        seconds: f64,
    },
}

pub(crate) type MediaAdapterError = String;

pub(crate) trait MediaSessionAdapter: Send {
    fn publish(&mut self, state: &ProjectedMediaState) -> Result<(), MediaAdapterError>;

    /// Refreshes the observed consumer position without emitting an OS update.
    ///
    /// Only MPRIS needs this: its clients read `Position` directly, while macOS
    /// `NowPlaying` and Windows SMTC timelines advance from elapsed time and rate.
    fn refresh_position(&mut self, _position_secs: f64) -> Result<(), MediaAdapterError> {
        Ok(())
    }

    fn shutdown(&mut self) -> Option<tokio::task::JoinHandle<()>>;
}

#[must_use]
pub(crate) fn select_active_deck(
    snapshot: &EngineSnapshot,
    focused_deck: Option<DeckId>,
) -> Option<&DeckSnapshot> {
    let focused = focused_deck.and_then(|id| snapshot.deck(id));
    focused
        .filter(|deck| deck.playing)
        .or_else(|| snapshot.decks.iter().find(|deck| deck.playing))
        .or(focused)
        .or_else(|| snapshot.decks.first())
}

#[must_use]
pub(crate) fn project_state(
    snapshot: &EngineSnapshot,
    focused_deck: Option<DeckId>,
    cached_artwork: Option<(&Arc<Vec<u8>>, u64)>,
) -> Option<ProjectedMediaState> {
    let deck = select_active_deck(snapshot, focused_deck)?;
    let track = deck
        .current_track_index
        .and_then(|index| deck.tracks.get(index));
    let (status, rate) = playback_state(deck, track);
    Some(ProjectedMediaState {
        deck_id: deck.id,
        metadata: project_metadata(deck, track, cached_artwork),
        track_key: deck_track_key(deck),
        status,
        position_secs: deck.position,
        rate,
        seek_seq: deck.media.seek_seq,
    })
}

#[must_use]
pub(crate) fn should_publish(
    prev: Option<&ProjectedMediaState>,
    next: &ProjectedMediaState,
    elapsed: Duration,
) -> bool {
    const POSITION_JUMP_SECS: f64 = 1.5;
    let Some(prev) = prev else {
        return true;
    };
    let expected_pos = elapsed
        .as_secs_f64()
        .mul_add(prev.elapsed_rate(), prev.position_secs);
    prev.deck_id != next.deck_id
        || prev.track_key != next.track_key
        || prev.metadata != next.metadata
        || prev.status != next.status
        || prev.rate != next.rate
        || prev.seek_seq != next.seek_seq
        || (next.position_secs - expected_pos).abs() > POSITION_JUMP_SECS
}

#[derive(bon::Builder)]
pub(crate) struct MediaSessionBridge<A> {
    adapter: A,
    cancel: CancelToken,
    #[builder(skip)]
    active_deck: Option<DeckId>,
    #[builder(skip)]
    published: Option<ProjectedMediaState>,
    #[builder(skip)]
    published_at: Option<Instant>,
    #[builder(skip)]
    refreshed_position: Option<f64>,
    snapshots: watch::Receiver<Arc<EngineSnapshot>>,
    ui_wake: UiWake,
    remote_rx: UnboundedReceiver<MediaRemoteEvent>,
    commands: UnboundedSender<Envelope>,
    #[builder(default = true)]
    remote_open: bool,
    #[builder(default)]
    acked_remote_seq: u64,
}

impl<A: MediaSessionAdapter> MediaSessionBridge<A> {
    fn dispatch(&mut self, event: &MediaRemoteEvent) {
        let snapshot = Arc::clone(&self.snapshots.borrow());
        if let Some(deck) = select_active_deck(&snapshot, self.active_deck) {
            self.active_deck = Some(deck.id);
            if let Some(cmd) = deck_cmd(deck, event)
                && self
                    .commands
                    .send(Envelope {
                        command: Command::Deck { deck: deck.id, cmd },
                        seq: 0,
                    })
                    .is_err()
            {
                warn!("the engine stopped taking media-session commands");
            }
        }
        self.ui_wake.wake();
    }

    fn publish_latest(&mut self) {
        let snapshot = Arc::clone(&self.snapshots.borrow());
        let cached_artwork = self.published.as_ref().and_then(|prev| {
            Some((
                prev.metadata.artwork.as_ref()?,
                prev.metadata.artwork_digest?,
            ))
        });
        let Some(next) = project_state(&snapshot, self.active_deck, cached_artwork) else {
            return;
        };
        self.active_deck = Some(next.deck_id);
        let elapsed = self.published_at.map_or(Duration::ZERO, |at| at.elapsed());
        if should_publish(self.published.as_ref(), &next, elapsed) {
            if let Err(error) = self.adapter.publish(&next) {
                warn!(%error, "media session publish failed");
            } else {
                self.refreshed_position = Some(next.position_secs);
                self.published = Some(next);
                self.published_at = Some(Instant::now());
            }
        } else if self.refreshed_position != Some(next.position_secs) {
            match self.adapter.refresh_position(next.position_secs) {
                Ok(()) => self.refreshed_position = Some(next.position_secs),
                Err(error) => warn!(%error, "media session position refresh failed"),
            }
        }
        if snapshot.remote_seq != self.acked_remote_seq {
            self.acked_remote_seq = snapshot.remote_seq;
            self.ui_wake.wake();
        }
    }

    pub(crate) async fn run(&mut self) {
        self.acked_remote_seq = self.snapshots.borrow().remote_seq;
        self.publish_latest();
        loop {
            tokio::select! {
                biased;
                () = self.cancel.cancelled() => break,
                changed = self.snapshots.changed() => {
                    if changed.is_err() {
                        break;
                    }
                    self.publish_latest();
                }
                event = self.remote_rx.recv(), if self.remote_open => {
                    match event {
                        Some(event) => self.dispatch(&event),
                        None => self.remote_open = false,
                    }
                }
            }
        }
        if let Some(task) = self.adapter.shutdown()
            && let Err(error) = task.await
        {
            warn!(%error, "media session shutdown failed");
        }
    }
}

fn hash_of<T: Hash>(value: &T) -> u64 {
    let mut hasher = DefaultHasher::new();
    value.hash(&mut hasher);
    hasher.finish()
}

fn deck_track_key(deck: &DeckSnapshot) -> Option<TrackKey> {
    deck.current_track_index
        .map(|index| (hash_of(&deck.id), deck.media.queue_rev, index))
}

fn project_metadata(
    deck: &DeckSnapshot,
    track: Option<&TrackEntry>,
    cached_artwork: Option<(&Arc<Vec<u8>>, u64)>,
) -> MediaMetadata {
    let metadata = track.map(TrackEntry::metadata);
    let title = metadata
        .and_then(|meta| meta.title.clone())
        .filter(|title| !title.is_empty())
        .unwrap_or_else(|| deck.track_name.clone());
    let artwork = metadata.and_then(|meta| meta.artwork.clone());
    let artwork_digest = artwork.as_ref().map(|bytes| {
        cached_artwork
            .filter(|(prev, _)| Arc::ptr_eq(prev, bytes))
            .map_or_else(|| hash_of(bytes.as_ref()), |(_, digest)| digest)
    });
    MediaMetadata {
        album: metadata.and_then(|meta| meta.album.clone()),
        artist: metadata.and_then(|meta| meta.artist.clone()),
        artwork,
        artwork_digest,
        duration_secs: (deck.duration > 0.0).then_some(deck.duration),
        title,
    }
}

fn playback_state(deck: &DeckSnapshot, track: Option<&TrackEntry>) -> (PlaybackStatus, f64) {
    let waiting = track
        .is_some_and(|e| matches!(e.status, TrackStatus::Loading | TrackStatus::Slow))
        || deck.stream.busy
        || deck.stream.awaiting_ladder;
    let rate = f64::from(deck.speed);
    let rate = if rate.is_finite() && rate > 0.0 {
        rate
    } else {
        1.0
    };
    if deck.media.stopped || (!deck.playing && deck.current_track_index.is_none()) {
        (PlaybackStatus::Stopped, rate)
    } else if deck.playing && waiting {
        (PlaybackStatus::Waiting, rate)
    } else if deck.playing {
        (PlaybackStatus::Playing, rate)
    } else {
        (PlaybackStatus::Paused, rate)
    }
}

pub(super) fn deck_cmd(deck: &DeckSnapshot, event: &MediaRemoteEvent) -> Option<DeckCmd> {
    match event {
        MediaRemoteEvent::Deck(cmd) => Some(cmd.clone()),
        MediaRemoteEvent::Seek {
            anchor: Some(key),
            seconds,
        } => {
            if deck_track_key(deck) != Some(*key) {
                return None;
            }
            Some(DeckCmd::SeekPosition {
                queue_rev: deck.media.queue_rev,
                track_index: deck.current_track_index?,
                seconds: *seconds,
            })
        }
        MediaRemoteEvent::Seek {
            anchor: None,
            seconds,
        } => Some(DeckCmd::SeekBy(*seconds)),
    }
}

impl MediaSessionAdapter for Box<dyn MediaSessionAdapter> {
    fn publish(&mut self, state: &ProjectedMediaState) -> Result<(), MediaAdapterError> {
        (**self).publish(state)
    }

    fn refresh_position(&mut self, position_secs: f64) -> Result<(), MediaAdapterError> {
        (**self).refresh_position(position_secs)
    }

    fn shutdown(&mut self) -> Option<tokio::task::JoinHandle<()>> {
        (**self).shutdown()
    }
}
