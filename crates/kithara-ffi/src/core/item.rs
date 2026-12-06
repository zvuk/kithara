use kithara::{
    events::TrackId,
    platform::sync::{Arc, Mutex},
};
use uuid::Uuid;

#[cfg(not(target_arch = "wasm32"))]
use self::native::{CancelToken, EventBus, ItemEventBridge, ItemTracker};
use crate::{
    core::observer_set::ObserverSet,
    observer::{ItemLoadCallback, ItemObserver},
    types::{
        FfiError, FfiItemConfig, FfiItemEvent, FfiItemLoadResult, FfiItemState, FfiItemStatus,
        FfiTimeRange, FfiTrackStatus,
    },
};

#[cfg(not(target_arch = "wasm32"))]
mod native {
    use std::collections::HashMap;

    pub(super) use kithara::{events::EventBus, platform::CancelToken};

    use super::AudioPlayerItem;
    pub(super) use crate::native::{ItemEventBridge, ItemTracker};
    use crate::types::FfiAbrMode;

    impl AudioPlayerItem {
        pub(crate) const fn abr_mode(&self) -> Option<FfiAbrMode> {
            self.config.abr_mode
        }

        pub(crate) fn headers(&self) -> Option<HashMap<String, String>> {
            self.config.headers.clone()
        }
    }
}

/// Asset metadata can be prepared before queue playback becomes ready.
#[derive(Debug, Clone, Copy, Default)]
struct ItemMetadata {
    duration_sec: Option<f64>,
    load_result: FfiItemLoadResult,
}

#[derive(Debug, Clone, Copy)]
enum LoadingState {
    /// Queue playback is not ready, including detached items.
    Pending { metadata: Option<ItemMetadata> },
    /// Playback metadata resolved; `announced` records queue readiness.
    Ready {
        metadata: ItemMetadata,
        announced: bool,
    },
    /// Terminal failure — sticky, carries no duration.
    Failed,
}

/// Cached subset of item state surfaced through synchronous getters
/// (`duration_sec`, `is_live_stream`, …) and the `load()` resolver.
/// Updated by [`ItemEventBridge`] through the typed transition methods
/// as the underlying resource emits metadata events.
#[derive(Debug)]
pub(crate) struct ItemView {
    loading: LoadingState,
    error: Option<String>,
    loaded_ranges: Vec<FfiTimeRange>,
    is_live_stream: bool,
}

impl ItemView {
    const fn new(is_live_stream: bool) -> Self {
        Self {
            is_live_stream,
            loading: LoadingState::Pending { metadata: None },
            error: None,
            loaded_ranges: Vec::new(),
        }
    }

    /// Folds the state an event carries into the view before observers
    /// see the event.
    pub(crate) fn absorb(&mut self, event: &FfiItemEvent) {
        match event {
            FfiItemEvent::DurationChanged { seconds } => self.resolve_duration(*seconds),
            FfiItemEvent::LoadedRangesChanged { ranges } => self.loaded_ranges.clone_from(ranges),
            _ => {}
        }
    }

    const fn metadata(&self) -> Option<ItemMetadata> {
        match self.loading {
            LoadingState::Pending { metadata } => metadata,
            LoadingState::Ready { metadata, .. } => Some(metadata),
            LoadingState::Failed => None,
        }
    }

    /// Resolved duration in seconds, including pre-insertion preparation.
    const fn duration(&self) -> Option<f64> {
        match self.metadata() {
            Some(metadata) => metadata.duration_sec,
            None => None,
        }
    }

    delegate::delegate! {
        to self {
            #[expr($.map_or_else(FfiItemLoadResult::default, |metadata| metadata.load_result))]
            #[call(metadata)]
            fn load_result(&self) -> FfiItemLoadResult;
            /// [`Self::duration`] for the synchronous getter, `0.0` when unknown.
            #[expr($.unwrap_or(0.0))]
            #[call(duration)]
            fn duration_sec(&self) -> f64;
        }
    }

    /// Terminal failure transition from any state. Reports whether this call
    /// performed it, so the second source of a terminal event sees `false` and
    /// stays silent instead of repeating the status/error pair.
    #[must_use]
    pub(crate) fn mark_failed(&mut self, reason: &str) -> bool {
        if matches!(self.loading, LoadingState::Failed) {
            return false;
        }
        self.loading = LoadingState::Failed;
        self.error = Some(reason.to_owned());
        true
    }

