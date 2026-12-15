use std::fmt;

use kithara::{
    events::TrackId,
    platform::sync::{Arc, Mutex},
    play::BeatGridSource,
};
use uuid::Uuid;

use crate::{
    core::observer_set::ObserverSet,
    observer::{ItemLoadCallback, ItemObserver},
    types::{
        FfiItemConfig, FfiItemEvent, FfiItemLoadResult, FfiItemState, FfiItemStatus,
        FfiSourceFailure, FfiTimeRange, FfiTrackMetadata, FfiTrackStatus,
    },
};

#[cfg(not(target_arch = "wasm32"))]
pub(crate) mod native {
    use std::collections::HashMap;

    pub(super) use kithara::{
        events::EventBus,
        platform::{
            CancelScope, CancelToken,
            sync::{Arc, MutexGuard},
        },
        play::ResourceMetadata,
    };

    use super::{AudioPlayerItem, ItemView, LoadingState, notify_load_waiters};
    pub(super) use crate::native::{ItemEventBridge, ItemTracker, probe_detached_item};
    use crate::{
        consts,
        observer::ItemObserver,
        types::{FfiAbrMode, FfiItemEvent},
    };

    impl AudioPlayerItem {
        pub(crate) const fn abr_mode(&self) -> Option<FfiAbrMode> {
            self.config.abr_mode
        }

        pub(crate) fn headers(&self) -> Option<HashMap<String, String>> {
            self.config.headers.clone()
        }
    }

    #[derive(Debug, Clone)]
    pub(crate) struct ActiveProbe {
        pub(crate) id: u64,
        pub(crate) cancel: CancelToken,
        pub(crate) detached: bool,
    }

    #[derive(Default)]
    pub(crate) struct QueueWiring {
        next_generation: u64,
        active_generation: Option<u64>,
        bridge: Option<ItemEventBridge>,
        pub(crate) bus: Option<EventBus>,
    }

    /// Record resolved metadata into the view, emit `DurationChanged` when duration
    /// changed, and wake any pending `load()` waiters.
    pub(crate) fn settle_metadata(
        mut view: MutexGuard<'_, ItemView>,
        observer: &dyn ItemObserver,
        metadata: &ResourceMetadata,
    ) {
        let duration_seconds = metadata.duration.map(|duration| duration.as_secs_f64());
        let has_protected_content = metadata.has_protected_content;
        let is_live = metadata.is_live;
        let previous = view.duration();
        if !view.resolve_metadata(duration_seconds, has_protected_content, is_live) {
            return;
        }
        let mut resolved = kithara::decode::TrackMetadata::from(std::mem::take(&mut view.metadata));
        let previous_tags = resolved.clone();
        resolved.fill_missing_from(&metadata.metadata);
        let changed = resolved != previous_tags;
        let tags = crate::types::FfiTrackMetadata::from(&resolved);
        view.metadata = tags.clone();
        let emit_duration = duration_seconds.filter(|seconds| {
            previous.is_none_or(|prev| (prev - *seconds).abs() > consts::DURATION_UPDATE_THRESHOLD)
        });
        let waiters = view.take_load_waiters();
        let result = view.load_result();
        drop(view);
        if changed {
            observer.on_event(FfiItemEvent::TrackMetadataChanged { metadata: tags });
        }
        if let Some(seconds) = emit_duration {
            observer.on_event(FfiItemEvent::DurationChanged { seconds });
        }
        notify_load_waiters(waiters, result);
    }

    impl ItemView {
        pub(crate) const fn alloc_probe_id(&mut self) -> u64 {
            let id = self.next_probe_id;
            self.next_probe_id = self.next_probe_id.saturating_add(1);
            id
        }

        pub(crate) fn begin_queue_loading(&mut self) -> Option<ActiveProbe> {
            if !self.is_settled() {
                self.queue_loading = true;
            }
            self.active_probe.take()
        }

        pub(crate) const fn mark_protected_content(&mut self) {
            self.has_protected_content = true;
        }

        /// Cancels a detached probe superseded by the queue taking over
        /// loading, and records that the queue now owns it.
        pub(crate) fn queue_loading_started(&mut self) {
            if let Some(probe) = self.begin_queue_loading() {
                probe.cancel.cancel();
            }
        }

        pub(crate) const fn resolve_metadata(
            &mut self,
            duration_sec: Option<f64>,
            has_protected_content: bool,
            is_live: bool,
        ) -> bool {
            if matches!(self.loading, LoadingState::Failed) {
                return false;
            }
            if has_protected_content {
                self.has_protected_content = true;
            }
            self.is_live_stream |= is_live;
            match self.loading {
                LoadingState::Pending => {
                    self.loading = LoadingState::MetadataReady { duration_sec };
                }
                LoadingState::MetadataReady {
                    duration_sec: existing,
                } => {
                    self.loading = LoadingState::MetadataReady {
                        duration_sec: match duration_sec {
                            Some(seconds) => Some(seconds),
                            None => existing,
                        },
                    };
                }
                LoadingState::Ready {
                    duration_sec: existing,
                } => {
                    self.loading = LoadingState::Ready {
                        duration_sec: match duration_sec {
                            Some(seconds) => Some(seconds),
                            None => existing,
                        },
                    };
                }
                LoadingState::Failed => return false,
            }
            true
        }

        pub(crate) fn take_matching_probe(&mut self, probe_id: u64) -> Option<ActiveProbe> {
            let matches = self
                .active_probe
                .as_ref()
                .is_some_and(|probe| probe.id == probe_id);
            if matches {
                self.active_probe.take()
            } else {
                None
            }
        }

        delegate::delegate! {
            to self.active_probe {
                #[call(as_ref)]
                pub(crate) fn active_probe(&self) -> Option<&ActiveProbe>;
                #[call(replace)]
                pub(crate) fn set_active_probe(&mut self, probe: ActiveProbe) -> Option<ActiveProbe>;
                #[call(take)]
                pub(crate) fn take_active_probe(&mut self) -> Option<ActiveProbe>;
                #[call(is_some)]
                pub(crate) fn has_active_probe(&self) -> bool;
            }
        }
    }

    impl AudioPlayerItem {
        /// Orders subscription, admission, and generation wiring per item; retires
        /// old wiring and cancels superseded detached probes outside the guard.
        pub(crate) fn admit_bridge(
            &self,
            bus: EventBus,
            initial_load: bool,
            admit: impl FnOnce() -> Result<(), crate::types::FfiError>,
        ) -> Result<u64, crate::types::FfiError> {
            let mut wiring = self.event_bridge.lock();
            let bridge = ItemEventBridge::spawn(
                bus.subscribe(),
                ItemTracker::new(self.observer(), Arc::clone(&self.state)),
                CancelToken::never(),
            );
            let (outcome, retired, cancelled_probe) = match admit() {
                Ok(()) => {
                    wiring.next_generation = wiring.next_generation.saturating_add(1);
                    let generation = wiring.next_generation;
                    wiring.active_generation = Some(generation);
                    let retired = (wiring.bus.replace(bus), wiring.bridge.replace(bridge));
                    let mut inserted = self.inserted.lock();
                    let mut view = self.state.lock();
                    *inserted = true;
                    drop(inserted);
                    let cancelled = if initial_load {
                        view.begin_queue_loading()
                    } else {
                        None
                    };
                    drop(view);
                    (Ok(generation), retired, cancelled)
                }
                Err(error) => (Err(error), (Some(bus), Some(bridge)), None),
            };
            drop(wiring);
            drop(retired);
            if let Some(probe) = cancelled_probe {
                probe.cancel.cancel();
            }
            outcome
        }

        pub(crate) fn cancel_probe(&self) {
            let cancelled = self.state.lock().active_probe.take();
            if let Some(probe) = cancelled {
                probe.cancel.cancel();
            }
        }

