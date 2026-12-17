use kithara::{
    events::{EventReceiver, TrackId},
    platform::{
        CancelToken,
        sync::{Arc, Mutex},
        thread::{JoinHandle, sleep, spawn_named},
        time::Duration,
        tokio::{self, sync::watch},
    },
    play::{PlayerEvent, SourceFailure},
    queue::{ItemEvent, QueueEvent, TrackStatus},
};
use kithara_config::Configure;

use super::pump::spawn_event_pump;
use crate::{
    core::event_set::QueueBusEvent,
    observer::PlayerObserver,
    pools::FfiQueueControl,
    registry::ItemRegistry,
    types::{
        FfiItemEvent, FfiPlayerEvent, FfiSourceFailure, FfiSyncSnapshot, FfiTimeRange,
        FfiTrackStatus,
    },
};

/// Where queue and player signals go: the player observer, the item
/// registry, and the identity of the item that is current right now.
///
/// The event task and the time thread share one router, so both read the
/// same current identity.
#[derive(fieldwork::Fieldwork)]
#[fieldwork(opt_in, with)]
pub(crate) struct Router {
    current: Mutex<Option<TrackId>>,
    items: Arc<Mutex<ItemRegistry>>,
    observer: Arc<dyn PlayerObserver>,
    #[field(with, option_set_some, vis = "pub(crate)")]
    queue: Option<FfiQueueControl>,
}

impl Router {
    /// Threshold for suppressing redundant time/duration updates (seconds).
    const TIME_UPDATE_THRESHOLD: f64 = 0.01;

    pub(crate) fn new(observer: Arc<dyn PlayerObserver>, items: Arc<Mutex<ItemRegistry>>) -> Self {
        Self {
            current: Mutex::new(None),
            items,
            observer,
            queue: None,
        }
    }

    fn dispatch(&self, event: &QueueBusEvent) {
        if let QueueBusEvent::Player(pe) = event {
            if let PlayerEvent::CurrentItemChanged { item } = pe {
                *self.current.lock() = *item;
            }
            self.route_player_event_to_item(pe);
            let Some(ffi_event) = FfiPlayerEvent::try_from(pe).ok() else {
                return;
            };
            self.observer.on_event(ffi_event);
            return;
        }
        if let QueueBusEvent::Queue(qe) = event {
            self.dispatch_queue_event(qe);
            return;
        }
        if let QueueBusEvent::Item(event) = event {
            self.dispatch_item_event(event);
            return;
        }
        if let Ok(ffi_event) = FfiPlayerEvent::try_from(event) {
            self.observer.on_event(ffi_event);
        }
    }

    fn dispatch_item_event(&self, event: &ItemEvent) {
        let (id, position) = match event {
            ItemEvent::PlaybackStalled { id, position }
            | ItemEvent::PlaybackLikelyToKeepUp { id, position, .. } => (*id, *position),
        };
        let Some(item) = self.items.lock().get(&id).cloned() else {
            return;
        };
        let position_ms = u64::try_from(position.as_millis()).unwrap_or(u64::MAX);
        item.deliver(match event {
            ItemEvent::PlaybackStalled { .. } => FfiItemEvent::UnderrunStarted { position_ms },
            ItemEvent::PlaybackLikelyToKeepUp { .. } => FfiItemEvent::UnderrunEnded { position_ms },
        });
    }

    /// Forward a queue event to the player observer. A status change is
    /// applied to its item first, and is dropped when the item is gone.
    fn dispatch_queue_event(&self, event: &QueueEvent) {
        if let QueueEvent::TrackMetadataChanged { id } = event
            && let Some(entry) = self.queue.as_ref().and_then(|queue| queue.track(*id))
        {
            let item = self.items.lock().get(id).cloned();
            if let Some(item) = item {
                item.deliver(FfiItemEvent::TrackMetadataChanged {
                    metadata: crate::types::FfiTrackMetadata::from(entry.metadata()),
                });
            }
        }
        if let QueueEvent::TrackStatusChanged { id, status } = event {
            let Some(item) = self.items.lock().get(id).cloned() else {
                return;
            };
            if matches!(status, TrackStatus::Loaded)
                && let Some(seconds) = self
                    .queue
                    .as_ref()
                    .and_then(|queue| queue.track_duration_seconds(*id))
            {
                item.deliver_duration_if_unset(seconds);
            }
            item.apply_track_status(&FfiTrackStatus::from(status.clone()));
        }
        if let Ok(ffi_event) = FfiPlayerEvent::try_from(event) {
            self.observer.on_event(ffi_event);
        }
    }

    /// Emit `make_event(value)` when `value` differs from `last` by more
    /// than [`Self::TIME_UPDATE_THRESHOLD`], tracking the last emitted
    /// value (and clearing it when the source goes empty).
    fn emit_if_changed(
        &self,
        value: Option<f64>,
        last: &mut Option<f64>,
        make_event: impl FnOnce(f64) -> FfiPlayerEvent,
    ) {
        match value {
            Some(v) if last.is_none_or(|prev| (prev - v).abs() > Self::TIME_UPDATE_THRESHOLD) => {
                self.observer.on_event(make_event(v));
                *last = Some(v);
            }
            None if last.is_some() => *last = None,
            _ => {}
        }
    }

    /// Push refreshed loaded ranges to the current item's observer when the
    /// polled buffered window moves. The window is the queue view's union of
    /// the cached span and the decoded frontier: `loadedTimeRanges` means
    /// "available without more network", which is the cached span, while the
    /// frontier stays a floor so the reported window never falls behind the
    /// playhead and pushes the host into a buffering deadlock.
    fn emit_loaded_ranges(&self, available: Option<f64>, last: &mut Option<(TrackId, f64)>) {
        let Some(available) = available else {
            *last = None;
            return;
        };
        let Some(track_id) = *self.current.lock() else {
            return;
        };
        if last.is_some_and(|(prev_id, prev)| {
            prev_id == track_id && (prev - available).abs() <= Self::TIME_UPDATE_THRESHOLD
        }) {
            return;
        }
        let Some(item) = self.items.lock().get(&track_id).cloned() else {
            return;
        };
        *last = Some((track_id, available));
        item.deliver(FfiItemEvent::LoadedRangesChanged {
            ranges: Self::loaded_ranges(available),
        });
    }

    /// Build loaded ranges from the available window.
    ///
    /// Reported as a single range `[0, available]`. An empty vec means
    /// nothing is available yet.
    fn loaded_ranges(available: f64) -> Vec<FfiTimeRange> {
        if available > 0.0 {
            vec![FfiTimeRange {
                start_seconds: 0.0,
                duration_seconds: available,
            }]
        } else {
            Vec::new()
        }
    }