    /// Playable without a resolved duration yet: the queue reports a track
    /// loaded before the metadata layer answers. Reports whether this call
    /// changed the state or announced `ReadyToPlay` for the first time.
    #[must_use]
    pub(crate) fn mark_ready(&mut self) -> bool {
        match self.loading {
            LoadingState::Pending { metadata } => {
                let mut metadata = metadata.unwrap_or_default();
                metadata.load_result.is_playable = true;
                self.loading = LoadingState::Ready {
                    metadata,
                    announced: true,
                };
                true
            }
            LoadingState::Ready {
                mut metadata,
                announced: false,
            } => {
                metadata.load_result.is_playable = true;
                self.loading = LoadingState::Ready {
                    metadata,
                    announced: true,
                };
                true
            }
            LoadingState::Ready {
                announced: true, ..
            }
            | LoadingState::Failed => false,
        }
    }

    /// Metadata resolved with `duration_sec`. A no-op once `Failed`
    /// (failure is sticky), mirroring the old `is_failed` flag never
    /// being cleared.
    fn resolve_duration(&mut self, duration_sec: f64) {
        match self.loading {
            LoadingState::Pending { metadata } => {
                let mut metadata = metadata.unwrap_or_default();
                metadata.duration_sec = Some(duration_sec);
                metadata.load_result.is_playable = true;
                self.loading = LoadingState::Ready {
                    metadata,
                    announced: false,
                };
            }
            LoadingState::Ready {
                mut metadata,
                announced,
            } => {
                metadata.duration_sec = Some(duration_sec);
                metadata.load_result.is_playable = true;
                self.loading = LoadingState::Ready {
                    metadata,
                    announced,
                };
            }
            LoadingState::Failed => {}
        }
    }

    fn prepare_metadata(&mut self, prepared: ItemMetadata, is_live_stream: bool) {
        match &mut self.loading {
            LoadingState::Pending { metadata } => *metadata = Some(prepared),
            LoadingState::Ready { metadata, .. } => {
                if metadata.duration_sec.is_none() {
                    metadata.duration_sec = prepared.duration_sec;
                }
                metadata.load_result.has_protected_content =
                    prepared.load_result.has_protected_content;
            }
            LoadingState::Failed => return,
        }
        self.is_live_stream |= is_live_stream;
    }

    pub(crate) const fn status(&self) -> FfiItemStatus {
        match self.loading {
            LoadingState::Pending { .. }
            | LoadingState::Ready {
                announced: false, ..
            } => FfiItemStatus::Unknown,
            LoadingState::Ready {
                announced: true, ..
            } => FfiItemStatus::ReadyToPlay,
            LoadingState::Failed => FfiItemStatus::Failed,
        }
    }
}

/// Settles an item payload before delivering it to observers.
pub(crate) fn deliver_item_event(
    state: &Mutex<ItemView>,
    observer: &dyn ItemObserver,
    event: FfiItemEvent,
) {
    state.lock().absorb(&event);
    observer.on_event(event);
}