        pub(crate) fn deliver_duration_if_unset(&self, seconds: f64) {
            let should_emit = {
                let mut view = self.state.lock();
                if view.duration().is_some() {
                    false
                } else {
                    view.resolve_duration(seconds);
                    !matches!(view.loading, LoadingState::Failed)
                }
            };
            if should_emit {
                self.observers
                    .on_event(FfiItemEvent::DurationChanged { seconds });
            }
        }

        pub(crate) fn detach_from_queue(&self, generation: u64) {
            let mut wiring = self.event_bridge.lock();
            if wiring.active_generation != Some(generation) {
                return;
            }
            wiring.active_generation = None;
            let retired = (wiring.bridge.take(), wiring.bus.take());
            let mut inserted = self.inserted.lock();
            let mut view = self.state.lock();
            *inserted = false;
            drop(inserted);
            view.set_queue_loading(false);
            let cancelled = view.take_active_probe();
            let waiters = view.take_load_waiters();
            let result = view.load_result();
            drop(view);
            drop(wiring);
            drop(retired);
            if let Some(probe) = cancelled {
                probe.cancel.cancel();
            }
            notify_load_waiters(waiters, result);
        }

        pub(crate) fn finish_probe(&self, probe_id: u64, result: Result<ResourceMetadata, String>) {
            let mut view = self.state.lock();
            if view.take_matching_probe(probe_id).is_none() {
                return;
            }
            match result {
                Ok(metadata) => {
                    settle_metadata(view, self.observers.as_ref(), &metadata);
                }
                Err(error) => {
                    tracing::debug!(audio_id = ?self.audio_id, %error, "item metadata probe did not complete");
                    let waiters = view.take_load_waiters();
                    let load_result = view.load_result();
                    drop(view);
                    notify_load_waiters(waiters, load_result);
                }
            }
        }
    }
}

#[cfg(target_arch = "wasm32")]
mod wasm {
    use kithara::platform::sync::Arc;

    use super::{AudioPlayerItem, ItemView};
    use crate::{
        observer::ItemObserver,
        types::{FfiItemEvent, FfiItemStatus},
    };

    impl ItemView {
        pub(crate) const fn has_active_probe(&self) -> bool {
            false
        }

        pub(crate) const fn queue_loading_started(&mut self) {
            self.set_queue_loading(true);
        }
    }

    impl AudioPlayerItem {
        pub(super) fn prime(&self, observer: &Arc<dyn ItemObserver>) {
            let snapshot = self.state();
            if snapshot.status != FfiItemStatus::Unknown {
                observer.on_event(FfiItemEvent::StatusChanged {
                    status: snapshot.status,
                });
            }
            if let Some(seconds) = snapshot.duration_seconds {
                observer.on_event(FfiItemEvent::DurationChanged { seconds });
            }
        }

        /// Wasm has no long-lived per-item bus bridge — the worker owns the
        /// queue and routes events through the main-thread router
        /// ([`crate::web::observer::router`]). What restart still needs to do
        /// is replay the item's cached [`ItemView`] to its observers, so they
        /// see the same initial event (`StatusChanged`) the native path emits
        /// when its bridge spawns.
        pub(crate) fn restart_bridge(&self) {
            self.prime(&self.observer());
        }
    }
}

/// Loading lifecycle of an item. A sum type so contradictory boolean
/// combinations are unrepresentable: `MetadataReady` carries resolved metadata
/// before the queue enters `ReadyToPlay`, and `Ready` / `Failed` are mutually
/// exclusive.
#[derive(Debug, Clone, Copy)]
enum LoadingState {
    /// Not playable yet and not failed.
    Pending,
    /// Metadata resolved (via `load()` or early stream open); awaiting queue `Loaded`.
    MetadataReady { duration_sec: Option<f64> },
    /// Playable in queue; `duration_sec` is known once metadata answers.
    Ready { duration_sec: Option<f64> },
    /// Terminal failure — sticky, carries no duration.
    Failed,
}

/// Cached subset of item state surfaced through synchronous getters
/// (`duration_sec`, `is_live_stream`, …) and the `load()` resolver.
/// Updated by [`native::ItemEventBridge`] and metadata probes through the typed
/// transition methods.
#[derive(fieldwork::Fieldwork)]
#[fieldwork(opt_in, get)]
pub(crate) struct ItemView {
    loading: LoadingState,
    #[cfg_attr(
        not(target_arch = "wasm32"),
        field(get(name = is_queue_loading, copy, vis = "pub(crate)"))
    )]
    queue_loading: bool,
    failure: Option<FfiSourceFailure>,
    loaded_ranges: Vec<FfiTimeRange>,
    metadata: FfiTrackMetadata,
    has_protected_content: bool,
    is_live_stream: bool,
    load_waiters: Vec<Arc<dyn ItemLoadCallback>>,
    #[cfg(not(target_arch = "wasm32"))]
    active_probe: Option<native::ActiveProbe>,
    #[cfg(not(target_arch = "wasm32"))]
    next_probe_id: u64,
}

impl fmt::Debug for ItemView {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ItemView")
            .field("loading", &self.loading)
            .field("queue_loading", &self.queue_loading)
            .field("failure", &self.failure)
            .field("loaded_ranges", &self.loaded_ranges)
            .field("has_protected_content", &self.has_protected_content)
            .field("is_live_stream", &self.is_live_stream)
            .field("load_waiters", &self.load_waiters.len())
            .finish_non_exhaustive()
    }
}

impl ItemView {
    fn new(is_live_stream: bool) -> Self {
        Self {
            is_live_stream,
            loading: LoadingState::Pending,
            queue_loading: false,
            has_protected_content: false,
            failure: None,
            loaded_ranges: Vec::new(),
            metadata: FfiTrackMetadata::default(),
            load_waiters: Vec::new(),
            #[cfg(not(target_arch = "wasm32"))]
            active_probe: None,
            #[cfg(not(target_arch = "wasm32"))]
            next_probe_id: 1,
        }
    }

    /// Folds the state an event carries into the view before observers
    /// see the event.
    pub(crate) fn absorb(&mut self, event: &FfiItemEvent) {
        match event {
            FfiItemEvent::TrackMetadataChanged { metadata } => self.metadata = metadata.clone(),
            FfiItemEvent::DurationChanged { seconds }
            | FfiItemEvent::DecoderChanged {
                duration_seconds: Some(seconds),
                ..
            } => self.resolve_duration(*seconds),
            FfiItemEvent::LoadedRangesChanged { ranges } => self.loaded_ranges.clone_from(ranges),
            _ => {}
        }
    }

    /// Resolved duration in seconds; `None` while pending, failed, or
    /// playable without metadata.
    pub(crate) const fn duration(&self) -> Option<f64> {
        match self.loading {
            LoadingState::MetadataReady { duration_sec } | LoadingState::Ready { duration_sec } => {
                duration_sec
            }
            LoadingState::Pending | LoadingState::Failed => None,
        }
    }

    /// Whether metadata or playback readiness has settled.
    pub(crate) const fn is_ready(&self) -> bool {
        matches!(
            self.loading,
            LoadingState::MetadataReady { .. } | LoadingState::Ready { .. }
        )
    }

    pub(crate) const fn load_result(&self) -> FfiItemLoadResult {
        FfiItemLoadResult {
            has_protected_content: self.has_protected_content,
            is_playable: self.is_ready(),
        }
    }

    /// Terminal failure transition from any state. Reports whether this call
    /// performed it, so the second source of a terminal event sees `false` and
    /// stays silent instead of repeating the status/error pair.
    #[must_use]
    pub(crate) fn mark_failed(&mut self, failure: FfiSourceFailure) -> bool {
        if matches!(self.loading, LoadingState::Failed) {
            return false;
        }
        self.loading = LoadingState::Failed;
        self.failure = Some(failure);
        true
    }