    /// Forward item-addressed completion and failure to the item's observer.
    fn route_player_event_to_item(&self, event: &PlayerEvent) {
        let target = match event {
            PlayerEvent::ItemDidPlayToEnd { item } | PlayerEvent::ItemDidFail { item, .. } => {
                Some(item.id())
            }
            PlayerEvent::TimeControlStatusChanged { .. }
            | PlayerEvent::StatusChanged { .. }
            | PlayerEvent::RateChanged { .. }
            | PlayerEvent::PlaybackStarted { .. }
            | PlayerEvent::VolumeChanged { .. }
            | PlayerEvent::MuteChanged { .. }
            | PlayerEvent::CurrentItemChanged { .. }
            | PlayerEvent::PrerollCompleted { .. } => return,
        };
        let Some(track_id) = target else { return };
        let Some(item) = self.items.lock().get(&track_id).cloned() else {
            return;
        };
        let ffi_event = match event {
            PlayerEvent::ItemDidPlayToEnd { .. } => FfiItemEvent::DidReachEnd,
            PlayerEvent::ItemDidFail { fault, .. } => {
                item.settle_failed(FfiSourceFailure::from(SourceFailure::from(*fault)));
                FfiItemEvent::DidFail
            }
            PlayerEvent::TimeControlStatusChanged { .. }
            | PlayerEvent::StatusChanged { .. }
            | PlayerEvent::RateChanged { .. }
            | PlayerEvent::PlaybackStarted { .. }
            | PlayerEvent::VolumeChanged { .. }
            | PlayerEvent::MuteChanged { .. }
            | PlayerEvent::CurrentItemChanged { .. }
            | PlayerEvent::PrerollCompleted { .. } => return,
        };
        item.deliver(ffi_event);
    }
}

pub(crate) struct EventBridge {
    cancel: CancelToken,
    time_thread: Option<JoinHandle<()>>,
}

impl EventBridge {
    /// Polling interval for time/duration updates (~10 Hz).
    const TIME_POLL_INTERVAL_MS: u64 = 100;

    pub(crate) fn observe_sync(
        &self,
        mut state: watch::Receiver<FfiSyncSnapshot>,
        observer: Arc<dyn PlayerObserver>,
    ) {
        let cancel = self.cancel.clone();
        drop(tokio::task::spawn_on(&crate::FFI_RUNTIME, async move {
            loop {
                let snapshot = state.borrow_and_update().clone();
                observer.on_event(FfiPlayerEvent::SynchronizationChanged { state: snapshot });
                tokio::select! {
                    () = cancel.cancelled() => break,
                    changed = state.changed() => if changed.is_err() { break; },
                }
            }
        }));
    }

    /// Spawn background tasks that translate queue/player events into
    /// observer callbacks. Returns a bridge handle; dropping it cancels
    /// the tasks.
    pub(crate) fn spawn(
        rx: EventReceiver<QueueBusEvent>,
        router: Router,
        queue: FfiQueueControl,
        cancel: CancelToken,
    ) -> Self {
        let router = Arc::new(router);
        Self::spawn_event_task(rx, Arc::clone(&router), cancel.clone());
        let time_thread = Self::spawn_time_thread(queue, router, cancel.clone());
        Self {
            cancel,
            time_thread: Some(time_thread),
        }
    }

    /// Task that listens for queue events on the unified bus.
    fn spawn_event_task(
        rx: EventReceiver<QueueBusEvent>,
        router: Arc<Router>,
        cancel: CancelToken,
    ) {
        spawn_event_pump(rx, cancel, move |event| router.dispatch(event));
    }

    /// Dedicated OS thread that polls current time / duration / decoded
    /// frontier at ~10 Hz; the Host ticks the queue itself. Uses a plain thread
    /// instead of an async task to avoid blocking the single-threaded
    /// tokio runtime with sync locks held inside the engine.
    fn spawn_time_thread(
        queue: FfiQueueControl,
        router: Arc<Router>,
        cancel: CancelToken,
    ) -> JoinHandle<()> {
        spawn_named("kithara-ffi-time", move || {
            let interval = Duration::from_millis(Self::TIME_POLL_INTERVAL_MS);
            let mut last_time: Option<f64> = None;
            let mut last_duration: Option<f64> = None;
            let mut last_buffered: Option<(TrackId, f64)> = None;
            let mut last_tempo: Option<f64> = None;

            while !cancel.is_cancelled() {
                sleep(interval);
                let view = queue.playback_view();
                router.emit_if_changed(view.position, &mut last_time, |seconds| {
                    FfiPlayerEvent::TimeChanged { seconds }
                });
                router.emit_if_changed(view.duration, &mut last_duration, |seconds| {
                    FfiPlayerEvent::DurationChanged { seconds }
                });
                router.emit_loaded_ranges(view.buffered, &mut last_buffered);
                let tempo = crate::native::session::with_active(|host| {
                    Ok(f64::from(host.settings().tempo()))
                })
                .ok();
                if tempo != last_tempo {
                    last_tempo = tempo;
                    if let Some(beats_per_minute) = tempo {
                        router
                            .observer
                            .on_event(FfiPlayerEvent::SessionTempoChanged { beats_per_minute });
                    }
                }
            }
        })
    }
}