/// Terminal failure delivered once: whichever source settles the item
/// first emits the status/error pair, and any later source finds it
/// already failed and stays silent. A protocol failure reaches the item
/// through the per-item bridge carrying the exact reason and usually
/// arrives first; a queue failure with no protocol event behind it (a
/// decode, DRM, or storage refusal) still lands here.
pub(crate) fn settle_failed(state: &Mutex<ItemView>, observer: &dyn ItemObserver, reason: &str) {
    if !state.lock().mark_failed(reason) {
        return;
    }
    observer.on_event(FfiItemEvent::StatusChanged {
        status: FfiItemStatus::Failed,
    });
    observer.on_event(FfiItemEvent::Error {
        error: reason.to_owned(),
    });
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
    /// Scoped event bus — set by `AudioPlayer::insert` so per-resource
    /// events (Hls/File/Audio) published during `Resource::new` are
    /// captured even when [`Self::add_observer`] is called later. Native-only:
    /// the wasm worker owns the queue and its event bus.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) bus: Mutex<Option<EventBus>>,
    /// Queue membership used to validate removal of an item.
    pub(crate) inserted: Mutex<bool>,
    config: FfiItemConfig,
    beat_grid: Result<Option<kithara::play::BeatGridSource>, crate::core::grid::GridSourceError>,
    /// Per-item event bridge translating resource events into
    /// [`ItemObserver`] callbacks. Native-only: the wasm worker routes
    /// item events through the main-thread event router instead (Wave 5).
    #[cfg(not(target_arch = "wasm32"))]
    event_bridge: Mutex<Option<ItemEventBridge>>,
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
            #[cfg(not(target_arch = "wasm32"))]
            bus: Mutex::default(),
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

    /// Whether the source preferences or prepared asset metadata identify a live stream.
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

    /// Resolve the currently prepared metadata. Platform SDKs perform asset
    /// preparation first; queue loading can also resolve these values.
    #[cfg_attr(
        all(),
        expect(
            clippy::needless_pass_by_value,
            reason = "UniFFI Lift trait requires owned Arc — FFI ABI contract"
        )
    )]
    pub fn load(&self, callback: Arc<dyn ItemLoadCallback>) {
        let result = self.state.lock().load_result();
        callback.on_complete(result);
    }

    /// Frozen source preferences for platform asset preparation.
    pub fn source_config(&self) -> FfiItemConfig {
        self.config.clone()
    }

    /// Commit prepared asset metadata without declaring queue playback ready.
    /// Decoder duration takes precedence and terminal failure remains sticky.
    ///
    /// # Errors
    /// Returns an invalid argument error for a non-finite or negative duration.
    pub fn prepare_metadata(
        &self,
        result: FfiItemLoadResult,
        duration_seconds: Option<f64>,
        is_live_stream: bool,
    ) -> Result<FfiItemLoadResult, FfiError> {
        if duration_seconds.is_some_and(|seconds| !seconds.is_finite() || seconds < 0.0) {
            return Err(FfiError::InvalidArgument {
                reason: "asset duration must be finite and non-negative".to_owned(),
            });
        }
        let mut view = self.state.lock();
        view.prepare_metadata(
            ItemMetadata {
                duration_sec: duration_seconds,
                load_result: result,
            },
            is_live_stream,
        );
        Ok(view.load_result())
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
            error: view.error.clone(),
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
    pub(crate) fn beat_grid(
        &self,
    ) -> Result<Option<&kithara::play::BeatGridSource>, crate::core::grid::GridSourceError> {
        self.beat_grid
            .as_ref()
            .map(Option::as_ref)
            .map_err(|error| *error)
    }

    /// The one place a queue-level track status reaches item state and
    /// item observers, on every platform.
    pub(crate) fn apply_track_status(&self, status: &FfiTrackStatus) {
        match status {
            FfiTrackStatus::Loaded => {
                if self.state.lock().mark_ready() {
                    self.observers.on_event(FfiItemEvent::StatusChanged {
                        status: FfiItemStatus::ReadyToPlay,
                    });
                }
            }
            FfiTrackStatus::Failed { reason } => self.settle_failed(reason),
            _ => {}
        }
    }

    /// The one entry for item events on every platform: folds `event`
    /// into item state, then delivers it to every registered observer.
    pub(crate) fn deliver(&self, event: FfiItemEvent) {
        deliver_item_event(&self.state, self.observers.as_ref(), event);
    }

    /// The observer set as one trait object, for bridges that own their
    /// sink.
    fn observer(&self) -> Arc<dyn ItemObserver> {
        Arc::clone(&self.observers) as Arc<dyn ItemObserver>
    }

    #[cfg(target_arch = "wasm32")]
    fn prime(&self, observer: &Arc<dyn ItemObserver>) {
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

    /// Orders subscription, admission, and wiring per item; retires wiring outside the guard.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn admit_bridge(
        &self,
        bus: EventBus,
        admit: impl FnOnce() -> Result<(), FfiError>,
    ) -> Result<(), FfiError> {
        let mut active = self.event_bridge.lock();
        let bridge = ItemEventBridge::spawn(
            bus.subscribe(),
            ItemTracker::new(self.observer(), Arc::clone(&self.state)),
            CancelToken::never(),
        );
        let result = admit();
        let retired = if result.is_ok() {
            (self.bus.lock().replace(bus), active.replace(bridge))
        } else {
            (Some(bus), Some(bridge))
        };
        drop(active);
        drop(retired);
        result
    }

    /// Wasm has no long-lived per-item bus bridge — the worker owns the
    /// queue and routes events through the main-thread router
    /// ([`crate::web::observer::router`]). What restart still needs to do
    /// is replay the item's cached [`ItemView`] to its observers, so they
    /// see the same initial event (`StatusChanged`) the native path emits
    /// when its bridge spawns.
    #[cfg(target_arch = "wasm32")]
    pub(crate) fn restart_bridge(&self) {
        self.prime(&self.observer());
    }

    /// [`settle_failed`] for this item's own state and observers.
    pub(crate) fn settle_failed(&self, reason: &str) {
        settle_failed(&self.state, self.observers.as_ref(), reason);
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
    use std::collections::HashMap;

    #[cfg(not(target_arch = "wasm32"))]
    use kithara::{
        assets::{AssetStore, StorageBackend},
        events::EventBus,
        host::HostConfig,
        platform::{
            sync::mpsc,
            thread,
            time::{Duration, Instant},
        },
        play::{PlayWorkerConfig, ResourcePrep, ResourceSrc},
        queue::QueueConfig,
    };
    #[cfg(not(target_arch = "wasm32"))]
    use kithara_audio::AudioEvent;
    #[cfg(not(target_arch = "wasm32"))]
    use kithara_config::Configure;
    #[cfg(not(target_arch = "wasm32"))]
    use kithara_test_utils::wait_until_blocking;

    use super::*;
    #[cfg(not(target_arch = "wasm32"))]
    use crate::{
        core::event_set::ItemBusEvent,
        native::pools::{self as native_pools, FfiQueue},
        pools::{FfiResourceConfig, FfiTrackSource, FfiWorker},
    };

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
            first_item.admit_bridge(first_bus, || {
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
            next_item.admit_bridge(next_bus, || {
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
                observer
                    .0
                    .lock()
                    .iter()
                    .any(|event| matches!(event, FfiItemEvent::DurationChanged { seconds: 43.0 }))
            })
            .expect("the reinserted resource keeps its bridge");
        });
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
        item.apply_track_status(&FfiTrackStatus::Loaded);
        assert_eq!(first.seen().len(), 2);
        assert_eq!(second.seen().len(), 2);

        item.remove_observer(first_id);
        item.deliver(FfiItemEvent::DurationChanged { seconds: 2.0 });
        assert_eq!(first.seen().len(), 2);
        assert_eq!(second.seen().len(), 3);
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
    fn loaded_after_failure_leaves_the_item_failed_and_silent() {
        let item = item_for("https://example.com/a.mp3");
        let observer = Arc::new(CountingObserver::default());
        item.add_observer(Arc::clone(&observer) as Arc<dyn ItemObserver>);
        item.apply_track_status(&FfiTrackStatus::Failed {
            reason: "decoder refused".to_owned(),
        });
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
        let failed = FfiTrackStatus::Failed {
            reason: "storage refused".to_owned(),
        };

        item.apply_track_status(&failed);
        item.apply_track_status(&failed);

        let state = item.state();
        assert_eq!(state.status, FfiItemStatus::Failed);
        assert_eq!(state.error.as_deref(), Some("storage refused"));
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
        assert_eq!(view.status(), FfiItemStatus::Unknown);
        assert_eq!(view.duration_sec(), 0.0);
    }

    #[kithara::test]
    fn prepared_metadata_exists_before_queue_readiness_and_survives_admission() {
        let item = item_for("https://example.com/prepared.mp3");
        let loaded = item
            .prepare_metadata(
                FfiItemLoadResult {
                    has_protected_content: true,
                    is_playable: true,
                },
                Some(120.0),
                false,
            )
            .expect("valid metadata");
        assert!(loaded.is_playable && loaded.has_protected_content);
        assert_eq!(item.state().status, FfiItemStatus::Unknown);
        assert_eq!(item.state().duration_seconds, Some(120.0));

        item.apply_track_status(&FfiTrackStatus::Loaded);
        assert_eq!(item.state().status, FfiItemStatus::ReadyToPlay);
        assert_eq!(item.state().duration_seconds, Some(120.0));
    }

    #[kithara::test]
    #[case::hls("https://example.com/radio.m3u8")]
    #[case::mp3("https://example.com/radio.mp3")]
    fn prepared_indefinite_source_is_live_and_playable(#[case] url: &str) {
        let item = item_for(url);
        assert!(!item.is_live_stream());
        item.prepare_metadata(
            FfiItemLoadResult {
                has_protected_content: false,
                is_playable: true,
            },
            None,
            true,
        )
        .expect("prepare an indefinite asset");
        assert!(item.is_live_stream());
        assert!(item.is_playable(123.0, Vec::new()));
        assert_eq!(item.state().status, FfiItemStatus::Unknown);
    }

    #[kithara::test]
    fn late_asset_preparation_cannot_replace_decoder_duration() {
        let item = item_for("https://example.com/prepared.mp3");
        item.deliver(FfiItemEvent::DurationChanged { seconds: 42.0 });
        item.prepare_metadata(
            FfiItemLoadResult {
                has_protected_content: true,
                is_playable: false,
            },
            Some(120.0),
            false,
        )
        .expect("valid metadata");
        assert_eq!(item.state().duration_seconds, Some(42.0));
        assert!(item.state.lock().load_result().is_playable);
        assert!(item.state.lock().load_result().has_protected_content);
    }

    #[kithara::test]
    fn unknown_duration_alone_does_not_identify_a_live_stream() {
        let item = item_for("https://example.com/unknown.mp3");
        item.prepare_metadata(
            FfiItemLoadResult {
                has_protected_content: false,
                is_playable: true,
            },
            None,
            false,
        )
        .expect("prepare unknown duration");
        assert!(!item.is_live_stream());
        assert!(!item.is_playable(0.0, Vec::new()));
    }

    #[kithara::test]
    fn failed_item_cannot_be_revived_by_asset_preparation() {
        let item = item_for("https://example.com/prepared.mp3");
        item.settle_failed("decoder failed");
        let result = item
            .prepare_metadata(
                FfiItemLoadResult {
                    has_protected_content: true,
                    is_playable: true,
                },
                Some(120.0),
                true,
            )
            .expect("valid metadata does not revive a failed item");
        assert!(!result.is_playable);
        assert_eq!(item.state().status, FfiItemStatus::Failed);
        assert_eq!(item.state().duration_seconds, None);
        assert!(!item.is_live_stream());
    }

    #[kithara::test]
    #[case::nan(f64::NAN)]
    #[case::infinity(f64::INFINITY)]
    #[case::negative(-1.0)]
    fn invalid_asset_duration_is_refused_before_mutating_metadata(#[case] seconds: f64) {
        let item = item_for("https://example.com/prepared.mp3");
        let result = item.prepare_metadata(
            FfiItemLoadResult {
                has_protected_content: true,
                is_playable: true,
            },
            Some(seconds),
            false,
        );
        assert!(matches!(result, Err(FfiError::InvalidArgument { .. })));
        assert_eq!(item.state().status, FfiItemStatus::Unknown);
        assert_eq!(item.state().duration_seconds, None);
        assert!(!item.state.lock().load_result().has_protected_content);
    }

    #[kithara::test]
    fn source_config_is_a_frozen_snapshot_including_item_headers() {
        let item = AudioPlayerItem::new(FfiItemConfig {
            headers: Some(HashMap::from([(
                "X-Item".to_owned(),
                "original".to_owned(),
            )])),
            ..FfiItemConfig::for_test("https://example.com/prepared.mp3")
        });
        let mut snapshot = item.source_config();
        snapshot
            .headers
            .as_mut()
            .expect("item headers")
            .insert("X-Item".to_owned(), "changed".to_owned());
        assert_eq!(
            item.source_config()
                .headers
                .expect("frozen headers")
                .get("X-Item")
                .map(String::as_str),
            Some("original")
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

    #[kithara::test]
    fn item_view_mark_failed_is_not_ready_and_zero_duration() {
        let mut view = ItemView::new(false);
        view.resolve_duration(42.0);
        assert!(view.mark_failed("test failure"));
        assert_eq!(view.status(), FfiItemStatus::Failed);
        assert_eq!(view.duration_sec(), 0.0);
    }

    /// Two independent sources settle a failed item — the protocol bridge and
    /// the queue — and each asks the view whether the pair is still its to
    /// emit. Only the transition itself may answer yes.
    #[kithara::test]
    fn item_view_mark_failed_reports_only_the_first_transition() {
        let mut view = ItemView::new(false);
        assert!(view.mark_failed("test failure"));
        assert!(!view.mark_failed("test failure"));
    }

    #[kithara::test]
    fn item_view_failure_is_sticky_over_resolve_duration() {
        let mut view = ItemView::new(false);
        assert!(view.mark_failed("test failure"));
        view.resolve_duration(42.0);
        assert_eq!(
            view.status(),
            FfiItemStatus::Failed,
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
        assert!(view.mark_failed("test failure"));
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
}