    /// Playable transition when the queue reports a track loaded. Preserves any
    /// already-resolved duration and reports `true` even if metadata had
    /// previously entered `MetadataReady`, so `StatusChanged(ReadyToPlay)` is
    /// never suppressed.
    #[must_use]
    pub(crate) const fn mark_ready(&mut self) -> bool {
        match self.loading {
            LoadingState::Pending => {
                self.loading = LoadingState::Ready { duration_sec: None };
                true
            }
            LoadingState::MetadataReady { duration_sec } => {
                self.loading = LoadingState::Ready { duration_sec };
                true
            }
            LoadingState::Ready { .. } | LoadingState::Failed => false,
        }
    }

    pub(crate) fn push_waiter(&mut self, callback: Arc<dyn ItemLoadCallback>) {
        self.load_waiters.push(callback);
    }

    /// Metadata resolved with `duration_sec`. A no-op once `Failed`
    /// (failure is sticky).
    const fn resolve_duration(&mut self, duration_sec: f64) {
        match self.loading {
            LoadingState::Pending | LoadingState::MetadataReady { .. } => {
                self.loading = LoadingState::MetadataReady {
                    duration_sec: Some(duration_sec),
                };
            }
            LoadingState::Ready { .. } => {
                self.loading = LoadingState::Ready {
                    duration_sec: Some(duration_sec),
                };
            }
            LoadingState::Failed => {}
        }
    }

    pub(crate) const fn set_queue_loading(&mut self, loading: bool) {
        self.queue_loading = loading;
    }

    pub(crate) const fn status(&self) -> FfiItemStatus {
        match self.loading {
            LoadingState::Pending | LoadingState::MetadataReady { .. } => FfiItemStatus::Unknown,
            LoadingState::Ready { .. } => FfiItemStatus::ReadyToPlay,
            LoadingState::Failed => FfiItemStatus::Failed,
        }
    }

    pub(crate) fn take_load_waiters(&mut self) -> Vec<Arc<dyn ItemLoadCallback>> {
        std::mem::take(&mut self.load_waiters)
    }

    delegate::delegate! {
        to self {
            /// [`Self::duration`] for the synchronous getter, `0.0` when unknown.
            #[expr($.unwrap_or(0.0))]
            #[call(duration)]
            fn duration_sec(&self) -> f64;
            #[expr($ || matches!(self.loading, LoadingState::Failed))]
            #[call(is_ready)]
            pub(crate) const fn is_settled(&self) -> bool;
        }
    }
}

pub(crate) fn notify_load_waiters(
    waiters: Vec<Arc<dyn ItemLoadCallback>>,
    result: FfiItemLoadResult,
) {
    for callback in waiters {
        callback.on_complete(result);
    }
}

/// Absorb `event` into `state`, emit it to `observer`, and wake any `load()`
/// waiters once metadata or readiness settles.
pub(crate) fn deliver_event(
    state: &Mutex<ItemView>,
    observer: &dyn ItemObserver,
    event: FfiItemEvent,
) {
    let (waiters, result) = {
        let mut view = state.lock();
        view.absorb(&event);
        let waiters = if view.is_ready() {
            view.take_load_waiters()
        } else {
            Vec::new()
        };
        (waiters, view.load_result())
    };
    observer.on_event(event);
    notify_load_waiters(waiters, result);
}

/// Terminal failure delivered once: whichever source settles the item
/// first emits the status/error pair, and any later source finds it
/// already failed and stays silent. A protocol failure reaches the item
/// through the per-item bridge carrying the exact reason and usually
/// arrives first; a queue failure with no protocol event behind it (a
/// decode, DRM, or storage refusal) still lands here.
pub(crate) fn settle_failed(
    state: &Mutex<ItemView>,
    observer: &dyn ItemObserver,
    failure: FfiSourceFailure,
) {
    let waiters = {
        let mut view = state.lock();
        if !view.mark_failed(failure.clone()) {
            return;
        }
        view.take_load_waiters()
    };
    observer.on_event(FfiItemEvent::StatusChanged {
        status: FfiItemStatus::Failed,
    });
    observer.on_event(FfiItemEvent::Error { failure });
    notify_load_waiters(
        waiters,
        FfiItemLoadResult {
            has_protected_content: false,
            is_playable: false,
        },
    );
}

/// FFI-facing audio player item.
///
/// Carries two identifiers, per iOS `AudioPlayerItemProtocol`:
/// - [`Self::audio_id`] — caller-facing content id. When
///   [`FfiItemConfig::audio_id`] is absent it falls back to the
///   internally allocated queue id for standalone Kithara callers.
/// - [`Self::uuid_i64`] — caller-facing queue-item id. When
///   [`FfiItemConfig::uuid_i64`] is absent it falls back to the
///   legacy UUIDv5-derived handle.
#[cfg_attr(
    all(feature = "uniffi", not(target_arch = "wasm32")),
    derive(uniffi::Object)
)]
#[derive(fieldwork::Fieldwork)]
#[fieldwork(opt_in, get)]
pub struct AudioPlayerItem {
    pub(crate) state: Arc<Mutex<ItemView>>,
    /// Inserted-into-queue flag — flipped by `AudioPlayer::insert` so
    /// [`Self::load`] can tell "still detached" from "loaded enough to
    /// answer playable". Pre-insert / post-remove value is `false`.
    pub(crate) inserted: Mutex<bool>,
    config: FfiItemConfig,
    beat_grid: Result<Option<BeatGridSource>, crate::core::grid::GridSourceError>,
    /// Per-item queue wiring (scoped bus, event bridge, and admission
    /// generation) owned by native queue admission/retirement.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) event_bridge: Mutex<native::QueueWiring>,
    observers: Arc<ObserverSet>,
    /// Process-wide monotonic id allocated at construction and consumed
    /// by the core queue. Not exposed by the high-level Swift API: it is
    /// only the routing key that lets repeated business tracks coexist.
    #[field(get(
        name = track_id,
        copy,
        vis = "pub(crate)",
        doc = "Returns the strongly typed queue routing id."
    ))]
    queue_id: TrackId,
    /// Caller-facing content id returned by [`Self::audio_id`].
    audio_id: TrackId,
    /// Caller-facing queue-item uuid returned by [`Self::uuid_i64`].
    uuid_i64: i64,
}