impl Drop for EventBridge {
    fn drop(&mut self) {
        self.cancel.cancel();
        if let Some(handle) = self.time_thread.take() {
            handle.join().ok();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        io::Error as IoError,
        num::NonZeroU16,
        sync::{Condvar, Mutex as StdMutex, PoisonError},
    };

    use kithara::{
        audio::{DecodeErrorKind, TrackFailureKind},
        decode::DecodeError,
        events::{Envelope, EventBus, SlotId, TrackId},
        host::{HostConfig, HostSettingsControl},
        net::NetError,
        output::{OfflineRenderRequest, OfflineRenderer, RenderSink, RenderSinkError},
        platform::{
            CancelScope,
            sync::{Arc, Mutex},
            thread::paced_backoff,
            tokio::{self, sync::broadcast, task::spawn_blocking},
        },
        play::{
            ItemRole, LoadRefusal, PlayWorkerConfig, PlaybackFault, ResourcePrep,
            SourceFailureKind, TimeControlStatus, TrackRef, TrackSettingsChange,
        },
        queue::{AdvanceReason, QueueConfig, QueueEvent, QueueRepeatMode, TrackStatus, Transition},
        stream::{SourceError, StreamError},
    };
    use kithara_file::{FileError, FileEvent};
    use kithara_hls::{HlsEvent, HlsFailure, OtherFailure};
    use kithara_test_fixtures::assets;
    use kithara_test_utils::kithara::hang_watchdog;

    use super::*;
    use crate::{
        core::event_set::ItemBusEvent,
        item::AudioPlayerItem,
        mock::{WaitOutcome, wait_for_eof_advance, wait_for_status},
        native::{
            bridge::tests::PumpLog,
            pools::{self as native_pools, FfiHost, FfiQueue},
        },
        observer::ItemObserver,
        pools::{self, FfiWorker},
        types::{
            FfiAdvanceReason, FfiCrossfadeLength, FfiCrossfadeSettings, FfiItemConfig,
            FfiItemEvent, FfiItemStatus, FfiRepeatMode, FfiSourceFailureKind,
        },
    };

    type QueueEventCase = (QueueEvent, fn(&FfiPlayerEvent) -> bool);

    #[derive(Default)]
    struct CollectingPlayerObserver {
        events: Mutex<Vec<FfiPlayerEvent>>,
    }

    impl CollectingPlayerObserver {
        fn take_events(&self) -> Vec<FfiPlayerEvent> {
            std::mem::take(&mut *self.events.lock())
        }
    }

    impl PlayerObserver for CollectingPlayerObserver {
        fn on_event(&self, event: FfiPlayerEvent) {
            self.events.lock().push(event);
        }
    }

    #[derive(Default)]
    struct CollectingItemObserver {
        changed: Condvar,
        events: StdMutex<Vec<FfiItemEvent>>,
    }

    impl CollectingItemObserver {
        fn take_events(&self) -> Vec<FfiItemEvent> {
            let mut events = self.events.lock().unwrap_or_else(PoisonError::into_inner);
            std::mem::take(&mut *events)
        }

        fn wait_for_events(&self, count: usize) {
            let (events, _) = self
                .changed
                .wait_timeout_while(
                    self.events.lock().unwrap_or_else(PoisonError::into_inner),
                    Duration::from_secs(2),
                    |events| events.len() < count,
                )
                .unwrap_or_else(PoisonError::into_inner);
            assert!(
                events.len() >= count,
                "timed out waiting for {count} item events, received {events:?}"
            );
        }
    }

    impl ItemObserver for CollectingItemObserver {
        fn on_event(&self, event: FfiItemEvent) {
            self.events
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(event);
            self.changed.notify_all();
        }
    }

    fn assert_send<T: Send>() {}

    fn routed_to(items: &Arc<Mutex<ItemRegistry>>, current: Option<TrackId>) -> Router {
        let observer: Arc<dyn PlayerObserver> = Arc::new(CollectingPlayerObserver::default());
        let router = Router::new(observer, Arc::clone(items));
        *router.current.lock() = current;
        router
    }

    fn item_config() -> FfiItemConfig {
        FfiItemConfig::for_test("https://example.com/quiet-intro.flac")
    }

    fn register_observed_item(
        items: &Arc<Mutex<ItemRegistry>>,
    ) -> (Arc<AudioPlayerItem>, Arc<CollectingItemObserver>) {
        let item = AudioPlayerItem::new(item_config());
        let observer = Arc::new(CollectingItemObserver::default());
        let item_observer: Arc<dyn ItemObserver> = observer.clone();
        item.add_observer(item_observer);
        items.lock().insert(item.track_id(), item.clone());
        (item, observer)
    }

    struct RegistryReadingObserver {
        items: Arc<Mutex<ItemRegistry>>,
        seen: Mutex<bool>,
    }

    impl ItemObserver for RegistryReadingObserver {
        fn on_event(&self, event: FfiItemEvent) {
            if matches!(event, FfiItemEvent::TrackMetadataChanged { .. }) {
                let items = self
                    .items
                    .try_lock()
                    .expect("metadata callback may reenter the registry");
                assert!(!items.is_empty());
                drop(items);
                *self.seen.lock() = true;
            }
        }
    }

    #[kithara::test]
    fn metadata_observers_can_reenter_the_item_registry() {
        crate::mock::offline();
        let owner = crate::native::session::insert_with(|worker, host| {
            FfiQueue::new(
                QueueConfig::with_factory(native_pools::factory(host.settings()))
                    .prep(ResourcePrep::builder().worker(worker).build())
                    .should_autoplay(false)
                    .build(),
            )
        })
        .expect("fixture queue");
        let items = Arc::new(Mutex::new(ItemRegistry::default()));
        let item = AudioPlayerItem::new(FfiItemConfig::for_test("/metadata-registry-test.wav"));
        items.lock().insert(item.track_id(), Arc::clone(&item));
        owner
            .control()
            .append_with_id(item.track_id(), item.url())
            .expect("queued item");
        let observer = Arc::new(RegistryReadingObserver {
            items: Arc::clone(&items),
            seen: Mutex::new(false),
        });
        item.add_observer(observer.clone() as Arc<dyn ItemObserver>);
        routed_to(&items, None)
            .with_queue(owner.control().clone())
            .dispatch_queue_event(&QueueEvent::TrackMetadataChanged {
                id: item.track_id(),
            });
        assert!(*observer.seen.lock());
        items.lock().clear();
    }

    #[kithara::test]
    fn underrun_edges_reach_the_named_item_after_the_current_item_changes() {
        let items = Arc::new(Mutex::new(ItemRegistry::default()));
        let (stalled, stalled_observer) = register_observed_item(&items);
        let (successor, successor_observer) = register_observed_item(&items);
        let router = routed_to(&items, Some(successor.track_id()));
        router.dispatch(&QueueBusEvent::Item(ItemEvent::PlaybackStalled {
            id: stalled.track_id(),
            position: Duration::from_millis(730),
        }));
        assert!(matches!(
            stalled_observer.take_events().as_slice(),
            [FfiItemEvent::UnderrunStarted { position_ms: 730 }]
        ));
        assert!(successor_observer.take_events().is_empty());
        router.dispatch(&QueueBusEvent::Item(ItemEvent::PlaybackLikelyToKeepUp {
            id: stalled.track_id(),
            position: Duration::from_millis(740),
            frames: 480,
        }));
        assert!(matches!(
            stalled_observer.take_events().as_slice(),
            [FfiItemEvent::UnderrunEnded { position_ms: 740 }]
        ));
        assert!(successor_observer.take_events().is_empty());
    }

    #[kithara::test]
    #[case::transport_first(true)]
    #[case::renderer_first(false)]
    fn one_renderer_stall_is_not_duplicated_by_transport_waiting(#[case] transport_first: bool) {
        let items = Arc::new(Mutex::new(ItemRegistry::default()));
        let (item, observer) = register_observed_item(&items);
        let router = routed_to(&items, Some(item.track_id()));
        let transport = QueueBusEvent::Player(PlayerEvent::TimeControlStatusChanged {
            status: TimeControlStatus::WaitingToPlay,
            reason: None,
        });
        let renderer = QueueBusEvent::Item(ItemEvent::PlaybackStalled {
            id: item.track_id(),
            position: Duration::from_millis(730),
        });
        if transport_first {
            router.dispatch(&transport);
            router.dispatch(&renderer);
        } else {
            router.dispatch(&renderer);
            router.dispatch(&transport);
        }
        let events = observer.take_events();
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(
                    event,
                    FfiItemEvent::DidStall | FfiItemEvent::UnderrunStarted { .. }
                ))
                .count(),
            1,
            "one physical stall produces one public stall notification"
        );
    }

    #[kithara::test]
    fn state_outlives_the_observer_that_saw_the_events() {
        let items = Arc::new(Mutex::new(ItemRegistry::default()));
        let (item, _observer) = register_observed_item(&items);
        let player_observer: Arc<dyn PlayerObserver> =
            Arc::new(CollectingPlayerObserver::default());

        Router::new(Arc::clone(&player_observer), Arc::clone(&items)).dispatch_queue_event(
            &QueueEvent::TrackStatusChanged {
                id: item.track_id(),
                status: TrackStatus::Failed(storage_refused()),
            },
        );

        let late = Arc::new(CollectingItemObserver::default());
        item.add_observer(late.clone() as Arc<dyn ItemObserver>);

        let state = item.state();
        assert_eq!(state.status, FfiItemStatus::Failed);
        assert_eq!(state.failure, Some(storage_refused().into()));
        assert!(late.take_events().is_empty());
    }

    fn storage_refused() -> SourceFailure {
        SourceFailure::new(SourceFailureKind::Forbidden, "storage refused")
    }

    fn queue_load_failed() -> SourceFailure {
        SourceFailure::new(SourceFailureKind::Other, "queue load failed")
    }

    fn assert_protocol_failure_is_not_duplicated(event: ItemBusEvent, expected: &FfiSourceFailure) {
        let root = EventBus::new(16);
        let scoped = root.scoped();
        let item = AudioPlayerItem::new(item_config());
        *item.inserted.lock() = true;
        item.deliver(FfiItemEvent::DurationChanged { seconds: 42.0 });

        let item_observer_impl = Arc::new(CollectingItemObserver::default());
        let item_observer: Arc<dyn ItemObserver> = item_observer_impl.clone();
        item.add_observer(item_observer);
        item.admit_bridge(scoped.clone(), false, || Ok(()))
            .expect("accepted resource wiring");

        let items = Arc::new(Mutex::new(ItemRegistry::default()));
        items.lock().insert(item.track_id(), item.clone());
        let player_observer_impl = Arc::new(CollectingPlayerObserver::default());
        let player_observer: Arc<dyn PlayerObserver> = player_observer_impl.clone();

        scoped.publish(event);
        item_observer_impl.wait_for_events(2);
        Router::new(Arc::clone(&player_observer), Arc::clone(&items)).dispatch_queue_event(
            &QueueEvent::TrackStatusChanged {
                id: item.track_id(),
                status: TrackStatus::Failed(queue_load_failed()),
            },
        );

        let item_events = item_observer_impl.take_events();
        assert_eq!(
            item_events.len(),
            2,
            "protocol failure must emit one item status/error pair, received {item_events:?}"
        );
        assert!(matches!(
            item_events.as_slice(),
            [
                FfiItemEvent::StatusChanged {
                    status: FfiItemStatus::Failed,
                },
                FfiItemEvent::Error { failure },
            ] if failure == expected
        ));
        assert_eq!(
            item.duration_sec(),
            0.0,
            "protocol failure must mark item failed"
        );
        assert!(matches!(
            player_observer_impl.take_events().as_slice(),
            [FfiPlayerEvent::TrackStatusChanged {
                item_id,
                status: FfiTrackStatus::Failed { failure },
            }] if *item_id == item.track_id() && *failure == queue_load_failed().into()
        ));
    }

    #[kithara::test]
    fn event_bridge_is_send() {
        assert_send::<EventBridge>();
    }

    /// Owned by the pump task alone, so its drop is that task's end.
    struct LoggedPlayerObserver(Arc<PumpLog<FfiPlayerEvent>>);

    impl PlayerObserver for LoggedPlayerObserver {
        fn on_event(&self, event: FfiPlayerEvent) {
            self.0.record(event);
        }
    }

    impl Drop for LoggedPlayerObserver {
        fn drop(&mut self) {
            self.0.release();
        }
    }

    fn track_load_failed(id: u64, reason: &str) -> QueueBusEvent {
        QueueBusEvent::Queue(QueueEvent::TrackLoadFailed {
            id: TrackId::from(id),
            failure: SourceFailure::new(SourceFailureKind::Other, reason),
            auto_skipped: false,
        })
    }

    /// Pump `rx` through the real player dispatch on a router of its own, so
    /// `log` records exactly what the player bridge delivers.
    fn pump_player(
        rx: EventReceiver<QueueBusEvent>,
        log: &Arc<PumpLog<FfiPlayerEvent>>,
        cancel: CancelToken,
    ) {
        let observer: Arc<dyn PlayerObserver> = Arc::new(LoggedPlayerObserver(Arc::clone(log)));
        let router = Router::new(observer, Arc::new(Mutex::new(ItemRegistry::default())));
        spawn_event_pump(rx, cancel, move |event| router.dispatch(event));
    }

    fn failure_reasons(log: &PumpLog<FfiPlayerEvent>) -> Vec<String> {
        log.take_events()
            .into_iter()
            .filter_map(|event| match event {
                FfiPlayerEvent::TrackLoadFailed { failure, .. } => Some(failure.detail),
                _ => None,
            })
            .collect()
    }

    /// The player pump hands every envelope to the router in publication
    /// order, so a member channel's sequence reaches the observer exactly as
    /// the bus sent it.
    #[kithara::test]
    fn the_player_pump_dispatches_in_publication_order() {
        let bus = EventBus::new(8);
        let log = Arc::new(PumpLog::default());
        let cancel = CancelToken::root();
        pump_player(bus.subscribe(), &log, cancel.clone());

        for (id, reason) in [(1_u64, "first"), (2, "second"), (3, "third")] {
            bus.publish(track_load_failed(id, reason));
        }
        log.wait_for_events(3);

        assert_eq!(failure_reasons(&log), ["first", "second", "third"]);
        cancel.cancel();
    }

    /// A burst that outruns the player bus drops its oldest envelopes; the
    /// pump keeps going through the lag gap and delivers what the bus kept,
    /// still in publication order.
    #[kithara::test]
    fn a_lagged_player_bus_still_reaches_the_retained_events() {
        const CAPACITY: usize = 2;

        let bus = EventBus::new(CAPACITY);
        let rx = bus.subscribe::<QueueBusEvent>();
        let log = Arc::new(PumpLog::default());
        let cancel = CancelToken::root();
        for (id, reason) in [(1_u64, "dropped"), (2, "kept"), (3, "last")] {
            bus.publish(track_load_failed(id, reason));
        }
        pump_player(rx, &log, cancel.clone());
        log.wait_for_events(2);

        assert_eq!(failure_reasons(&log), ["kept", "last"]);
        cancel.cancel();
    }

    /// Cancelling the token ends the player pump: it releases the router, and
    /// nothing published afterwards reaches the observer.
    #[kithara::test]
    fn a_cancelled_player_pump_stops_dispatching() {
        let bus = EventBus::new(8);
        let log = Arc::new(PumpLog::default());
        let cancel = CancelToken::root();
        pump_player(bus.subscribe(), &log, cancel.clone());
        bus.publish(track_load_failed(1, "before cancel"));
        log.wait_for_events(1);

        cancel.cancel();
        log.wait_for_release();

        bus.publish(track_load_failed(2, "after cancel"));
        assert_eq!(failure_reasons(&log), ["before cancel"]);
    }

    /// A closed player bus ends the pump and releases its router.
    #[kithara::test]
    fn a_closed_player_bus_ends_the_pump() {
        let bus = EventBus::new(8);
        let log = Arc::new(PumpLog::default());
        pump_player(bus.subscribe(), &log, CancelToken::root());

        drop(bus);

        log.wait_for_release();
        assert!(log.take_events().is_empty());
    }

    /// A protocol failure settles the item with the kind its typed cause
    /// classifies as: an unparseable playlist is unsupported media, and a
    /// refused key is a DRM refusal.
    #[kithara::test]
    #[case::playlist(HlsFailure::Playlist("boom".into()), FfiSourceFailureKind::UnsupportedMedia)]
    #[case::decryption(HlsFailure::Decryption("key refused".into()), FfiSourceFailureKind::DrmKeyRefused)]
    #[case::refused_segment(
        HlsFailure::Other(OtherFailure::net(
            "segment fetch failed",
            NetError::Status {
                status: NonZeroU16::new(401).expect("non-zero HTTP test status"),
                url: None,
                body: None,
                retry_after_secs: None,
            },
        )),
        FfiSourceFailureKind::AuthExpired
    )]
    fn hls_protocol_failure_is_not_duplicated_by_queue_status(
        #[case] error: HlsFailure,
        #[case] kind: FfiSourceFailureKind,
    ) {
        assert_protocol_failure_is_not_duplicated(
            ItemBusEvent::Hls(HlsEvent::Error {
                error: error.clone(),
            }),
            &FfiSourceFailure {
                kind,
                detail: error.to_string(),
            },
        );
    }

    /// A refused HLS segment classifies the same at the queue and at the FFI
    /// item. The reader-path refusal chain names the fetch's HTTP status, and
    /// the first settlement to reach the item is sticky — so the kind the
    /// queue classifies and the kind the item settles must never disagree.
    #[kithara::test]
    #[case::auth_401(401, SourceFailureKind::AuthExpired, FfiSourceFailureKind::AuthExpired)]
    #[case::forbidden_403(403, SourceFailureKind::Forbidden, FfiSourceFailureKind::Forbidden)]
    fn a_refused_segment_classifies_the_same_for_the_queue_and_the_item(
        #[case] status: u16,
        #[case] queue_kind: SourceFailureKind,
        #[case] ffi_kind: FfiSourceFailureKind,
    ) {
        let failure = SourceFailure::classify(&reader_refusal(status));

        assert_eq!(failure.kind, queue_kind, "queue classification");
        assert_eq!(
            FfiSourceFailure::from(&failure).kind,
            ffi_kind,
            "FFI classification"
        );
    }

    /// A segment refusal the way the reader path surfaces it now that the
    /// failed slot keeps its typed fetch cause: the open fails on the
    /// refusal's own chain, HTTP status included.
    fn reader_refusal(status: u16) -> LoadRefusal {
        LoadRefusal::Open(DecodeError::Io {
            source: IoError::other(StreamError::Source(SourceError::Net(NetError::Status {
                status: NonZeroU16::new(status).expect("non-zero HTTP status"),
                url: None,
                body: None,
                retry_after_secs: Some(30),
            }))),
        })
    }

    #[kithara::test]
    fn file_protocol_failure_is_not_duplicated_by_queue_status() {
        assert_protocol_failure_is_not_duplicated(
            ItemBusEvent::File(FileEvent::Error {
                error: FileError::Io("boom".into()),
            }),
            &FfiSourceFailure {
                kind: FfiSourceFailureKind::Other,
                detail: "io: boom".to_owned(),
            },
        );
    }

    /// Only HLS, File and Downloader errors convert to an item error, so a
    /// failure settled without one — a decode, DRM or storage refusal — has no
    /// protocol bridge behind it. The queue is then the only source the item
    /// has, and silence here is the item never learning it failed.
    #[kithara::test]
    fn queue_failure_without_a_protocol_event_still_reaches_the_item() {
        let item = AudioPlayerItem::new(item_config());
        *item.inserted.lock() = true;
        let item_observer_impl = Arc::new(CollectingItemObserver::default());
        let item_observer: Arc<dyn ItemObserver> = item_observer_impl.clone();
        item.add_observer(item_observer);
        let items = Arc::new(Mutex::new(ItemRegistry::default()));
        items.lock().insert(item.track_id(), item.clone());
        let player_observer: Arc<dyn PlayerObserver> =
            Arc::new(CollectingPlayerObserver::default());
        let refused = SourceFailure::new(
            SourceFailureKind::DrmKeyRefused,
            "decoder refused the stream",
        );

        Router::new(Arc::clone(&player_observer), Arc::clone(&items)).dispatch_queue_event(
            &QueueEvent::TrackStatusChanged {
                id: item.track_id(),
                status: TrackStatus::Failed(refused.clone()),
            },
        );

        assert!(matches!(
            item_observer_impl.take_events().as_slice(),
            [
                FfiItemEvent::StatusChanged {
                    status: FfiItemStatus::Failed,
                },
                FfiItemEvent::Error { failure },
            ] if *failure == FfiSourceFailure::from(&refused)
        ));
        assert_eq!(item.state().failure, Some(FfiSourceFailure::from(&refused)));
    }

    /// A post-open refusal reaches the item as a playback fault carrying its
    /// recovery classification through the copyable decode kind. The queue
    /// settled first, so sticky first-settlement keeps that failure and the
    /// fault neither replaces the state nor repeats the pair.
    #[kithara::test]
    fn a_post_open_refusal_after_the_queue_settlement_keeps_the_first_failure() {
        let item = AudioPlayerItem::new(item_config());
        *item.inserted.lock() = true;
        let item_observer_impl = Arc::new(CollectingItemObserver::default());
        let item_observer: Arc<dyn ItemObserver> = item_observer_impl.clone();
        item.add_observer(item_observer);
        let items = Arc::new(Mutex::new(ItemRegistry::default()));
        items.lock().insert(item.track_id(), item.clone());
        let player_observer: Arc<dyn PlayerObserver> =
            Arc::new(CollectingPlayerObserver::default());
        let router = Router::new(Arc::clone(&player_observer), Arc::clone(&items));
        let refused = SourceFailure::new(
            SourceFailureKind::RateLimited {
                retry_after_secs: Some(30),
            },
            "server rejected request",
        );

        router.dispatch_queue_event(&QueueEvent::TrackStatusChanged {
            id: item.track_id(),
            status: TrackStatus::Failed(refused.clone()),
        });
        router.route_player_event_to_item(&PlayerEvent::ItemDidFail {
            item: ItemRole::Outgoing(TrackRef::new(
                item.track_id(),
                SlotId::new(0),
                Arc::from("https://example.com/refused.flac"),
            )),
            fault: PlaybackFault::Source(TrackFailureKind::Decode {
                kind: DecodeErrorKind::Refused {
                    status: 429,
                    retry_after_secs: Some(30),
                },
            }),
        });

        assert_eq!(
            item.state().failure,
            Some(FfiSourceFailure::from(&refused)),
            "the queue settled first and keeps its classified failure"
        );
        assert!(matches!(
            item_observer_impl.take_events().as_slice(),
            [
                FfiItemEvent::StatusChanged {
                    status: FfiItemStatus::Failed,
                },
                FfiItemEvent::Error { failure },
                FfiItemEvent::DidFail,
            ] if *failure == FfiSourceFailure::from(&refused)
        ));
    }

    #[kithara::test]
    fn terminal_events_route_to_their_exact_item_when_sources_repeat() {
        let items = Arc::new(Mutex::new(ItemRegistry::default()));
        let (delayed, delayed_observer) = register_observed_item(&items);
        let (current, current_observer) = register_observed_item(&items);
        assert_ne!(delayed.track_id(), current.track_id());

        let router = routed_to(&items, Some(current.track_id()));
        let shared_src: Arc<str> = Arc::from("https://example.com/quiet-intro.flac");
        router.route_player_event_to_item(&PlayerEvent::ItemDidPlayToEnd {
            item: ItemRole::Background(TrackRef::new(
                delayed.track_id(),
                SlotId::new(1),
                Arc::clone(&shared_src),
            )),
        });

        assert!(matches!(
            delayed_observer.take_events().as_slice(),
            [FfiItemEvent::DidReachEnd]
        ));
        assert!(
            current_observer.take_events().is_empty(),
            "a delayed background EOF must not be delivered to the current item"
        );

        router.route_player_event_to_item(&PlayerEvent::ItemDidFail {
            item: ItemRole::Outgoing(TrackRef::new(
                delayed.track_id(),
                SlotId::new(0),
                shared_src,
            )),
            fault: PlaybackFault::Source(TrackFailureKind::Decode {
                kind: DecodeErrorKind::InvalidData,
            }),
        });

        let refused = FfiSourceFailure {
            kind: FfiSourceFailureKind::UnsupportedMedia,
            detail: "decode failure: InvalidData".to_owned(),
        };
        assert!(matches!(
            delayed_observer.take_events().as_slice(),
            [
                FfiItemEvent::StatusChanged {
                    status: FfiItemStatus::Failed,
                },
                FfiItemEvent::Error { failure },
                FfiItemEvent::DidFail
            ] if *failure == refused
        ));
        assert_eq!(
            delayed.state().failure,
            Some(refused),
            "a fault with no transport event still settles a typed failure on the item"
        );
        assert!(
            current_observer.take_events().is_empty(),
            "an outgoing failure must not be delivered to another item with the same source"
        );
    }

    #[kithara::test]
    fn a_current_item_event_updates_the_last_current_identity() {
        let items = Arc::new(Mutex::new(ItemRegistry::default()));
        let router = routed_to(&items, None);
        let id = TrackId::from(11_u64);

        router.dispatch(&QueueBusEvent::Player(PlayerEvent::CurrentItemChanged {
            item: Some(id),
        }));
        assert_eq!(*router.current.lock(), Some(id));
        router.dispatch(&QueueBusEvent::Queue(QueueEvent::CurrentTrackChanged {
            id: None,
        }));
        assert_eq!(*router.current.lock(), Some(id));
    }

    #[kithara::test]
    fn transport_waiting_alone_does_not_report_a_renderer_stall() {
        let items = Arc::new(Mutex::new(ItemRegistry::default()));
        let (_previous, previous_observer) = register_observed_item(&items);
        let (current, current_observer) = register_observed_item(&items);
        let router = routed_to(&items, Some(current.track_id()));

        router.route_player_event_to_item(&PlayerEvent::TimeControlStatusChanged {
            status: TimeControlStatus::WaitingToPlay,
            reason: None,
        });

        assert!(previous_observer.take_events().is_empty());
        assert!(current_observer.take_events().is_empty());
    }

    /// The queue can settle a track before the protocol bridge delivers its
    /// own error, so the pair must be owned by whoever arrives first rather
    /// than by a fixed source.
    #[kithara::test]
    fn a_second_queue_failure_does_not_repeat_the_pair() {
        let item = AudioPlayerItem::new(item_config());
        *item.inserted.lock() = true;
        let item_observer_impl = Arc::new(CollectingItemObserver::default());
        let item_observer: Arc<dyn ItemObserver> = item_observer_impl.clone();
        item.add_observer(item_observer);
        let items = Arc::new(Mutex::new(ItemRegistry::default()));
        items.lock().insert(item.track_id(), item.clone());
        let player_observer: Arc<dyn PlayerObserver> =
            Arc::new(CollectingPlayerObserver::default());
        let failed = QueueEvent::TrackStatusChanged {
            id: item.track_id(),
            status: TrackStatus::Failed(SourceFailure::new(
                SourceFailureKind::UnsupportedMedia,
                "decoder refused the stream",
            )),
        };

        let router = Router::new(player_observer, items);
        router.dispatch_queue_event(&failed);
        let _first_pair = item_observer_impl.take_events();
        router.dispatch_queue_event(&failed);

        assert!(
            item_observer_impl.take_events().is_empty(),
            "a settled item must report its terminal pair once"
        );
    }

    /// The available window covers the playhead, so loaded ranges built from
    /// it keep the item playable — unlike the old byte-ratio telemetry that
    /// under-reported a VBR-FLAC quiet intro (~0.66s decoded byte-ratio at a
    /// 0.917s playhead) and made the host pause into a buffering deadlock.
    #[kithara::test]
    fn loaded_ranges_cover_playhead() {
        let item = AudioPlayerItem::new(item_config());
        let ranges = Router::loaded_ranges(4.0);
        assert!(item.is_playable(0.917, ranges));
    }

    /// A fully cached track reports its whole span, not just what a decoder
    /// running a few seconds ahead of the playhead has produced.
    #[kithara::test]
    fn loaded_ranges_cover_the_cached_span() {
        let ranges = Router::loaded_ranges(120.0);
        assert_eq!(ranges.len(), 1);
        assert!((ranges[0].duration_seconds - 120.0).abs() < f64::EPSILON);
    }

    #[kithara::test]
    fn loaded_ranges_empty_when_nothing_is_available() {
        assert!(Router::loaded_ranges(0.0).is_empty());
    }

    #[kithara::test]
    fn loaded_ranges_reemit_after_current_item_changes_even_at_matching_value() {
        let items = Arc::new(Mutex::new(ItemRegistry::default()));
        let (first, first_observer) = register_observed_item(&items);
        let (second, second_observer) = register_observed_item(&items);
        let router = routed_to(&items, Some(first.track_id()));
        let mut last = None;

        router.emit_loaded_ranges(Some(120.0), &mut last);
        assert!(matches!(
            first_observer.take_events().as_slice(),
            [FfiItemEvent::LoadedRangesChanged { ranges }]
                if ranges.len() == 1 && (ranges[0].duration_seconds - 120.0).abs() < f64::EPSILON
        ));
        assert!(second_observer.take_events().is_empty());

        router.emit_loaded_ranges(Some(120.0), &mut last);
        assert!(
            first_observer.take_events().is_empty(),
            "unchanged buffered span on the same item must stay suppressed"
        );

        router.dispatch(&QueueBusEvent::Player(PlayerEvent::CurrentItemChanged {
            item: Some(second.track_id()),
        }));
        router.emit_loaded_ranges(Some(120.0), &mut last);
        assert!(matches!(
            second_observer.take_events().as_slice(),
            [FfiItemEvent::LoadedRangesChanged { ranges }]
                if ranges.len() == 1 && (ranges[0].duration_seconds - 120.0).abs() < f64::EPSILON
        ));
    }

    #[kithara::test]
    fn current_track_advance_emits_advanced_only() {
        let observer_impl = Arc::new(CollectingPlayerObserver::default());
        let observer: Arc<dyn PlayerObserver> = observer_impl.clone();
        let items = Arc::new(Mutex::new(ItemRegistry::default()));
        let item_id = TrackId::from(7_u64);

        Router::new(Arc::clone(&observer), Arc::clone(&items)).dispatch_queue_event(
            &QueueEvent::CurrentTrackAdvance {
                id: Some(item_id),
                reason: AdvanceReason::UserNext,
            },
        );

        let events = observer_impl.take_events();
        assert_eq!(events.len(), 1);
        assert!(matches!(
            &events[0],
            FfiPlayerEvent::CurrentItemAdvanced {
                item_id: Some(id),
                reason: FfiAdvanceReason::UserNext,
            } if *id == item_id
        ));
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, FfiPlayerEvent::CurrentItemChanged { .. }))
        );
    }

    #[kithara::test]
    fn repeat_mode_changed_maps_to_ffi_repeat_mode() {
        let observer_impl = Arc::new(CollectingPlayerObserver::default());
        let observer: Arc<dyn PlayerObserver> = observer_impl.clone();
        let items = Arc::new(Mutex::new(ItemRegistry::default()));

        Router::new(Arc::clone(&observer), Arc::clone(&items)).dispatch_queue_event(
            &QueueEvent::RepeatModeChanged {
                mode: QueueRepeatMode::All,
            },
        );

        assert!(matches!(
            observer_impl.take_events().as_slice(),
            [FfiPlayerEvent::RepeatModeChanged {
                mode: FfiRepeatMode::All,
            }]
        ));
    }

    #[kithara::test]
    fn track_load_failed_passes_reason_and_auto_skipped() {
        let observer_impl = Arc::new(CollectingPlayerObserver::default());
        let observer: Arc<dyn PlayerObserver> = observer_impl.clone();
        let items = Arc::new(Mutex::new(ItemRegistry::default()));
        let item_id = TrackId::from(11_u64);

        Router::new(Arc::clone(&observer), Arc::clone(&items)).dispatch_queue_event(
            &QueueEvent::TrackLoadFailed {
                id: item_id,
                failure: SourceFailure::new(SourceFailureKind::TransientNetwork, "network timeout"),
                auto_skipped: true,
            },
        );

        assert!(matches!(
            observer_impl.take_events().as_slice(),
            [FfiPlayerEvent::TrackLoadFailed {
                item_id: id,
                failure,
                auto_skipped: true,
            }] if *id == item_id
                && failure.kind == FfiSourceFailureKind::TransientNetwork
                && failure.detail == "network timeout"
        ));
    }

    #[kithara::test]
    fn queue_dispatch_forwards_every_remaining_host_event() {
        let item_id = TrackId::from(17_u64);
        let cases: [QueueEventCase; 7] = [
            (
                QueueEvent::TrackAdded {
                    id: item_id,
                    index: 2,
                },
                |event| matches!(event, FfiPlayerEvent::TrackAdded { item_id: id, index: 2 } if *id == TrackId::from(17_u64)),
            ),
            (
                QueueEvent::TrackRemoved { id: item_id },
                |event| matches!(event, FfiPlayerEvent::TrackRemoved { item_id: id } if *id == TrackId::from(17_u64)),
            ),
            (
                QueueEvent::CurrentTrackChanged { id: Some(item_id) },
                |event| matches!(event, FfiPlayerEvent::CurrentItemChanged { item_id: Some(id) } if *id == TrackId::from(17_u64)),
            ),
            (QueueEvent::QueueEnded, |event| {
                matches!(event, FfiPlayerEvent::QueueEnded)
            }),
            (
                QueueEvent::CrossfadeStarted {
                    settings: kithara::play::CrossfadeSettings {
                        duration: kithara::play::CrossfadeLength::Seconds(3.5),
                        ..Default::default()
                    },
                },
                |event| {
                    matches!(
                        event,
                        FfiPlayerEvent::CrossfadeStarted {
                            settings: FfiCrossfadeSettings {
                                duration: FfiCrossfadeLength::Seconds(3.5),
                                ..
                            }
                        }
                    )
                },
            ),
            (
                QueueEvent::CrossfadeSettingsChanged {
                    settings: kithara::play::CrossfadeSettings {
                        duration: kithara::play::CrossfadeLength::Seconds(4.0),
                        ..Default::default()
                    },
                },
                |event| {
                    matches!(
                        event,
                        FfiPlayerEvent::CrossfadeSettingsChanged {
                            settings: FfiCrossfadeSettings {
                                duration: FfiCrossfadeLength::Seconds(4.0),
                                ..
                            }
                        }
                    )
                },
            ),
            (
                QueueEvent::NextTrackReady {
                    id: item_id,
                    index: 3,
                },
                |event| matches!(event, FfiPlayerEvent::NextTrackReady { item_id: id, index: 3 } if *id == TrackId::from(17_u64)),
            ),
        ];
        let observer_impl = Arc::new(CollectingPlayerObserver::default());
        let observer: Arc<dyn PlayerObserver> = observer_impl.clone();
        let items = Arc::new(Mutex::new(ItemRegistry::default()));

        for (source, preserves_contract) in &cases {
            Router::new(Arc::clone(&observer), Arc::clone(&items)).dispatch_queue_event(source);
            let events = observer_impl.take_events();
            let [event] = events.as_slice() else {
                panic!("expected one forwarded event for {source:?}, received {events:?}");
            };
            assert!(preserves_contract(event), "unexpected event: {event:?}");
        }
    }

    struct Discard;

    impl RenderSink for Discard {
        fn write(&mut self, _samples: &[f32]) -> Result<(), RenderSinkError> {
            Ok(())
        }
    }

    #[hang_watchdog(timeout = Duration::from_secs(1))]
    #[kithara::flash(io)]
    fn wait_for_host_event(
        host: &mut FfiHost,
        events: &mut EventReceiver<QueueBusEvent>,
        frame: &mut u64,
        is_awaited: impl Fn(&QueueBusEvent) -> bool,
    ) -> bool {
        let deadline = kithara::platform::time::WallInstant::now() + Duration::from_millis(2000);
        let cancel = CancelScope::new(None);
        loop {
            hang_tick!();
            match events.try_recv() {
                Ok(Envelope { event, .. }) => {
                    hang_reset!();
                    if is_awaited(&event) {
                        return true;
                    }
                }
                Err(broadcast::error::TryRecvError::Lagged(_)) => {
                    hang_reset!();
                }
                Err(broadcast::error::TryRecvError::Closed) => {
                    return false;
                }
                Err(broadcast::error::TryRecvError::Empty) => {
                    let request = OfflineRenderRequest::builder()
                        .spec(kithara::signal::AudioSpec::stereo(host.sample_rate()))
                        .frames(*frame..*frame + 512)
                        .build();
                    host.render(&request, &cancel.token(), &mut Discard)
                        .expect("offline render");
                    *frame += 512;
                    hang_park!(|remaining: Duration| sleep(
                        remaining.min(Duration::from_millis(5))
                    ));
                }
            }
            if kithara::platform::time::WallInstant::now() >= deadline {
                return false;
            }
        }
    }

    #[hang_watchdog(timeout = Duration::from_secs(1))]
    #[kithara::flash(io)]
    async fn completed<T>(task: tokio::task::JoinHandle<T>) -> T {
        while !task.is_finished() {
            hang_tick!();
            kithara::platform::time::sleep(Duration::from_millis(10)).await;
        }
        let result = task.await.expect("FFI test task completes");
        hang_reset!();
        result
    }

    /// A counted pool waiter yields its clock credit while the named worker exits.
    #[hang_watchdog(timeout = Duration::from_secs(1))]
    #[kithara::flash(io)]
    fn joined(thread: JoinHandle<()>) -> std::thread::Result<()> {
        while !thread.is_finished() {
            hang_park!(|remaining: Duration| paced_backoff(
                remaining.min(Duration::from_millis(10))
            ));
        }
        hang_reset!();
        thread.join()
    }

    /// Offline Host drives repeat-one while the FFI polling observer survives the reload.
    #[kithara::test(tokio)]
    #[hang_watchdog]
    async fn polling_thread_replays_a_consumed_track_after_eof() {
        let runtime = tokio::runtime::Handle::current();
        completed(spawn_blocking(move || replay_consumed_track(runtime))).await;
        hang_reset!();
    }

    #[hang_watchdog]
    fn replay_consumed_track(runtime: tokio::runtime::Handle) {
        let pools = pools::build().expect("valid FFI pool policy");
        let worker = FfiWorker::new(
            PlayWorkerConfig::builder(pools.clone())
                .runtime(Some(runtime))
                .build(),
        );
        let prep = ResourcePrep::builder().worker(worker).build();
        let mut host =
            native_pools::host(HostConfig::offline(pools).build()).expect("offline FFI Host");
        let owner = host
            .insert(FfiQueue::new(
                QueueConfig::with_factory(native_pools::factory(host.settings()))
                    .prep(prep)
                    .build(),
            ))
            .expect("INVARIANT: the FFI test Host accepts its allocated Queue");
        let queue = owner.control().clone();
        let mut events = queue.subscribe();
        queue.set_repeat(kithara::queue::RepeatMode::One);
        queue
            .configure_track(TrackSettingsChange::Speed(1.0))
            .expect("a finite rate is accepted");
        let track = assets::sine_wav_a440_100_frames()
            .path()
            .expect("the short decoder WAV lives on disk");
        let id = queue
            .append(track.to_string_lossy().into_owned())
            .expect("open queue accepts a local track");
        let mut frame = 0;
        let loaded = wait_for_host_event(
            &mut host,
            &mut events,
            &mut frame,
            |event| matches!(event, QueueBusEvent::Queue(QueueEvent::TrackStatusChanged { id: seen, status: TrackStatus::Loaded }) if *seen == id),
        );
        assert!(
            loaded,
            "real local track must load before playback; wait: {loaded}"
        );
        hang_reset!();
        let cancel = CancelToken::root();
        let observer: Arc<dyn PlayerObserver> = Arc::new(CollectingPlayerObserver::default());
        let thread = EventBridge::spawn_time_thread(
            queue.clone(),
            Arc::new(Router::new(
                observer,
                Arc::new(Mutex::new(ItemRegistry::default())),
            )),
            cancel.clone(),
        );
        queue
            .select(id, Transition::None)
            .expect("loaded track starts through the real queue lifecycle");
        let replay = wait_for_host_event(
            &mut host,
            &mut events,
            &mut frame,
            |event| matches!(event, QueueBusEvent::Queue(QueueEvent::CurrentTrackAdvance { reason: AdvanceReason::NaturalEof, id: Some(seen) }) if *seen == id),
        );
        let status = queue.track(id).map(|entry| entry.status);
        cancel.cancel();
        let joined = joined(thread);
        host.remove(&owner)
            .expect("INVARIANT: the FFI test Queue detaches from its Host");
        drop(owner);
        assert!(
            replay,
            "tick after EOF must replay the consumed repeat-one track; wait: {replay}, status: {status:?}"
        );
        assert!(
            joined.is_ok(),
            "polling thread must survive the reload it starts"
        );
        hang_reset!();
    }

    /// The process Host's deck clock drives `Queue::tick`, including
    /// repeat-one replay, with no FFI thread ticking the queue.
    #[kithara::test(tokio)]
    #[hang_watchdog(timeout = Duration::from_secs(1))]
    async fn the_process_host_replays_a_consumed_repeat_one_track_after_eof() {
        crate::mock::offline();
        let store = crate::asset::FfiAssetStore::for_test();
        let queue_store = store.handle().expect("open fixture store");
        // The FFI surface calls the session from the caller's thread, never
        // from a runtime worker.
        let owner = completed(spawn_blocking(move || {
            crate::native::session::insert_with(|worker, host| {
                let prep = ResourcePrep::builder().worker(worker).build();
                FfiQueue::new(
                    QueueConfig::with_factory(native_pools::factory(host.settings()))
                        .prep(prep)
                        .store(queue_store)
                        .build(),
                )
            })
        }))
        .await
        .expect("INVARIANT: the FFI test Host accepts its allocated Queue");
        let queue = owner.control().clone();
        let mut events = queue.subscribe();
        let track = assets::sine_wav_a440_100_frames()
            .path()
            .expect("the short decoder WAV lives on disk");
        let setup = queue.clone();
        let id = completed(spawn_blocking(move || {
            setup.set_repeat(kithara::queue::RepeatMode::One);
            setup
                .configure_track(TrackSettingsChange::Speed(1.0))
                .expect("a finite rate is accepted");
            let id = setup.append(track.to_string_lossy().into_owned())?;
            setup.select(id, Transition::None)?;
            Ok::<_, kithara::queue::QueueError>(id)
        }))
        .await
        .expect("open queue accepts a local track");
        let loaded = wait_for_status(&mut events, id, TrackStatus::Loaded, 2000).await;
        assert!(
            loaded.observed(),
            "real local track must load before playback; wait: {loaded}"
        );

        let selecting = queue.clone();
        completed(spawn_blocking(move || {
            selecting.select(id, Transition::None)
        }))
        .await
        .expect("loaded track starts through the real queue lifecycle");

        let cancel = CancelScope::new(None);
        let render_cancel = cancel.token();
        let rendering = spawn_blocking(move || crate::mock::render_until_cancelled(&render_cancel));
        let replay = wait_for_eof_advance(&mut events, id, 2000).await;
        cancel.cancel();
        completed(rendering)
            .await
            .expect("the process Host renders until the replay event");
        let status = queue.track(id).map(|entry| entry.status);
        let owner = completed(spawn_blocking(move || {
            crate::native::session::remove(&owner)
                .expect("INVARIANT: the FFI test Queue detaches from its Host");
            owner
        }))
        .await;
        drop(owner);

        assert!(
            replay.observed(),
            "tick after EOF must replay the consumed repeat-one track; wait: {replay}, status: {status:?}"
        );
    }

    /// A burst that outruns the bus drops the oldest envelopes and keeps
    /// delivering, so a wait must survive the gap instead of reading it as
    /// the awaited event never arriving.
    #[kithara::test(tokio)]
    async fn a_wait_survives_a_lagged_bus_and_still_observes_the_next_event() {
        const CAPACITY: usize = 4;

        let bus = EventBus::new(CAPACITY);
        let mut events = bus.subscribe::<QueueBusEvent>();
        let id = TrackId::from(23_u64);

        for _ in 0..=CAPACITY {
            bus.publish(QueueEvent::TrackStatusChanged {
                id,
                status: TrackStatus::Loading,
            });
        }
        bus.publish(QueueEvent::CurrentTrackAdvance {
            reason: AdvanceReason::NaturalEof,
            id: Some(id),
        });

        let outcome = wait_for_eof_advance(&mut events, id, 2000).await;
        assert!(
            outcome.observed(),
            "a dropped burst must not end the wait; wait: {outcome}"
        );
        assert!(
            matches!(&outcome, WaitOutcome::Observed { lagged, .. } if *lagged > 0),
            "the burst must outrun the bus, else the wait never met a gap; wait: {outcome}"
        );
    }
}
