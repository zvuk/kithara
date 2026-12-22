use std::hash::{DefaultHasher, Hash, Hasher};

use kithara::{
    host::DeckId,
    platform::{
        CancelToken,
        sync::{Arc, Mutex, Notify},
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

use crate::engine::{Command, DeckCmd, DeckSnapshot, EngineSnapshot, Envelope};

type UiWaker = Arc<dyn Fn() + Send + Sync>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PlaybackStatus {
    Playing,
    Paused,
    Waiting,
    Stopped,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct MediaMetadata {
    pub(crate) title: String,
    pub(crate) artist: Option<String>,
    pub(crate) album: Option<String>,
    pub(crate) duration_secs: Option<f64>,
    pub(crate) artwork: Option<Arc<Vec<u8>>>,
    pub(crate) artwork_digest: Option<u64>,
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
    pub(crate) track_key: Option<TrackKey>,
    pub(crate) metadata: MediaMetadata,
    pub(crate) status: PlaybackStatus,
    pub(crate) position_secs: f64,
    pub(crate) rate: f64,
    pub(crate) seek_seq: u64,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum MediaRemoteEvent {
    Play,
    Pause,
    PlayPause,
    Next,
    Previous,
    #[cfg(any(target_os = "linux", test))]
    SeekBy(f64),
    SetPosition {
        track_key: Option<TrackKey>,
        position_secs: f64,
    },
}

#[derive(Debug)]
pub(crate) enum MediaAdapterError {
    #[cfg(any(target_os = "linux", target_os = "windows", test))]
    Backend(String),
}

impl std::fmt::Display for MediaAdapterError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let _ = f;
        match *self {
            #[cfg(any(target_os = "linux", target_os = "windows", test))]
            Self::Backend(ref msg) => f.write_str(msg),
        }
    }
}

pub(crate) trait MediaSessionAdapter: Send {
    fn publish(&mut self, state: &ProjectedMediaState) -> Result<(), MediaAdapterError>;
    fn shutdown(&mut self) -> Option<tokio::task::JoinHandle<()>>;
}

#[derive(Clone, Default, fieldwork::Fieldwork)]
#[fieldwork(opt_in, get, vis = "pub(crate)")]
pub(crate) struct UiWake {
    #[field(get)]
    notify: Arc<Notify>,
    waker: Arc<Mutex<Option<UiWaker>>>,
}

impl UiWake {
    #[must_use]
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn wake(&self) {
        self.notify.notify_one();
        let callback = self.waker.lock().clone();
        if let Some(callback) = callback {
            callback();
        }
    }

    #[cfg(feature = "masonry")]
    pub(crate) fn set_waker(&self, waker: UiWaker) {
        *self.waker.lock() = Some(waker);
    }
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
        track_key: deck_track_key(deck),
        metadata: project_metadata(deck, track, cached_artwork),
        status,
        position_secs: deck.position,
        rate,
        seek_seq: deck.seek_seq,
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
    let expected_pos = elapsed.as_secs_f64().mul_add(prev.rate, prev.position_secs);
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
    snapshots: watch::Receiver<Arc<EngineSnapshot>>,
    remote_rx: UnboundedReceiver<MediaRemoteEvent>,
    commands: UnboundedSender<Envelope>,
    ui_wake: UiWake,
    cancel: CancelToken,
    #[builder(skip)]
    published: Option<ProjectedMediaState>,
    #[builder(skip)]
    published_at: Option<Instant>,
    #[builder(skip)]
    active_deck: Option<DeckId>,
    #[builder(default)]
    acked_remote_seq: u64,
    #[builder(default = true)]
    remote_open: bool,
}

impl<A: MediaSessionAdapter> MediaSessionBridge<A> {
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
                        Some(event) => self.dispatch(event),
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
                self.published = Some(next);
                self.published_at = Some(Instant::now());
            }
        }
        if snapshot.remote_seq != self.acked_remote_seq {
            self.acked_remote_seq = snapshot.remote_seq;
            self.ui_wake.wake();
        }
    }

    fn dispatch(&mut self, event: MediaRemoteEvent) {
        let snapshot = Arc::clone(&self.snapshots.borrow());
        if let Some(deck) = select_active_deck(&snapshot, self.active_deck) {
            self.active_deck = Some(deck.id);
            if let Some(cmd) = deck_cmd(deck, &event)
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
}

fn hash_of<T: Hash>(value: &T) -> u64 {
    let mut hasher = DefaultHasher::new();
    value.hash(&mut hasher);
    hasher.finish()
}

fn deck_track_key(deck: &DeckSnapshot) -> Option<TrackKey> {
    deck.current_track_index
        .map(|index| (hash_of(&deck.id), deck.queue_rev, index))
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
        title,
        artist: metadata.and_then(|meta| meta.artist.clone()),
        album: metadata.and_then(|meta| meta.album.clone()),
        duration_secs: (deck.duration > 0.0).then_some(deck.duration),
        artwork_digest,
        artwork,
    }
}

fn playback_state(deck: &DeckSnapshot, track: Option<&TrackEntry>) -> (PlaybackStatus, f64) {
    let waiting = track
        .is_some_and(|e| matches!(e.status, TrackStatus::Loading | TrackStatus::Slow))
        || deck.stream.busy
        || deck.stream.awaiting_ladder;
    if deck.playing && waiting {
        (PlaybackStatus::Waiting, 0.0)
    } else if deck.playing {
        (PlaybackStatus::Playing, f64::from(deck.speed))
    } else if deck.current_track_index.is_some() {
        (PlaybackStatus::Paused, 0.0)
    } else {
        (PlaybackStatus::Stopped, 0.0)
    }
}

pub(super) fn deck_cmd(deck: &DeckSnapshot, event: &MediaRemoteEvent) -> Option<DeckCmd> {
    match event {
        MediaRemoteEvent::Play => Some(DeckCmd::Play),
        MediaRemoteEvent::Pause => Some(DeckCmd::Pause),
        MediaRemoteEvent::PlayPause => Some(DeckCmd::TogglePlay),
        MediaRemoteEvent::Next => Some(DeckCmd::Next),
        MediaRemoteEvent::Previous => Some(DeckCmd::Prev),
        #[cfg(any(target_os = "linux", test))]
        MediaRemoteEvent::SeekBy(delta) => Some(DeckCmd::SeekBy(*delta)),
        MediaRemoteEvent::SetPosition {
            track_key,
            position_secs,
        } => {
            let current = deck_track_key(deck);
            if track_key.is_some() && *track_key != current {
                None
            } else {
                Some(DeckCmd::SeekPosition {
                    queue_rev: deck.queue_rev,
                    track_index: deck.current_track_index?,
                    seconds: *position_secs,
                })
            }
        }
    }
}

impl MediaSessionAdapter for Box<dyn MediaSessionAdapter> {
    fn publish(&mut self, state: &ProjectedMediaState) -> Result<(), MediaAdapterError> {
        (**self).publish(state)
    }

    fn shutdown(&mut self) -> Option<tokio::task::JoinHandle<()>> {
        (**self).shutdown()
    }
}