/// Methods exported across the FFI boundary.
#[cfg_attr(all(feature = "uniffi", not(target_arch = "wasm32")), uniffi::export)]
impl AudioPlayerItem {
    /// Create a new item with frozen preferences. Reserves a fresh
    /// private queue id from the process-wide counter. Caller-supplied
    /// `audioId` / `uuid` are stored on the item and surfaced through
    /// the iOS-compatible accessors without becoming the core queue key.
    /// Loading starts automatically when the item is inserted into an
    /// [`crate::player::AudioPlayer`].
    #[must_use]
    #[cfg_attr(
        all(feature = "uniffi", not(target_arch = "wasm32")),
        uniffi::constructor
    )]
    pub fn new(config: FfiItemConfig) -> Arc<Self> {
        let live = config.is_live_stream;
        let queue_id = TrackId::allocate();
        let audio_id = config.audio_id.unwrap_or(queue_id);
        let uuid_i64 = config
            .uuid_i64
            .unwrap_or_else(|| derived_uuid_i64(&config.url, queue_id));
        let mut config = config;
        let beat_grid = config
            .beat_grid
            .take()
            .map(|source| crate::core::grid::source(source, audio_id.to_string()))
            .transpose();
        Arc::new(Self {
            config,
            beat_grid,
            queue_id,
            audio_id,
            uuid_i64,
            #[cfg(not(target_arch = "wasm32"))]
            event_bridge: Mutex::default(),
            observers: Arc::default(),
            inserted: Mutex::default(),
            state: Arc::new(Mutex::new(ItemView::new(live))),
        })
    }

    /// Subscribes `observer` to this item's events and returns the handle
    /// that [`Self::remove_observer`] unsubscribes it with. Every registered
    /// observer receives every event.
    pub fn add_observer(&self, observer: Arc<dyn ItemObserver>) -> u64 {
        #[cfg(target_arch = "wasm32")]
        self.prime(&observer);
        self.observers.add(observer)
    }

    /// Caller-facing content id. Mirrors the iOS
    /// `AudioPlayerItemProtocol.audioId: TrackId`.
    pub const fn audio_id(&self) -> TrackId {
        self.audio_id
    }

    /// Cached item duration in seconds. Defaults to `0.0` until the
    /// underlying resource emits a duration update.
    pub fn duration_sec(&self) -> f64 {
        self.state.lock().duration_sec()
    }

    /// Whether configuration or resolved source metadata identifies a live stream.
    pub fn is_live_stream(&self) -> bool {
        self.state.lock().is_live_stream
    }

    /// Whether the item is playable at `progress` (seconds) given the
    /// caller-supplied buffered `ranges`. Live streams are reported
    /// playable unconditionally.
    #[cfg_attr(
        all(),
        expect(
            clippy::needless_pass_by_value,
            reason = "UniFFI Lift requires owned Vec across FFI ABI"
        )
    )]
    pub fn is_playable(&self, progress: f64, ranges: Vec<FfiTimeRange>) -> bool {
        if self.is_live_stream() {
            return true;
        }
        ranges
            .iter()
            .any(|r| progress >= r.start_seconds && progress < r.start_seconds + r.duration_seconds)
    }

    /// Resolve `callback` with the item's load readiness, loading metadata on
    /// demand when the item has not yet been inserted into a player queue.
    pub fn load(self: &Arc<Self>, callback: Arc<dyn ItemLoadCallback>) {
        let inserted_guard = self.inserted.lock();
        let mut view = self.state.lock();
        if view.is_settled() {
            let result = view.load_result();
            drop(view);
            drop(inserted_guard);
            callback.on_complete(result);
            return;
        }
        #[cfg(target_arch = "wasm32")]
        if !*inserted_guard {
            drop(view);
            drop(inserted_guard);
            callback.on_complete(FfiItemLoadResult {
                has_protected_content: false,
                is_playable: false,
            });
            return;
        }
        view.push_waiter(callback);
        #[cfg(not(target_arch = "wasm32"))]
        let probe = if !view.is_queue_loading() && view.active_probe().is_none() {
            let scope = native::CancelScope::new(None);
            let probe_id = view.alloc_probe_id();
            view.set_active_probe(native::ActiveProbe {
                id: probe_id,
                cancel: scope.token(),
                detached: true,
            });
            Some((probe_id, scope))
        } else {
            None
        };
        drop(view);
        drop(inserted_guard);
        #[cfg(not(target_arch = "wasm32"))]
        if let Some((probe_id, scope)) = probe {
            native::probe_detached_item(Arc::clone(self), probe_id, scope);
        }
    }

    pub const fn preferred_peak_bitrate(&self) -> f64 {
        self.config.preferred_peak_bitrate
    }

    pub const fn preferred_peak_bitrate_for_expensive_networks(&self) -> f64 {
        self.config.preferred_peak_bitrate_expensive
    }

    /// Private queue id used by player-level events to route back to the
    /// Swift-owned item instance. High-level Swift maps it back to
    /// [`Self::audio_id`] before publishing public events.
    pub const fn queue_id(&self) -> TrackId {
        self.queue_id
    }

    /// Unsubscribes the observer registered under `id`.
    pub fn remove_observer(&self, id: u64) {
        self.observers.remove(id);
    }

    /// Consistent snapshot of status, duration, failure reason and
    /// buffered ranges.
    pub fn state(&self) -> FfiItemState {
        let view = self.state.lock();
        FfiItemState {
            status: view.status(),
            duration_seconds: view.duration(),
            failure: view.failure.clone(),
            metadata: view.metadata.clone(),
            loaded_ranges: view.loaded_ranges.clone(),
        }
    }

    /// Audio source string — either a network URL or an absolute local
    /// path, as supplied via [`FfiItemConfig::url`]. The Swift wrapper
    /// surfaces this as a `URL` (`file://…` for local paths) so the iOS
    /// `AudioPlayerItemProtocol.url` contract holds for both cases.
    pub fn url(&self) -> String {
        self.config.url.clone()
    }

    /// Caller-facing queue-item uuid. Maps to
    /// `AudioPlayerItemProtocol.uuid: Int64` on iOS.
    pub const fn uuid_i64(&self) -> i64 {
        self.uuid_i64
    }
}

/// Internal methods not exported across FFI.
impl AudioPlayerItem {
    /// The one place a queue-level track status reaches item state and
    /// item observers, on every platform.
    pub(crate) fn apply_track_status(&self, status: &FfiTrackStatus) {
        match status {
            FfiTrackStatus::Loading => {
                self.state.lock().queue_loading_started();
            }
            FfiTrackStatus::Loaded => {
                let (changed, waiters, result) = {
                    let mut view = self.state.lock();
                    view.set_queue_loading(false);
                    let changed = view.mark_ready();
                    let waiters = view.take_load_waiters();
                    (changed, waiters, view.load_result())
                };
                if changed {
                    self.observers.on_event(FfiItemEvent::StatusChanged {
                        status: FfiItemStatus::ReadyToPlay,
                    });
                }
                notify_load_waiters(waiters, result);
            }
            FfiTrackStatus::Failed { failure } => {
                self.state.lock().set_queue_loading(false);
                self.settle_failed(failure.clone());
            }
            FfiTrackStatus::Pending | FfiTrackStatus::Consumed => {
                self.state.lock().set_queue_loading(false);
            }
            FfiTrackStatus::Cancelled => {
                let (waiters, result) = {
                    let mut view = self.state.lock();
                    view.set_queue_loading(false);
                    let waiters = if view.has_active_probe() {
                        Vec::new()
                    } else {
                        view.take_load_waiters()
                    };
                    (waiters, view.load_result())
                };
                notify_load_waiters(waiters, result);
            }
            FfiTrackStatus::Slow => {}
        }
    }

    pub(crate) fn beat_grid(
        &self,
    ) -> Result<Option<&BeatGridSource>, crate::core::grid::GridSourceError> {
        self.beat_grid
            .as_ref()
            .map(Option::as_ref)
            .map_err(|error| *error)
    }

    pub(crate) fn cancel_load_waiters(&self) {
        let (waiters, result) = {
            let mut view = self.state.lock();
            let waiters = view.take_load_waiters();
            (waiters, view.load_result())
        };
        notify_load_waiters(waiters, result);
    }

    /// The one entry for item events on every platform: folds `event`
    /// into item state, then delivers it to every registered observer.
    pub(crate) fn deliver(&self, event: FfiItemEvent) {
        deliver_event(&self.state, self.observers.as_ref(), event);
    }

    /// The observer set as one trait object, for bridges that own their
    /// sink.
    fn observer(&self) -> Arc<dyn ItemObserver> {
        Arc::clone(&self.observers) as Arc<dyn ItemObserver>
    }

    /// [`settle_failed`] for this item's own state and observers.
    pub(crate) fn settle_failed(&self, failure: FfiSourceFailure) {
        settle_failed(&self.state, self.observers.as_ref(), failure);
    }
}

impl Drop for AudioPlayerItem {
    fn drop(&mut self) {
        #[cfg(not(target_arch = "wasm32"))]
        self.cancel_probe();
        self.cancel_load_waiters();
    }
}

fn derived_uuid_i64(url: &str, queue_id: TrackId) -> i64 {
    let key = format!("{}:{}", url, queue_id.as_u64());
    let uuid = Uuid::new_v5(&Uuid::NAMESPACE_URL, key.as_bytes());
    let mut buf = [0u8; 8];
    buf.copy_from_slice(&uuid.as_bytes()[0..8]);
    i64::from_be_bytes(buf)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::FfiSourceFailureKind;

    fn failure(kind: FfiSourceFailureKind, detail: &str) -> FfiSourceFailure {
        FfiSourceFailure {
            kind,
            detail: detail.to_owned(),
        }
    }

    fn item_for(url: &str) -> Arc<AudioPlayerItem> {
        AudioPlayerItem::new(FfiItemConfig::for_test(url))
    }

    #[derive(Default)]
    struct CountingObserver {
        seen: Mutex<Vec<String>>,
    }

    impl CountingObserver {
        fn seen(&self) -> Vec<String> {
            self.seen.lock().clone()
        }
    }

    impl ItemObserver for CountingObserver {
        fn on_event(&self, event: FfiItemEvent) {
            self.seen.lock().push(format!("{event:?}"));
        }
    }

    #[derive(Default)]
    struct RecordingObserver(Mutex<Vec<FfiItemEvent>>);

    impl ItemObserver for RecordingObserver {
        fn on_event(&self, event: FfiItemEvent) {
            self.0.lock().push(event);
        }
    }

    #[kithara::test]
    #[case::duration_before_loaded(true)]
    #[case::loaded_before_duration(false)]
    fn either_readiness_delivery_order_announces_ready_exactly_once(#[case] duration_first: bool) {
        let item = item_for("https://example.com/a.mp3");
        let observer = Arc::new(RecordingObserver::default());
        item.add_observer(Arc::clone(&observer) as Arc<dyn ItemObserver>);
        if duration_first {
            item.deliver(FfiItemEvent::DurationChanged { seconds: 42.0 });
            item.apply_track_status(&FfiTrackStatus::Loaded);
        } else {
            item.apply_track_status(&FfiTrackStatus::Loaded);
            item.deliver(FfiItemEvent::DurationChanged { seconds: 42.0 });
        }
        assert_eq!(item.state().status, FfiItemStatus::ReadyToPlay);
        assert_eq!(item.state().duration_seconds, Some(42.0));
        let events = observer.0.lock();
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(
                    event,
                    FfiItemEvent::StatusChanged {
                        status: FfiItemStatus::ReadyToPlay
                    }
                ))
                .count(),
            1,
            "the Pending-to-Ready transition is announced in either causal order"
        );
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, FfiItemEvent::DurationChanged { seconds: 42.0 }))
                .count(),
            1
        );
    }

    #[kithara::test]
    fn every_registered_observer_sees_the_event_until_it_unsubscribes() {
        let item = item_for("https://example.com/a.mp3");
        let first = Arc::new(CountingObserver::default());
        let second = Arc::new(CountingObserver::default());
        let first_id = item.add_observer(Arc::clone(&first) as Arc<dyn ItemObserver>);
        item.add_observer(Arc::clone(&second) as Arc<dyn ItemObserver>);

        item.deliver(FfiItemEvent::DurationChanged { seconds: 1.0 });
        assert_eq!(first.seen().len(), 1);
        assert_eq!(second.seen().len(), 1);

        item.remove_observer(first_id);
        item.deliver(FfiItemEvent::DurationChanged { seconds: 2.0 });
        assert_eq!(first.seen().len(), 1);
        assert_eq!(second.seen().len(), 2);
    }

    #[kithara::test]
    fn loaded_track_status_marks_the_item_ready_and_tells_observers() {
        let item = item_for("https://example.com/a.mp3");
        let observer = Arc::new(CountingObserver::default());
        item.add_observer(Arc::clone(&observer) as Arc<dyn ItemObserver>);

        item.apply_track_status(&FfiTrackStatus::Loaded);

        assert_eq!(item.state().status, FfiItemStatus::ReadyToPlay);
        assert_eq!(
            observer.seen(),
            vec![format!(
                "{:?}",
                FfiItemEvent::StatusChanged {
                    status: FfiItemStatus::ReadyToPlay
                }
            )]
        );
    }

    #[kithara::test]
    fn loaded_after_failure_leaves_the_item_failed_and_silent() {
        let item = item_for("https://example.com/a.mp3");
        let observer = Arc::new(CountingObserver::default());
        item.add_observer(Arc::clone(&observer) as Arc<dyn ItemObserver>);
        let refused = failure(FfiSourceFailureKind::UnsupportedMedia, "decoder refused");
        item.apply_track_status(&FfiTrackStatus::Failed { failure: refused });
        let after_failure = observer.seen().len();

        item.apply_track_status(&FfiTrackStatus::Loaded);
        item.apply_track_status(&FfiTrackStatus::Loaded);

        assert_eq!(item.state().status, FfiItemStatus::Failed);
        assert_eq!(observer.seen().len(), after_failure);
    }

    #[kithara::test]
    fn repeated_failed_track_status_emits_the_pair_once() {
        let item = item_for("https://example.com/a.mp3");
        let observer = Arc::new(CountingObserver::default());
        item.add_observer(Arc::clone(&observer) as Arc<dyn ItemObserver>);
        let expected = failure(FfiSourceFailureKind::Forbidden, "storage refused");
        let failed = FfiTrackStatus::Failed {
            failure: expected.clone(),
        };

        item.apply_track_status(&failed);
        item.apply_track_status(&failed);

        let state = item.state();
        assert_eq!(state.status, FfiItemStatus::Failed);
        assert_eq!(state.failure, Some(expected));
        assert_eq!(observer.seen().len(), 2);
    }

    #[kithara::test]
    fn delivered_events_settle_into_state_before_observers_see_them() {
        let item = item_for("https://example.com/a.mp3");
        let ranges = vec![FfiTimeRange {
            start_seconds: 0.0,
            duration_seconds: 3.0,
        }];

        item.deliver(FfiItemEvent::DurationChanged { seconds: 42.0 });
        item.deliver(FfiItemEvent::LoadedRangesChanged {
            ranges: ranges.clone(),
        });

        let state = item.state();
        assert_eq!(state.duration_seconds, Some(42.0));
        assert_eq!(state.loaded_ranges, ranges);
    }

    #[kithara::test]
    fn audio_id_is_monotonic_across_new_items() {
        let a = item_for("https://example.com/a.mp3");
        let b = item_for("https://example.com/b.mp3");
        assert!(a.audio_id() < b.audio_id());
    }

    #[kithara::test]
    fn audio_id_is_distinct_for_two_items_of_same_url() {
        let a = item_for("https://example.com/track.mp3");
        let b = item_for("https://example.com/track.mp3");
        assert_ne!(a.audio_id(), b.audio_id());
    }

    #[kithara::test]
    fn uuid_is_distinct_for_two_items_of_same_url() {
        let a = item_for("https://example.com/track.mp3");
        let b = item_for("https://example.com/track.mp3");
        assert_ne!(a.uuid_i64(), b.uuid_i64());
    }

    #[kithara::test]
    fn uuid_i64_matches_uuid_v5_of_url_and_audio_id() {
        let url = "https://example.com/song.mp3";
        let item = item_for(url);
        let key = format!("{}:{}", url, item.track_id());
        let expected = Uuid::new_v5(&Uuid::NAMESPACE_URL, key.as_bytes());
        let mut buf = [0u8; 8];
        buf.copy_from_slice(&expected.as_bytes()[0..8]);
        assert_eq!(item.uuid_i64(), i64::from_be_bytes(buf));
    }

    #[kithara::test]
    fn caller_audio_id_is_exposed_without_becoming_queue_id() {
        let config = FfiItemConfig {
            audio_id: Some(TrackId(42)),
            ..FfiItemConfig::for_test("https://example.com/song.mp3")
        };
        let item = AudioPlayerItem::new(config);
        assert_eq!(item.audio_id(), TrackId(42));
        assert_ne!(item.track_id(), TrackId(42));
    }

    #[kithara::test]
    fn caller_uuid_i64_is_exposed() {
        let config = FfiItemConfig {
            uuid_i64: Some(123_456),
            ..FfiItemConfig::for_test("https://example.com/song.mp3")
        };
        let item = AudioPlayerItem::new(config);
        assert_eq!(item.uuid_i64(), 123_456);
    }

    #[kithara::test]
    fn audio_id_and_uuid_work_for_local_path() {
        let path = "/Users/me/Music/song.flac";
        let a = item_for(path);
        let b = item_for(path);
        assert_ne!(a.audio_id(), b.audio_id());
        assert_ne!(a.uuid_i64(), b.uuid_i64());
    }

    #[kithara::test]
    fn url_preserved() {
        let item = item_for("https://example.com/song.mp3");
        assert_eq!(item.url(), "https://example.com/song.mp3");
    }

    #[kithara::test]
    fn preferred_peak_bitrate_from_config() {
        let config = FfiItemConfig {
            preferred_peak_bitrate: 256_000.0,
            ..FfiItemConfig::for_test("https://example.com/a.mp3")
        };
        let item = AudioPlayerItem::new(config);
        assert_eq!(item.preferred_peak_bitrate(), 256_000.0);
    }

    #[kithara::test]
    fn inserted_flag_initially_false() {
        let item = item_for("https://example.com/a.mp3");
        assert!(!*item.inserted.lock());
    }

    #[kithara::test]
    fn uuid_i64_is_stable_for_same_audio_id() {
        let item = item_for("https://example.com/a.mp3");
        let first = item.uuid_i64();
        let second = item.uuid_i64();
        assert_eq!(first, second);
    }

    #[kithara::test]
    fn is_live_stream_defaults_false() {
        let item = item_for("https://example.com/song.mp3");
        assert!(!item.is_live_stream());
    }

    #[kithara::test]
    fn is_live_stream_from_config() {
        let config = FfiItemConfig {
            is_live_stream: true,
            ..FfiItemConfig::for_test("https://example.com/live.m3u8")
        };
        let item = AudioPlayerItem::new(config);
        assert!(item.is_live_stream());
    }

    #[kithara::test]
    fn is_playable_live_stream_always_true() {
        let config = FfiItemConfig {
            is_live_stream: true,
            ..FfiItemConfig::for_test("https://example.com/live.m3u8")
        };
        let item = AudioPlayerItem::new(config);
        assert!(item.is_playable(0.0, vec![]));
        assert!(item.is_playable(9999.0, vec![]));
    }

    #[kithara::test]
    fn item_view_pending_is_not_ready_and_zero_duration() {
        let view = ItemView::new(false);
        assert!(!view.is_ready());
        assert_eq!(view.duration_sec(), 0.0);
    }

    #[kithara::test]
    fn item_view_resolve_duration_sets_ready() {
        let mut view = ItemView::new(false);
        view.resolve_duration(42.0);
        assert!(view.is_ready());
        assert_eq!(view.duration_sec(), 42.0);
    }

    fn test_failure() -> FfiSourceFailure {
        failure(FfiSourceFailureKind::Other, "test failure")
    }

    #[kithara::test]
    fn item_view_mark_failed_is_not_ready_and_zero_duration() {
        let mut view = ItemView::new(false);
        view.resolve_duration(42.0);
        assert!(view.mark_failed(test_failure()));
        assert!(!view.is_ready());
        assert_eq!(view.duration_sec(), 0.0);
    }

    /// Two independent sources settle a failed item — the protocol bridge and
    /// the queue — and each asks the view whether the pair is still its to
    /// emit. Only the transition itself may answer yes.
    #[kithara::test]
    fn item_view_mark_failed_reports_only_the_first_transition() {
        let mut view = ItemView::new(false);
        assert!(view.mark_failed(test_failure()));
        assert!(!view.mark_failed(test_failure()));
    }

    #[kithara::test]
    fn item_view_failure_is_sticky_over_resolve_duration() {
        let mut view = ItemView::new(false);
        assert!(view.mark_failed(test_failure()));
        view.resolve_duration(42.0);
        assert!(
            !view.is_ready(),
            "resolve_duration must not un-fail a Failed item"
        );
        assert_eq!(view.duration_sec(), 0.0);
    }

    #[kithara::test]
    fn item_view_live_flag_preserved_across_transitions() {
        let mut view = ItemView::new(true);
        assert!(view.is_live_stream);
        view.resolve_duration(10.0);
        assert!(view.is_live_stream);
        assert!(view.mark_failed(test_failure()));
        assert!(view.is_live_stream);
    }

    #[kithara::test]
    fn is_playable_within_ranges() {
        let item = item_for("https://example.com/song.mp3");
        let ranges = vec![FfiTimeRange {
            start_seconds: 0.0,
            duration_seconds: 30.0,
        }];
        assert!(item.is_playable(0.0, ranges.clone()));
        assert!(item.is_playable(15.0, ranges.clone()));
        assert!(!item.is_playable(30.0, ranges.clone()));
        assert!(!item.is_playable(45.0, ranges));
    }

    #[cfg(not(target_arch = "wasm32"))]
    mod native {
        use std::collections::{HashMap, HashSet};

        use kithara::{
            assets::{AssetStore, StorageBackend},
            events::EventBus,
            host::HostConfig,
            platform::{
                sync::mpsc,
                thread,
                time::{Duration, Instant},
            },
            play::{PlayWorkerConfig, ResourceMetadata, ResourcePrep, ResourceSrc},
            queue::QueueConfig,
        };
        use kithara_audio::AudioEvent;
        use kithara_config::Configure;
        use kithara_test_utils::wait_until_blocking;

        use super::{
            super::{
                native::{ActiveProbe, settle_metadata},
                *,
            },
            CountingObserver, RecordingObserver, item_for,
        };
        use crate::{
            core::event_set::ItemBusEvent,
            native::pools::{self as native_pools, FfiQueue},
            pools::{FfiResourceConfig, FfiTrackSource, FfiWorker},
            registry::ItemRegistry,
        };

        #[kithara::test(native)]
        #[kithara_test_utils::kithara::hang_watchdog(timeout = Duration::from_secs(2))]
        fn remove_reinsert_keeps_the_current_resource_bridge() {
            let pools = crate::pools::build().expect("pools");
            let store = AssetStore::builder(pools.clone())
                .backend(StorageBackend::Memory)
                .build();
            let worker = FfiWorker::new(
                PlayWorkerConfig::builder(pools.clone())
                    .runtime(Some(crate::FFI_RUNTIME.clone()))
                    .build(),
            );
            let mut host = native_pools::host(HostConfig::offline(pools).build()).expect("Host");
            let queue = FfiQueue::new(
                QueueConfig::with_factory(native_pools::factory(host.settings()))
                    .prep(ResourcePrep::builder().worker(worker).build())
                    .runtime(crate::FFI_RUNTIME.clone())
                    .build(),
            );
            let owner = host.insert(queue).expect("queue");
            let control = owner.control().clone();
            let path = kithara_test_fixtures::assets::fixed_constant_wav_cd_half_4096()
                .path()
                .expect("WAV");
            let item = item_for(&path.to_string_lossy());
            let observer = Arc::new(RecordingObserver::default());
            item.add_observer(Arc::clone(&observer) as Arc<dyn ItemObserver>);
            let first_bus = EventBus::new(64);
            let current_bus = EventBus::new(64);
            let source = |bus: &EventBus| {
                FfiTrackSource::Config(Box::new(
                    FfiResourceConfig::for_src(ResourceSrc::Path(path.clone()))
                        .store(store.clone())
                        .events(bus.clone())
                        .build(),
                ))
            };
            let (admitted, admission) = mpsc::channel();
            let (resume, resumed) = mpsc::channel();
            let first_item = Arc::clone(&item);
            let first_control = control.clone();
            let first_source = source(&first_bus);
            let first = thread::spawn(move || {
                first_item.admit_bridge(first_bus, false, || {
                    first_control
                        .append_with_id(first_item.track_id(), first_source)
                        .expect("first admission");
                    admitted.send(()).expect("admitted gate");
                    resumed.recv().expect("resume gate");
                    Ok(())
                })
            });
            hang_park!(|budget| admission
                .recv_timeout(Instant::now() + budget)
                .expect("admission"));
            let removed = control.remove(item.track_id());
            let wiring_is_ordered = item.event_bridge.try_lock().is_err();
            let (started, reinsert) = mpsc::channel();
            let next_item = Arc::clone(&item);
            let next_source = source(&current_bus);
            let next_bus = current_bus.clone();
            let next = thread::spawn(move || {
                started.send(()).expect("reinsert gate");
                next_item.admit_bridge(next_bus, false, || {
                    control
                        .append_with_id(next_item.track_id(), next_source)
                        .expect("reinsert admission");
                    Ok(())
                })
            });
            hang_park!(|budget| reinsert
                .recv_timeout(Instant::now() + budget)
                .expect("reinsert started"));
            resume.send(()).expect("resume admission");
            first.join().expect("first thread").expect("first wiring");
            next.join()
                .expect("reinsert thread")
                .expect("current wiring");
            removed.expect("remove while the first admission is awaiting wiring");
            assert!(
                wiring_is_ordered,
                "the bridge slot must cover the complete admission transaction"
            );
            current_bus.publish(ItemBusEvent::Audio(AudioEvent::PlaybackProgress {
                position_ms: 0,
                total_ms: Some(43_000),
                buffered_ms: None,
            }));
            hang_park!(|budget| {
                wait_until_blocking(budget, "current resource events", || {
                    observer.0.lock().iter().any(|event| {
                        matches!(event, FfiItemEvent::DurationChanged { seconds: 43.0 })
                    })
                })
                .expect("the reinserted resource keeps its bridge");
            });
        }

        #[kithara::test(native)]
        fn headers_roundtrip() {
            let mut headers = HashMap::new();
            headers.insert("Authorization".into(), "Bearer token".into());
            let config = FfiItemConfig {
                headers: Some(headers),
                ..FfiItemConfig::for_test("https://example.com/a.mp3")
            };
            let item = AudioPlayerItem::new(config);
            let returned = item
                .headers()
                .expect("BUG: headers were just set on the config above");
            assert_eq!(returned.get("Authorization"), Some(&"Bearer token".into()));
        }

        struct CaptureLoadCallback {
            result: Mutex<Option<FfiItemLoadResult>>,
        }

        impl CaptureLoadCallback {
            fn new() -> Self {
                Self {
                    result: Mutex::new(None),
                }
            }

            fn take(&self) -> Option<FfiItemLoadResult> {
                self.result.lock().take()
            }
        }

        impl ItemLoadCallback for CaptureLoadCallback {
            fn on_complete(&self, result: FfiItemLoadResult) {
                *self.result.lock() = Some(result);
            }
        }

        #[kithara::test]
        fn resolved_tags_reach_item_state_and_observers() {
            let item = item_for("https://example.com/tagged.mp3");
            let observer = Arc::new(RecordingObserver::default());
            item.add_observer(Arc::clone(&observer) as Arc<dyn ItemObserver>);
            let tags = kithara::decode::TrackMetadata {
                title: Some("Container".into()),
                album_artist: Some("Various".into()),
                bpm: Some(125.0),
                artwork: Some(Arc::new(vec![1, 2, 3])),
                artwork_mime: Some("image/png".into()),
                ..Default::default()
            };
            let expected = FfiTrackMetadata::from(&tags);
            settle_metadata(
                item.state.lock(),
                item.observers.as_ref(),
                &ResourceMetadata::builder()
                    .maybe_duration(None)
                    .has_protected_content(false)
                    .is_live(false)
                    .metadata(tags)
                    .build(),
            );
            assert_eq!(item.state().metadata, expected);
            assert!(observer.0.lock().iter().any(|event| matches!(event,
                FfiItemEvent::TrackMetadataChanged { metadata } if metadata == &expected)));
        }

        #[kithara::test]
        fn metadata_settlement_fills_missing_fields_without_erasing_resolved_tags() {
            let item = item_for("https://example.com/tagged.mp3");
            let observer = Arc::new(RecordingObserver::default());
            item.add_observer(Arc::clone(&observer) as Arc<dyn ItemObserver>);
            let original = kithara::decode::TrackMetadata {
                title: Some("Resolved title".into()),
                artwork: Some(Arc::new(vec![1, 2, 3])),
                artwork_mime: Some("image/png".into()),
                ..Default::default()
            };
            item.deliver(FfiItemEvent::TrackMetadataChanged {
                metadata: FfiTrackMetadata::from(&original),
            });
            observer.0.lock().clear();
            let missing = kithara::decode::TrackMetadata {
                title: Some("Later title".into()),
                album: Some("Album".into()),
                bpm: Some(128.0),
                ..Default::default()
            };
            let mut expected = original;
            expected.fill_missing_from(&missing);
            for metadata in [missing, kithara::decode::TrackMetadata::default()] {
                settle_metadata(
                    item.state.lock(),
                    item.observers.as_ref(),
                    &ResourceMetadata::builder()
                        .has_protected_content(false)
                        .is_live(false)
                        .metadata(metadata)
                        .build(),
                );
                assert_eq!(item.state().metadata, FfiTrackMetadata::from(&expected));
            }
            assert_eq!(
                observer
                    .0
                    .lock()
                    .iter()
                    .filter(|event| matches!(event, FfiItemEvent::TrackMetadataChanged { .. }))
                    .count(),
                1
            );
        }

        #[kithara::test]
        fn metadata_ready_transitions_to_ready_with_duration_preserved_and_single_status_event() {
            let item = item_for("https://example.com/a.mp3");
            let observer = Arc::new(CountingObserver::default());
            item.add_observer(Arc::clone(&observer) as Arc<dyn ItemObserver>);

            settle_metadata(
                item.state.lock(),
                item.observers.as_ref(),
                &ResourceMetadata::builder()
                    .maybe_duration(
                        Some(42.5).map(kithara::platform::time::Duration::from_secs_f64),
                    )
                    .has_protected_content(true)
                    .is_live(false)
                    .metadata(kithara::decode::TrackMetadata::default())
                    .build(),
            );
            assert_eq!(item.state().status, FfiItemStatus::Unknown);
            assert!((item.duration_sec() - 42.5).abs() < f64::EPSILON);
            assert_eq!(
                observer.seen(),
                vec![format!(
                    "{:?}",
                    FfiItemEvent::DurationChanged { seconds: 42.5 }
                )]
            );

            item.apply_track_status(&FfiTrackStatus::Loaded);
            assert_eq!(item.state().status, FfiItemStatus::ReadyToPlay);
            assert!((item.duration_sec() - 42.5).abs() < f64::EPSILON);
            assert_eq!(
                observer.seen(),
                vec![
                    format!("{:?}", FfiItemEvent::DurationChanged { seconds: 42.5 }),
                    format!(
                        "{:?}",
                        FfiItemEvent::StatusChanged {
                            status: FfiItemStatus::ReadyToPlay
                        }
                    ),
                ]
            );
        }

        #[kithara::test]
        fn load_on_metadata_ready_resolves_synchronously_with_protection() {
            let item = item_for("https://example.com/a.mp3");
            settle_metadata(
                item.state.lock(),
                item.observers.as_ref(),
                &ResourceMetadata::builder()
                    .maybe_duration(
                        Some(15.0).map(kithara::platform::time::Duration::from_secs_f64),
                    )
                    .has_protected_content(true)
                    .is_live(false)
                    .metadata(kithara::decode::TrackMetadata::default())
                    .build(),
            );

            let callback = Arc::new(CaptureLoadCallback::new());
            item.load(Arc::clone(&callback) as Arc<dyn ItemLoadCallback>);

            let result = callback
                .take()
                .expect("MetadataReady item resolves load() synchronously");
            assert!(result.is_playable);
            assert!(result.has_protected_content);
        }

        #[kithara::test]
        #[case::unknown_duration(false)]
        #[case::live_timeline(true)]
        fn metadata_live_status_is_explicit_and_does_not_announce_queue_readiness(
            #[case] is_live: bool,
        ) {
            let item = item_for("https://example.com/radio.m3u8");
            settle_metadata(
                item.state.lock(),
                item.observers.as_ref(),
                &ResourceMetadata::builder()
                    .maybe_duration(None)
                    .has_protected_content(false)
                    .is_live(is_live)
                    .metadata(kithara::decode::TrackMetadata::default())
                    .build(),
            );
            assert_eq!(item.is_live_stream(), is_live);
            assert_eq!(item.is_playable(0.0, Vec::new()), is_live);
            assert_eq!(item.state().status, FfiItemStatus::Unknown);
            assert!(item.state().duration_seconds.is_none());
            let callback = Arc::new(CaptureLoadCallback::new());
            item.load(Arc::clone(&callback) as Arc<dyn ItemLoadCallback>);
            assert!(
                callback
                    .take()
                    .expect("resolved metadata completes load")
                    .is_playable
            );
        }

        #[kithara::test]
        fn cancelled_track_status_completes_load_waiters_without_failing_item() {
            let item = item_for("https://example.com/a.mp3");
            item.apply_track_status(&FfiTrackStatus::Loading);
            let callback = Arc::new(CaptureLoadCallback::new());
            item.load(Arc::clone(&callback) as Arc<dyn ItemLoadCallback>);
            assert!(callback.take().is_none());

            item.apply_track_status(&FfiTrackStatus::Cancelled);

            let result = callback
                .take()
                .expect("cancelling queued load must resolve waiting load()");
            assert!(!result.is_playable);
            assert!(!result.has_protected_content);
            assert_eq!(item.state().status, FfiItemStatus::Unknown);
            assert!(item.state().failure.is_none());

            item.apply_track_status(&FfiTrackStatus::Loaded);
            assert_eq!(item.state().status, FfiItemStatus::ReadyToPlay);

            let probed = item_for("https://example.com/b.mp3");
            let probe_scope = native::CancelScope::new(None);
            probed.state.lock().set_active_probe(ActiveProbe {
                id: 1,
                cancel: probe_scope.token(),
                detached: false,
            });
            let probe_cb = Arc::new(CaptureLoadCallback::new());
            probed.load(Arc::clone(&probe_cb) as Arc<dyn ItemLoadCallback>);
            probed.apply_track_status(&FfiTrackStatus::Cancelled);
            assert!(
                probe_cb.take().is_none(),
                "queue cancellation must not drain waiters owned by an active probe"
            );
        }

        #[kithara::test(native)]
        #[kithara_test_utils::kithara::hang_watchdog(timeout = Duration::from_secs(2))]
        fn delayed_retirement_does_not_detach_reinserted_generation() {
            let item = item_for("https://example.com/a.mp3");
            let observer = Arc::new(RecordingObserver::default());
            item.add_observer(Arc::clone(&observer) as Arc<dyn ItemObserver>);
            let first_bus = EventBus::new(16);
            let second_bus = EventBus::new(16);
            let mut registry = ItemRegistry::default();
            registry.insert(item.track_id(), Arc::clone(&item));
            let gen1 = item
                .admit_bridge(first_bus, false, || Ok(()))
                .expect("gen1 admission");
            registry.record_generation(item.track_id(), gen1);

            let retired = registry.take_retired(&HashSet::new());
            assert_eq!(retired.len(), 1);
            let (retired_item, retired_gen) = retired.into_iter().next().expect("retired item");
            assert_eq!(retired_gen, Some(gen1));

            let gen2 = item
                .admit_bridge(second_bus.clone(), true, || Ok(()))
                .expect("gen2 reinsert before delayed retirement");
            assert_ne!(gen2, gen1);
            let cb = Arc::new(CaptureLoadCallback::new());
            item.load(Arc::clone(&cb) as Arc<dyn ItemLoadCallback>);
            assert!(cb.take().is_none());

            retired_item.detach_from_queue(gen1);

            assert!(*item.inserted.lock());
            assert!(item.state.lock().is_queue_loading());
            assert!(item.event_bridge.lock().bus.is_some());
            assert!(
                cb.result.lock().is_none(),
                "delayed retirement of gen1 must not drain gen2 load waiters"
            );

            second_bus.publish(ItemBusEvent::Audio(AudioEvent::PlaybackProgress {
                position_ms: 0,
                total_ms: Some(42_000),
                buffered_ms: None,
            }));
            hang_park!(|budget| {
                wait_until_blocking(budget, "gen2 duration event and load waiter", || {
                    cb.result.lock().is_some()
                        && observer.0.lock().iter().any(|event| {
                            matches!(event, FfiItemEvent::DurationChanged { seconds: 42.0 })
                        })
                })
                .expect("gen2 wiring stays active across delayed gen1 retirement");
            });
            assert!(cb.take().is_some_and(|res| res.is_playable));

            item.detach_from_queue(gen2);
            assert!(!*item.inserted.lock());
            assert!(!item.state.lock().is_queue_loading());
            assert!(item.event_bridge.lock().bus.is_none());
        }
    }

    #[kithara::test]
    fn duration_before_loaded_still_announces_ready_to_play_once() {
        let item = item_for("https://example.com/a.mp3");
        let observer = Arc::new(CountingObserver::default());
        item.add_observer(Arc::clone(&observer) as Arc<dyn ItemObserver>);

        item.deliver(FfiItemEvent::DurationChanged { seconds: 42.0 });
        assert_eq!(item.state().status, FfiItemStatus::Unknown);
        item.apply_track_status(&FfiTrackStatus::Loaded);
        item.apply_track_status(&FfiTrackStatus::Loaded);

        assert_eq!(item.state().status, FfiItemStatus::ReadyToPlay);
        assert_eq!(item.duration_sec(), 42.0);
        assert_eq!(
            observer.seen(),
            vec![
                format!("{:?}", FfiItemEvent::DurationChanged { seconds: 42.0 }),
                format!(
                    "{:?}",
                    FfiItemEvent::StatusChanged {
                        status: FfiItemStatus::ReadyToPlay,
                    }
                ),
            ]
        );
    }

    #[kithara::test]
    fn item_view_resolves_duration_before_queue_readiness() {
        let mut view = ItemView::new(false);
        view.resolve_duration(42.0);
        assert_eq!(view.status(), FfiItemStatus::Unknown);
        assert_eq!(view.duration_sec(), 42.0);
        assert!(view.mark_ready());
        assert_eq!(view.status(), FfiItemStatus::ReadyToPlay);
    }
}
