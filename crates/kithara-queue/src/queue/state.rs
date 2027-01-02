use std::collections::VecDeque;

#[cfg(feature = "sources")]
use kithara_assets::AssetStore;
use kithara_bufpool::HasPool;
use kithara_command::answering_mailbox;
use kithara_events::{EventBus, TrackId};
#[cfg(feature = "sources")]
use kithara_platform::tokio::runtime::Handle as RuntimeHandle;
use kithara_platform::{CancelScope, CancelToken};
use kithara_play::{
    PlayError, Player, PlayerEvent, PlayerFactory, SeekBatch, SourceBinding, SourceLifetime, Track,
    TrackFactory, TrackStatus as PlayingStatus,
};
use kithara_signal::{FrameCount, SessionFrame};

use super::{
    QueueMailbox, QueuePostbox,
    meter::MeterReaders,
    slots::{Role, Slots},
    transition::PendingMaterial,
    types::{MaterialEntry, PendingHandover, SeekPosition, Target},
    view::{DeckObservation, QueueView},
};
#[cfg(feature = "sources")]
use crate::loader::Loader;
use crate::{QueueConfig, QueueEvent, navigation::NavigationState, track::Tracks};

/// Cloneable command capability and the queue's published state.
/// Commands answer after the owner accepts and sends them; executor effects
/// enter the published state on their receipts.
///
/// Effects belong to the deck, so no control addresses an effect of one item:
/// ```compile_fail
/// fn bind<S>(queue: &kithara_queue::QueueControl<S>)
/// where
///     S: kithara_bufpool::HasPool<u8> + Send + Sync + 'static,
/// {
///     let _ = queue.eq_band(0, 0);
/// }
/// ```
#[derive_where::derive_where(Clone)]
pub struct QueueControl<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    pub(super) postbox: QueuePostbox<S>,
    pub(super) view: QueueView<S>,
    pub(super) bus: EventBus,
    pub(super) source_lifetime: SourceLifetime,
}

pub struct Queue<S, F = PlayerFactory>
where
    S: HasPool<u8> + Send + Sync + 'static,
    F: TrackFactory,
{
    pub(super) config: QueueConfig<S, F>,
    pub(super) tracks: Tracks<S>,
    pub(super) navigation: NavigationState,
    pub(super) current: Option<TrackId>,
    pub(super) held_position: Option<SeekPosition>,
    pub(super) target: Option<Target>,
    pub(super) pending_handover: Option<PendingHandover>,
    pub(super) material: VecDeque<PendingMaterial<S>>,
    pub(super) starting_material: Option<(TrackId, MaterialEntry)>,
    pub(super) active: Slots<F::Track>,
    pub(super) postbox: QueuePostbox<S>,
    pub(super) mailbox: QueueMailbox<S>,
    pub(super) view: QueueView<S>,
    pub(super) bus: EventBus,
    pub(super) source_binding: SourceBinding,
    #[cfg(feature = "sources")]
    pub(super) loader: Option<Loader<S>>,
    pub(super) shutdown: CancelToken,
    pub(super) events: Vec<QueueEvent>,
    pub(super) clock: Option<(SessionFrame, FrameCount)>,
    pub(super) deck: DeckObservation,
    pub(super) meters: MeterReaders,
}

impl<S, F> Queue<S, F>
where
    S: HasPool<u8> + Send + Sync + 'static,
    F: TrackFactory,
{
    #[must_use]
    pub fn new(mut config: QueueConfig<S, F>) -> Self {
        let shutdown = CancelScope::new(config.cancel.clone()).token();
        if let Some(prep) = &mut config.prep {
            prep.cancel = Some(shutdown.clone());
        }
        let bus = config
            .prep
            .as_ref()
            .map_or_else(EventBus::default, |prep| prep.bus.clone());
        let (postbox, mailbox) = answering_mailbox();
        let mut navigation = NavigationState::new(config.max_history_size);
        navigation.set_playback_order(config.playback_order, &[], None);
        let tracks = Tracks::default();
        let deck = DeckObservation::new(config.mixer);
        let view = QueueView::new(&tracks, &navigation, &config, deck.clone());
        Self {
            #[cfg(feature = "sources")]
            loader: config.prep.as_ref().map(|prep| {
                let store = config.store.clone().unwrap_or_else(|| {
                    AssetStore::builder(prep.worker.pools().clone())
                        .cancel(shutdown.child())
                        .build()
                });
                Loader::new(
                    prep.clone(),
                    store,
                    config.downloader.clone(),
                    config
                        .runtime
                        .clone()
                        .or_else(|| RuntimeHandle::try_current().ok()),
                    postbox.clone(),
                )
            }),
            active: Slots::new(config.mixer.slots().get()),
            config,
            tracks,
            navigation,
            current: None,
            held_position: None,
            target: None,
            pending_handover: None,
            material: VecDeque::new(),
            starting_material: None,
            postbox,
            mailbox,
            view,
            bus,
            source_binding: SourceBinding::new(),
            shutdown,
            events: Vec::new(),
            clock: None,
            deck,
            meters: MeterReaders::default(),
        }
    }

    pub(super) fn active_current_index(&self) -> Option<usize> {
        self.active.position(|active| active.role == Role::Current)
    }

    pub(super) fn announce(&mut self, event: QueueEvent) {
        self.events.extend(self.tracks.drain_events());
        self.events.push(event);
    }

    #[must_use]
    pub fn control(&self) -> QueueControl<S> {
        QueueControl {
            postbox: self.postbox.clone(),
            view: self.view.clone(),
            bus: self.bus.clone(),
            source_lifetime: self.source_binding.lifetime(),
        }
    }

    #[must_use]
    pub fn current_track(&self) -> Option<&F::Track> {
        self.active
            .iter()
            .find(|active| {
                active.role == Role::Current
                    && !matches!(
                        active.track.snapshot().as_ref().status,
                        PlayingStatus::Ended { .. }
                            | PlayingStatus::Failed { .. }
                            | PlayingStatus::Released
                    )
            })
            .map(|active| &active.track)
    }

    pub(super) fn earliest(&self) -> Result<SessionFrame, PlayError> {
        self.clock
            .map(|(now, delivery)| now + delivery)
            .ok_or(PlayError::Untimed)
    }

    pub(super) fn ensure_open(&self) -> Result<(), PlayError> {
        if self.shutdown.is_cancelled() {
            Err(PlayError::Closed)
        } else {
            Ok(())
        }
    }

    pub(super) fn initial_load_pending(&self) -> bool {
        !self.shutdown.is_cancelled()
            && self.current.is_none()
            && self.target.is_none()
            && !self
                .active
                .iter()
                .any(|active| active.role == Role::Current)
            && self.tracks.records().iter().any(|record| {
                !matches!(
                    record.status,
                    crate::TrackStatus::Cancelled | crate::TrackStatus::Failed(_)
                )
            })
    }

    pub(super) fn navigation_cursor(&self) -> Option<TrackId> {
        self.target.map(|target| target.to).or(self.current)
    }

    pub(super) fn publish(&mut self) {
        self.settle_held_position();
        self.events.extend(self.tracks.drain_events());

        let snapshot = self.queue_snapshot();
        let previous = self.view.read();
        let rate = snapshot.applied_rate();
        let rate_changed = previous.applied_rate() != rate;
        let previous_mix = previous.deck.mix;
        let mix = snapshot.deck.mix;
        let upcoming_changed = previous.upcoming != snapshot.upcoming;
        self.view.publish(snapshot);

        if rate_changed {
            self.bus.publish(PlayerEvent::RateChanged { rate });
        }
        if previous_mix.volume() != mix.volume() {
            self.bus.publish(PlayerEvent::VolumeChanged {
                volume: f32::from(mix.volume()),
            });
        }
        if previous_mix.muted() != mix.muted() {
            self.bus
                .publish(PlayerEvent::MuteChanged { muted: mix.muted() });
        }
        for event in self.events.drain(..) {
            if let QueueEvent::CurrentTrackChanged { id } = &event {
                self.bus
                    .publish(PlayerEvent::CurrentItemChanged { item: *id });
            }
            self.bus.publish(event);
        }
        if upcoming_changed {
            self.bus.publish(QueueEvent::UpcomingChanged);
        }
    }

    pub(super) fn selectable_ids(&self) -> Vec<TrackId> {
        let cursor = self.navigation_cursor();
        self.tracks
            .records()
            .iter()
            .filter(|record| {
                self.current == Some(record.id)
                    || cursor == Some(record.id)
                    || !matches!(
                        record.status,
                        crate::TrackStatus::Cancelled | crate::TrackStatus::Failed(_)
                    )
            })
            .map(|record| record.id)
            .collect()
    }

    fn settle_held_position(&mut self) {
        let Some(seek) = self.held_position else {
            return;
        };
        let (item, signal_origin) = match seek {
            SeekPosition::Held(_) => return,
            SeekPosition::Opening {
                item,
                signal_origin,
                ..
            }
            | SeekPosition::Pending {
                item,
                signal_origin,
                ..
            } => (item, signal_origin),
        };
        let Some(active) = self
            .shown_index()
            .and_then(|index| self.active.get_mut(index))
            .filter(|active| active.item == item && active.signal_origin == signal_origin)
        else {
            self.held_position = None;
            return;
        };
        let SeekPosition::Pending { sent, segment, .. } = seek else {
            return;
        };
        let epoch = self.deck.mixer.epoch;
        let settled = match sent {
            Some(SeekBatch::Deck(_)) => segment.is_some_and(|segment| {
                let mut snapshot = active.track.snapshot();
                let track = snapshot.as_mut();
                track.retain_epoch(epoch);
                track.mark.is_some_and(|mark| mark.lane.segment >= segment)
            }),
            _ => !active
                .track
                .has_pending_seek(sent.map(SeekBatch::seq), epoch),
        };
        if settled {
            self.held_position = None;
        }
    }

    /// The active track the view shows: the current one, else the incoming
    /// transition target.
    pub(super) fn shown_index(&self) -> Option<usize> {
        self.active_current_index().or_else(|| {
            self.target.and_then(|target| {
                self.active
                    .position(|active| active.item == target.to && active.role == Role::Incoming)
            })
        })
    }

    pub(super) fn track_ids(&self) -> Vec<TrackId> {
        self.tracks
            .records()
            .iter()
            .map(|record| record.id)
            .collect()
    }

    delegate::delegate! {
        to self.active {
            /// Every track the queue holds: on the deck, staged, and loaded in the background.
            #[call(tracks_mut)]
            pub fn tracks_mut(&mut self) -> impl Iterator<Item = &mut F::Track>;
            /// Every track the queue holds: on the deck, staged, and loaded in the background.
            #[call(tracks)]
            pub fn tracks_active(&self) -> impl Iterator<Item = &F::Track>;
        }
        to self.config {
            #[field(&mut factory)]
            pub fn factory_mut(&mut self) -> &mut F;
            #[must_use]
            #[field(&factory)]
            pub fn factory(&self) -> &F;
        }
    }
}

impl<S, F> Drop for Queue<S, F>
where
    S: HasPool<u8> + Send + Sync + 'static,
    F: TrackFactory,
{
    fn drop(&mut self) {
        self.shutdown.cancel();
        self.tracks.cancel_loads();
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::{
        sync::Arc,
        task::{Wake, Waker},
    };

    use kithara_assets::{AssetStore, StorageBackend};
    use kithara_command::{Seq, When};
    use kithara_config::Config;
    use kithara_events::{Envelope, EventReceiver, TrackId};
    use kithara_platform::{
        sync::mpsc,
        thread,
        time::{Duration, WallInstant, timeout},
        tokio::sync::mpsc::{UnboundedSender, unbounded_channel},
    };
    use kithara_play::{
        DeckMixerConfig, DeckPass, HostedDeck, Outbox, PlayError, PlayWorker, PlayWorkerConfig,
        Player, Position, ResourcePrep,
        mock::{self, DeckRig},
    };
    use kithara_signal::{FrameCount, SessionFrame};
    use kithara_test_utils::kithara;
    use kithara_worker::{Worker, WorkerConfig};

    use super::{
        CancelScope, PendingHandover, PlayerEvent, Queue, QueueConfig, Role, RuntimeHandle,
    };
    use crate::{
        CrossfadeLength::Seconds,
        QueueCommand, QueueError, QueueSettingsChange,
        event::{QueueEvent, QueueRepeatMode, TrackStatus},
        navigation::{ActionAtItemEnd, PlaybackOrder, RepeatMode},
        queue::types::Placement,
        test_pools::{TestPools, pools},
    };

    pub(crate) struct WorkerOwner(pub(crate) Worker);

    impl Drop for WorkerOwner {
        fn drop(&mut self) {
            self.0.shutdown();
        }
    }

    #[kithara::fixture]
    pub(crate) fn worker_owner() -> WorkerOwner {
        let mut config = WorkerConfig::new();
        if let Ok(runtime) = RuntimeHandle::try_current() {
            config = config.with_runtime(runtime);
        }
        WorkerOwner(Worker::new(config))
    }

    pub(in crate::queue) fn make_store() -> AssetStore<TestPools> {
        AssetStore::builder(pools())
            .backend(StorageBackend::Memory)
            .build()
    }

    pub(in crate::queue) const fn fixture_clock() -> (SessionFrame, FrameCount) {
        const DELIVERY: usize = 128;
        (SessionFrame::new(0), FrameCount::new(DELIVERY))
    }

    pub(in crate::queue) fn make_queue(worker: &Worker) -> (Queue<TestPools>, DeckRig<TestPools>) {
        let mut queue = Queue::new(queue_config(worker));
        queue.clock = Some(fixture_clock());
        queue.deck.mixer.sample_rate = mock::SAMPLE_RATE.get();
        let audio_thread = DeckRig::new(DeckMixerConfig::default()).expect("deck scope");
        (queue, audio_thread)
    }

    fn queue_config(worker: &Worker) -> QueueConfig<TestPools> {
        let worker = PlayWorker::new(
            PlayWorkerConfig::builder(pools())
                .worker(worker.clone())
                .build(),
        );
        QueueConfig::builder()
            .prep(ResourcePrep::builder().worker(worker).build())
            .store(make_store())
            .build()
    }

    #[kithara::test(native)]
    fn default_queue_stores_have_independent_disk_roots(#[by_ref] worker_owner: &WorkerOwner) {
        let worker = PlayWorker::new(
            PlayWorkerConfig::builder(pools())
                .worker(worker_owner.0.clone())
                .build(),
        );
        let queue = |store: Option<AssetStore<TestPools>>| {
            Queue::new(
                QueueConfig::builder()
                    .prep(ResourcePrep::builder().worker(worker.clone()).build())
                    .maybe_store(store)
                    .build(),
            )
        };
        let output = mock::output(None).get();
        let track_config = |queue: &Queue<TestPools>, id| {
            queue
                .loader
                .as_ref()
                .expect("prepared queue has a loader")
                .prepare_source(
                    TrackId(id),
                    crate::TrackSource::Uri("https://example.com/track.mp3".into()),
                    &output,
                    Box::new(kithara_audio::AudioObserverSlot::default().relay()),
                )
                .expect("build a bare URI track config")
        };
        let first = queue(None);
        let second = queue(None);
        let (first_track, _first_track_load) = track_config(&first, 1);
        let (next_track, _next_track_load) = track_config(&first, 2);
        let (second_track, _second_track_load) = track_config(&second, 3);
        assert!(first_track.store().is_same(next_track.store()));
        assert_ne!(
            first_track.store().root_dir(),
            second_track.store().root_dir(),
            "independent queues must not compete over persisted indices"
        );
        let shared = queue(Some(first_track.store().clone()));
        assert!(
            track_config(&shared, 4)
                .0
                .store()
                .is_same(first_track.store())
        );
    }

    pub(in crate::queue) fn with_outbox<Value>(
        queue: &mut Queue<TestPools>,
        rig: &mut DeckRig<TestPools>,
        run: impl FnOnce(&mut Queue<TestPools>, DeckPass<'_>, &mut Outbox<'_>) -> Value,
    ) -> Value {
        let output = mock::output(None).get();
        let mut deck = queue.deck.mixer.clone();
        deck.metrics = rig.mixer.metrics();
        let (now, delivery) = queue.clock.unwrap_or_else(fixture_clock);
        let pass = DeckPass {
            mix: queue.deck.mix,
            suspended: false,
            now,
            delivery,
            deck_delivery: delivery,
            output: &output,
            deck: &deck,
            planned_tempo: &mock::planned_tempo(),
            tempo_revision: None,
        };
        let mut scope = rig.ring.scope(rig.scope).expect("deck scope");
        let mut out = Outbox::new(&mut scope, &mut rig.dispatcher).in_pass(pass);
        run(queue, pass, &mut out)
    }

    pub(in crate::queue) fn apply(
        queue: &mut Queue<TestPools>,
        rig: &mut DeckRig<TestPools>,
        command: QueueCommand<TestPools>,
    ) -> Result<Option<Seq>, PlayError> {
        with_outbox(queue, rig, |queue, _, out| {
            Player::apply(queue, command, out)
        })
    }

    #[kithara::flash(io)]
    #[kithara::hang_watchdog(timeout = Duration::from_secs(1), ctx = String)]
    pub(in crate::queue) async fn wait_for_queue_event<F>(
        rx: &mut EventReceiver<QueueEvent>,
        mut matches: F,
        timeout_ms: u64,
    ) -> bool
    where
        F: FnMut(&QueueEvent) -> bool,
    {
        let deadline = WallInstant::now() + Duration::from_millis(timeout_ms);
        loop {
            hang_tick!("queue event predicate remains unsatisfied".to_owned());
            let remaining = deadline.saturating_duration_since(WallInstant::now());
            if remaining.is_zero() {
                return false;
            }
            match timeout(remaining.min(__hang_detector.remaining()), rx.recv()).await {
                Ok(Ok(Envelope { event: ev, .. })) if matches(&ev) => {
                    hang_reset!();
                    return true;
                }
                Ok(Ok(_)) => continue,
                Ok(Err(_)) | Err(_) => return false,
            }
        }
    }

    #[kithara::test]
    fn queue_new_constructs_without_panic(#[by_ref] worker_owner: &WorkerOwner) {
        let (_queue, _audio_thread) = make_queue(&worker_owner.0);
    }

    #[kithara::test]
    fn a_control_reads_closed_once_its_queue_is_dropped(#[by_ref] worker_owner: &WorkerOwner) {
        let (queue, _audio_thread) = make_queue(&worker_owner.0);
        let control = queue.control();
        assert!(!control.is_closed(), "the queue still owns its mailbox");

        drop(queue);

        assert!(control.is_closed());
    }

    #[kithara::test]
    fn queue_registers_its_resident_players_deck_with_the_session(
        #[by_ref] worker_owner: &WorkerOwner,
    ) {
        let mut host = kithara_host::Host::new(kithara_host::HostConfig::offline(pools()).build())
            .expect("offline host");
        let deck = host
            .insert(Queue::new(queue_config(&worker_owner.0)))
            .expect("host registers the queue");
        let deck_id = deck.id();
        assert!(!deck.is_closed());
        host.remove(&deck)
            .expect("the owning host releases the queue");
        assert!(deck.is_closed());
        assert!(matches!(host.remove(&deck),
            Err(PlayError::Session(kithara_play::SessionError::DeckNotFound(refused)))
                if refused == deck_id));
    }

    struct Wakes(mpsc::Sender<()>);

    impl Wake for Wakes {
        fn wake(self: Arc<Self>) {
            let _ = self.0.send(());
        }
    }

    #[kithara::test]
    #[kithara::hang_watchdog(timeout = Duration::from_secs(5), ctx = String)]
    fn a_control_command_runs_when_the_holder_drains_the_queue(
        #[by_ref] worker_owner: &WorkerOwner,
    ) {
        let (mut queue, mut rig) = make_queue(&worker_owner.0);
        let control = queue.control();
        let (woke_tx, woke_rx) = mpsc::channel();
        HostedDeck::hold(&mut queue, Waker::from(Arc::new(Wakes(woke_tx))));

        let (control, appended) = {
            let _real_io = kithara_platform::flash::real_io();
            let append = thread::spawn(move || {
                let appended = control.append("https://example.com/a.mp3");
                (control, appended)
            });
            woke_rx
                .recv_timeout(kithara_platform::time::Instant::now() + __hang_detector.remaining())
                .expect("a post wakes the holder");

            assert!(
                queue.control().is_empty(),
                "the command waits for the holder to drain"
            );

            with_outbox(&mut queue, &mut rig, |queue, pass, out| {
                HostedDeck::drain(queue, pass, out);
            });
            while !append.is_finished() {
                hang_tick!("append caller awaits its mailbox answer".to_owned());
                thread::yield_now();
            }
            let (control, appended) = append.join().expect("append thread must not panic");
            hang_reset!();
            (control, appended)
        };
        hang_reset!();
        let id = appended.expect("an open queue appends");
        assert_eq!(
            queue.control().tracks().first().map(|track| track.id),
            Some(id)
        );

        drop(queue);
        assert!(matches!(
            control.append("https://example.com/b.mp3"),
            Err(QueueError::Play(PlayError::Closed))
        ));
    }

    struct WakesTask(UnboundedSender<()>);

    impl Wake for WakesTask {
        fn wake(self: Arc<Self>) {
            let _ = self.0.send(());
        }
    }

    #[kithara::test(tokio)]
    #[kithara::hang_watchdog(timeout = Duration::from_secs(5), ctx = String)]
    async fn a_load_reaches_its_track_only_when_the_holder_drains_the_queue(
        #[by_ref] worker_owner: &WorkerOwner,
    ) {
        let (mut queue, mut rig) = make_queue(&worker_owner.0);
        let (woke_tx, mut woke_rx) = unbounded_channel();
        rig.dispatcher
            .hold(Waker::from(Arc::new(WakesTask(woke_tx))));
        let id = TrackId::allocate();
        apply(
            &mut queue,
            &mut rig,
            QueueCommand::Append {
                position: Position::ZERO,
                id,
                source: concat!(env!("CARGO_MANIFEST_DIR"), "/missing-track.wav").into(),
            },
        )
        .expect("an open queue appends");
        apply(
            &mut queue,
            &mut rig,
            QueueCommand::Select {
                id,
                transition: super::super::Transition::None,
            },
        )
        .expect("select queues the load");
        let status = |queue: &Queue<TestPools>| {
            queue
                .control()
                .track(id)
                .expect("the track stays queued")
                .status
        };

        loop {
            hang_tick!("dispatcher load awaits a queue owner wake".to_owned());
            let left = status(&queue);
            let receipt = rig
                .open(Err(kithara_play::LoadRefusal::Source(
                    kithara_audio::TrackFailureKind::Decode {
                        kind: kithara_audio::DecodeErrorKind::Io,
                    },
                )))
                .expect("the dispatcher answers the load");
            timeout(__hang_detector.remaining(), woke_rx.recv())
                .await
                .expect("the load reports to the holder");
            hang_reset!();
            assert_eq!(
                status(&queue),
                left,
                "a load's report waits for the holder to drain the queue"
            );
            with_outbox(&mut queue, &mut rig, |queue, pass, out| {
                HostedDeck::settle(
                    queue,
                    kithara_play::TrackReceipt::Loaded(receipt),
                    pass,
                    out,
                );
            });
            if matches!(status(&queue), TrackStatus::Failed(_)) {
                break;
            }
        }
    }

    #[kithara::test]
    fn a_closed_queue_rejects_mutation(#[by_ref] worker_owner: &WorkerOwner) {
        let (mut queue, mut rig) = make_queue(&worker_owner.0);

        with_outbox(&mut queue, &mut rig, |queue, _, out| {
            HostedDeck::close(queue, out)
        })
        .expect("unstarted fixture must close");

        assert!(queue.shutdown.is_cancelled());
        assert!(matches!(
            apply(
                &mut queue,
                &mut rig,
                QueueCommand::Append {
                    position: Position::ZERO,
                    id: TrackId::allocate(),
                    source: "https://example.com/a.mp3".into(),
                }
            ),
            Err(PlayError::Closed)
        ));
        assert!(queue.control().is_empty());
    }

    #[kithara::test]
    fn retained_config_follows_live_queue_controls(#[by_ref] worker_owner: &WorkerOwner) {
        let (mut queue, mut rig) = make_queue(&worker_owner.0);
        apply(
            &mut queue,
            &mut rig,
            QueueCommand::SetActionAtItemEnd(ActionAtItemEnd::Pause),
        )
        .expect("action");
        apply(
            &mut queue,
            &mut rig,
            QueueCommand::SetPlaybackOrder(PlaybackOrder::Shuffle),
        )
        .expect("order");
        let mut crossfade = queue.control().crossfade_settings();
        crossfade.duration = Seconds(2.0);
        apply(
            &mut queue,
            &mut rig,
            QueueCommand::ConfigureQueue(QueueSettingsChange::Crossfade(crossfade), When::Next),
        )
        .expect("valid crossfade settings");

        let values = queue.config.values();
        assert_eq!(values.action_at_item_end, ActionAtItemEnd::Pause);
        assert_eq!(values.playback_order, PlaybackOrder::Shuffle);
        assert_eq!(values.settings.crossfade(), crossfade);
        assert_eq!(
            queue.control().crossfade_settings().duration,
            crossfade.duration
        );
    }

    #[kithara::test(tokio)]
    async fn under_shuffle_next_enters_the_announced_upcoming_track(
        #[by_ref] worker_owner: &WorkerOwner,
    ) {
        for seed in 0..8 {
            let (mut queue, mut rig, dir) = crate::mock::empty_queue(&worker_owner.0);
            queue.navigation = crate::navigation::tests::seeded(seed);
            for _ in 0..3 {
                apply(
                    &mut queue,
                    &mut rig,
                    QueueCommand::Append {
                        position: Position::ZERO,
                        id: TrackId::allocate(),
                        source: crate::TrackSource::Uri(crate::mock::fixture_uri(
                            dir.path(),
                            "entry.wav",
                        )),
                    },
                )
                .expect("append");
            }
            apply(
                &mut queue,
                &mut rig,
                QueueCommand::SetPlaybackOrder(PlaybackOrder::Shuffle),
            )
            .expect("shuffle");
            apply(
                &mut queue,
                &mut rig,
                QueueCommand::SetRepeat(RepeatMode::All),
            )
            .expect("repeat");
            crate::mock::answer_load(&mut queue, &mut rig, crate::mock::FixtureSource::Synthetic)
                .await;
            crate::mock::finish(&mut queue, &mut rig);

            for press in 0..3 {
                let announced = queue.control().upcoming();
                assert!(announced.is_some(), "a repeating cycle goes on");

                apply(
                    &mut queue,
                    &mut rig,
                    QueueCommand::Next {
                        transition: super::super::Transition::None,
                        at: When::Next,
                    },
                )
                .expect("next");
                crate::mock::answer_load(
                    &mut queue,
                    &mut rig,
                    crate::mock::FixtureSource::Synthetic,
                )
                .await;
                crate::mock::finish(&mut queue, &mut rig);

                assert_eq!(
                    queue.current, announced,
                    "seed {seed}, press {press}: Next enters the announced track"
                );
            }
            drop((queue, rig));
            dir.finish().await;
        }
    }

    #[kithara::test(tokio)]
    async fn turning_repeat_on_announces_the_new_upcoming_track(
        #[by_ref] worker_owner: &WorkerOwner,
    ) {
        let (mut queue, first, second, mut rig, dir) =
            crate::mock::selected(&worker_owner.0, crate::mock::FixtureSource::Synthetic).await;
        let control = queue.control();
        apply(
            &mut queue,
            &mut rig,
            QueueCommand::Next {
                transition: super::super::Transition::None,
                at: When::Next,
            },
        )
        .expect("next");
        crate::mock::answer_load(&mut queue, &mut rig, crate::mock::FixtureSource::Synthetic).await;
        crate::mock::finish(&mut queue, &mut rig);
        assert_eq!(queue.current, Some(second));
        assert_eq!(control.upcoming(), None, "the last track ends the queue");
        let mut events = control.subscribe::<QueueEvent>();

        apply(
            &mut queue,
            &mut rig,
            QueueCommand::SetRepeat(RepeatMode::All),
        )
        .expect("repeat");

        assert_eq!(control.upcoming(), Some(first));
        let heard: Vec<_> = std::iter::from_fn(|| events.try_recv().ok())
            .map(|envelope| envelope.event)
            .collect();
        assert!(
            heard
                .iter()
                .any(|event| matches!(event, QueueEvent::UpcomingChanged)),
            "the new upcoming track is announced: {heard:?}"
        );
        drop((queue, rig));
        dir.finish().await;
    }

    #[kithara::test]
    fn a_current_item_event_is_published_with_its_committed_queue_view(
        #[by_ref] worker_owner: &WorkerOwner,
    ) {
        let (mut queue, _) = make_queue(&worker_owner.0);
        let control = queue.control();
        let id = TrackId::allocate();
        queue.insert_entry(
            id,
            "https://example.com/a.mp3".into(),
            Position::ZERO,
            Placement::Append,
        );
        let mut events = control.subscribe::<PlayerEvent>();
        queue.current = Some(id);
        queue.announce(QueueEvent::CurrentTrackChanged { id: Some(id) });
        assert!(events.try_recv().is_err());
        assert!(control.current().is_none());

        queue.publish();
        assert!(matches!(
            events.try_recv().expect("committed current item").event,
            PlayerEvent::CurrentItemChanged { item: Some(actual) } if actual == id
        ));
        assert_eq!(control.current().expect("published current").id, id);
        queue.publish();
        assert!(
            events.try_recv().is_err(),
            "unchanged current is not re-announced"
        );

        queue.current = None;
        queue.announce(QueueEvent::CurrentTrackChanged { id: None });
        queue.publish();
        assert!(matches!(
            events.try_recv().expect("committed inactive queue").event,
            PlayerEvent::CurrentItemChanged { item: None }
        ));
        assert!(control.current().is_none());
    }

    #[kithara::test]
    fn a_queue_event_is_heard_with_the_view_that_shows_it(#[by_ref] worker_owner: &WorkerOwner) {
        let (mut queue, mut rig) = make_queue(&worker_owner.0);
        let control = queue.control();
        let id = TrackId::allocate();
        apply(
            &mut queue,
            &mut rig,
            QueueCommand::Append {
                id,
                position: Position::ZERO,
                source: "https://example.com/a.mp3".into(),
            },
        )
        .expect("an open queue appends");
        let mut events = queue.bus.subscribe::<QueueEvent>();

        queue.tracks.set_status(id, TrackStatus::Consumed);
        assert!(
            events.try_recv().is_err(),
            "a change is not heard before the queue publishes it"
        );
        apply(
            &mut queue,
            &mut rig,
            QueueCommand::SetRepeat(RepeatMode::All),
        )
        .expect("repeat");

        let heard: Vec<_> = std::iter::from_fn(|| events.try_recv().ok())
            .map(|envelope| envelope.event)
            .collect();
        assert!(
            matches!(
                heard.as_slice(),
                [
                    QueueEvent::TrackStatusChanged {
                        id: changed,
                        status: TrackStatus::Consumed,
                    },
                    QueueEvent::RepeatModeChanged {
                        mode: QueueRepeatMode::All,
                    },
                    QueueEvent::UpcomingChanged,
                ] if *changed == id
            ),
            "the publish announces its changes in order: {heard:?}"
        );
        assert_eq!(
            control.track(id).map(|track| track.status),
            Some(TrackStatus::Consumed)
        );
        assert_eq!(control.repeat_mode(), RepeatMode::All);
    }

    #[kithara::test]
    fn cached_position_unknown_after_construction(#[by_ref] worker_owner: &WorkerOwner) {
        let (mut queue, _audio_thread) = make_queue(&worker_owner.0);
        assert_eq!(
            queue.queue_snapshot().track.map(|track| track.position),
            None
        );
        assert_eq!(queue.control().position_seconds(), None);
    }

    fn armed_queue(
        worker: &Worker,
        id: TrackId,
    ) -> (Queue<TestPools>, DeckRig<TestPools>, Seq, Seq) {
        let (mut queue, mut rig) = make_queue(worker);
        apply(
            &mut queue,
            &mut rig,
            QueueCommand::Append {
                position: Position::ZERO,
                id,
                source: concat!(env!("CARGO_MANIFEST_DIR"), "/missing-track.wav").into(),
            },
        )
        .expect("append transition fixture");
        let seq = apply(
            &mut queue,
            &mut rig,
            QueueCommand::Select {
                id,
                transition: super::super::Transition::None,
            },
        )
        .expect("select queues its load")
        .expect("load sequence");
        let index = queue.incoming_index(id).expect("incoming track");
        queue.active.get_mut(index).expect("active incoming").role = Role::Incoming;
        queue.pending_handover = Some(PendingHandover {
            seq,
            item: id,
            slot: queue.active.get(index).expect("incoming slot").slot,
            replacement: queue.active.is_replacement(index),
            reason: crate::AdvanceReason::UserSelect,
        });
        let other = TrackId(id.0 + 1);
        apply(
            &mut queue,
            &mut rig,
            QueueCommand::Append {
                position: Position::ZERO,
                id: other,
                source: concat!(env!("CARGO_MANIFEST_DIR"), "/other-missing-track.wav").into(),
            },
        )
        .expect("append unrelated track");
        let unrelated = with_outbox(&mut queue, &mut rig, |queue, pass, out| {
            queue.load_track(other, Role::Preloaded, Some(pass.output), out)
        })
        .expect("preload unrelated track")
        .expect("unrelated load sequence");
        assert_ne!(seq, unrelated);
        (queue, rig, seq, unrelated)
    }

    #[kithara::test]
    fn atomic_cached_position_unknown_loads_none(#[by_ref] worker_owner: &WorkerOwner) {
        let (queue, _rig) = make_queue(&worker_owner.0);
        assert_eq!(queue.control().position_seconds(), None);
    }

    #[kithara::test]
    fn atomic_cached_position_round_trip_zero(#[by_ref] worker_owner: &WorkerOwner) {
        let (mut queue, mut rig) = make_queue(&worker_owner.0);
        apply(
            &mut queue,
            &mut rig,
            QueueCommand::Seek { to: Position::ZERO },
        )
        .expect("seek to zero");
        queue.publish();
        assert_eq!(queue.control().position_seconds(), Some(0.0));
    }

    #[kithara::test(tokio)]
    async fn crossfade_arm_is_armed_for_matches_track(#[by_ref] worker_owner: &WorkerOwner) {
        let (queue, _rig, _, _) = armed_queue(&worker_owner.0, TrackId(2));
        assert!(queue.target.is_some_and(|target| target.to == TrackId(2)));
        assert!(!queue.target.is_some_and(|target| target.to == TrackId(3)));
    }

    #[kithara::test]
    fn cached_position_round_trips_through_queue(#[by_ref] worker_owner: &WorkerOwner) {
        const SECONDS: f64 = 12.5;
        let (mut queue, mut rig) = make_queue(&worker_owner.0);
        let empty = queue.control().snapshot();
        apply(&mut queue, &mut rig, empty.seek_command(SECONDS).unwrap()).unwrap();
        assert_eq!(queue.control().position_seconds(), Some(SECONDS));
        let id = TrackId::allocate();
        let source = "file:///track.wav".into();
        let stale = empty.seek_command(1.0).unwrap();
        queue.insert_entry(id, source, Position::ZERO, Placement::Append);
        queue.tracks.set_status(id, TrackStatus::Consumed);
        let reply = apply(&mut queue, &mut rig, stale);
        assert!(matches!(reply, Err(PlayError::NotReady)));
        assert_eq!(queue.control().position_seconds(), Some(SECONDS));
    }

    #[kithara::test]
    fn crossfade_arm_disarmed_after_construction(#[by_ref] worker_owner: &WorkerOwner) {
        let (queue, _rig) = make_queue(&worker_owner.0);
        assert_eq!(queue.target.map(|target| target.to), None);
    }

    #[kithara::test(tokio)]
    async fn crossfade_arm_take_only_disarms_matching_track(#[by_ref] worker_owner: &WorkerOwner) {
        let (mut queue, _rig, seq, unrelated) = armed_queue(&worker_owner.0, TrackId(9));
        assert_eq!(queue.target.map(|target| target.to), Some(TrackId(9)));
        queue
            .transition_applied(
                unrelated,
                queue.incoming_index(TrackId(9)).expect("incoming"),
                SessionFrame::new(128),
            )
            .expect("unrelated receipt");
        assert_eq!(queue.target.map(|target| target.to), Some(TrackId(9)));
        assert_eq!(queue.current, None);
        queue
            .transition_applied(
                seq,
                queue.incoming_index(TrackId(9)).expect("incoming"),
                SessionFrame::new(128),
            )
            .expect("matching receipt");
        assert_eq!(queue.current, Some(TrackId(9)));
        assert!(queue.target.is_none());
    }

    #[kithara::test]
    fn the_configured_prefetch_lead_reaches_the_player(#[by_ref] worker_owner: &WorkerOwner) {
        let mut config = queue_config(&worker_owner.0);
        config.preload_lead = Duration::from_secs(8);
        let queue = Queue::new(config);
        assert!((queue.config.preload_lead.as_secs_f32() - 8.0).abs() < f32::EPSILON);
    }

    #[kithara::test(native)]
    fn queue_hands_its_session_the_resident_players_sync_attachment(
        #[by_ref] worker_owner: &WorkerOwner,
    ) {
        use kithara_host::{DeckId, Host, HostConfig, HostOwner};

        let expected = DeckId::allocate().expect("fixture deck id");
        let queue = Queue::new(queue_config(&worker_owner.0));
        let control = queue.control();
        let append = control
            .postbox
            .post(QueueCommand::Append {
                position: Position::ZERO,
                id: TrackId(42),
                source: "https://example.com/attachment.mp3".into(),
            })
            .expect("post to the queue being registered");
        let _host = Host::layered(HostConfig::offline(pools()).build(), move |mut core| {
            core.register(expected, Box::new(queue))
                .expect("register the queue");
            answered(append).expect("registration drains the same queue's control");
            let mut attachments = Vec::new();
            core.each_deck(&mut |id, deck, _, _| {
                attachments.push(id);
                assert_eq!(deck.tracks.records().len(), 1);
                assert_eq!(deck.tracks.records()[0].id, TrackId(42));
            });
            assert_eq!(attachments, [expected]);
            core.with_deck(expected, &mut |deck, _, _| {
                assert_eq!(deck.tracks.records()[0].id, TrackId(42));
                assert_eq!(control.tracks().len(), 1);
            })
            .expect("the exact registration identity routes back to the same queue");
            core
        })
        .expect("offline session attachment");
    }

    #[kithara::hang_watchdog(timeout = Duration::from_secs(1), ctx = String)]
    fn answered(
        mut ticket: crate::QueueTicket,
    ) -> Result<Option<Seq>, kithara_command::Refused<QueueError>> {
        let _real_io = kithara_platform::flash::real_io();
        loop {
            let mut answer = None;
            hang_park!(
                |remaining: Duration| {
                    let now = kithara_platform::time::Instant::now();
                    answer = Some(ticket.wait_until(now + remaining));
                },
                "queue fixture owner has not answered its ticket".to_owned()
            );
            match answer {
                Some(Ok(answer)) => {
                    hang_reset!();
                    return answer;
                }
                Some(Err(pending)) => ticket = pending,
                None => unreachable!("the watchdog executes its wait closure"),
            }
        }
    }

    #[kithara::test(native)]
    fn route_observations_distinguish_absence_and_confirmed_zero(
        #[by_ref] worker_owner: &WorkerOwner,
    ) {
        use kithara_host::{
            DEFAULT_MAX_SAMPLE_RATE, Host, HostConfig, HostSettingsControl, production_fx_rack,
        };
        use kithara_output::{OfflineRenderRequest, OfflineRenderer, RenderSink, RenderSinkError};
        use kithara_play::{DeckFxChange, FxParamChange, ParameterSnapshot, RouteKnob};
        use kithara_render::bridge::FxSnapshot;
        use kithara_signal::AudioSpec;

        struct Discard;

        impl RenderSink for Discard {
            fn write(&mut self, _: &[f32]) -> Result<(), RenderSinkError> {
                Ok(())
            }
        }

        let mut queue = Queue::new(queue_config(&worker_owner.0));
        let control = queue.control();
        assert_eq!(control.fx_route(0), None);
        queue.deck.mixer.fx.push(FxSnapshot::default());
        queue.publish();
        assert_eq!(control.fx_route(0), Some(ParameterSnapshot::default()));
        assert_eq!(control.fx_route(0).and_then(|route| route.value()), None);

        let rack = production_fx_rack(mock::SAMPLE_RATE, DEFAULT_MAX_SAMPLE_RATE);
        let mut host =
            Host::new(HostConfig::offline(pools()).fx_rack(rack).build()).expect("offline rack");
        let deck = host.insert(queue).expect("one deck");
        let cancel = CancelScope::new(None);
        let mut render = |frames| {
            let request = OfflineRenderRequest::builder()
                .spec(AudioSpec::stereo(host.sample_rate()))
                .frames(frames)
                .build();
            host.render(&request, &cancel.token(), &mut Discard)
                .expect("offline block");
        };
        let observed = || deck.fx_route(0).and_then(|route| route.value());
        render(0..1024);
        assert_eq!(observed(), Some(0.0));
        let param = deck
            .fx(
                When::Next,
                vec![DeckFxChange::Param {
                    unit: 0,
                    change: FxParamChange {
                        index: 0,
                        value: 0.5,
                    },
                }],
            )
            .expect("admitted")
            .expect("parameter batch");
        assert!(!deck.edit_pending(param));
        let set = |amount: f32| {
            deck.fx(
                When::Next,
                vec![DeckFxChange::Route {
                    unit: 0,
                    value: RouteKnob::checked(amount).expect("route in range"),
                }],
            )
            .expect("admitted")
        };
        let first = set(-0.5).expect("rendered route");
        assert!(deck.edit_pending(first));
        assert_eq!(observed(), Some(0.0));
        render(1024..2048);
        assert_eq!(observed(), Some(-0.5));
        assert_eq!(
            deck.fx_route(0).and_then(|route| route.authority()),
            Some(first)
        );
        assert!(!deck.edit_pending(first));
        let reset = set(0.0).expect("rendered reset");
        let refused = deck
            .fx(
                When::Next,
                vec![DeckFxChange::Route {
                    unit: 99,
                    value: RouteKnob::default(),
                }],
            )
            .expect("the executor checks the unit")
            .expect("batch");
        assert!(deck.edit_pending(reset));
        assert!(deck.edit_pending(refused));
        assert_eq!(observed(), Some(-0.5));
        render(2048..3072);
        assert!(!deck.edit_pending(reset));
        assert!(!deck.edit_pending(refused));
        assert_eq!(observed(), Some(0.0));
    }

    #[kithara::test(native)]
    #[case::route(false)]
    #[case::filter(true)]
    fn deck_edit_answer_names_the_render_receipt(
        #[by_ref] worker_owner: &WorkerOwner,
        #[case] filter: bool,
    ) {
        use kithara_command::Live;
        use kithara_play::{DeckFxChange, DeckMixSettingsChange, DeckProtocol};
        let (mut queue, mut rig) = make_queue(&worker_owner.0);
        let control = queue.control();
        let _tick = control.post(QueueCommand::Tick).expect("open queue");
        let command = if filter {
            QueueCommand::Mix(
                DeckMixSettingsChange::Filter(
                    kithara_play::FilterKnob::checked(-0.45).expect("low pass"),
                ),
                When::Next,
            )
        } else {
            QueueCommand::Fx {
                at: When::Next,
                changes: vec![DeckFxChange::Route {
                    unit: 0,
                    value: kithara_play::RouteKnob::checked(-0.5).expect("send"),
                }],
            }
        };
        let ticket = control.post(command).expect("open queue");
        let post = ticket.seq();
        let mut mix = Live::<_, DeckProtocol>::new(queue.deck.mix).expect("initial mix");
        let output = mock::output(None).get();
        let deck = queue.deck.mixer.clone();
        let pass = DeckPass {
            mix: queue.deck.mix,
            suspended: false,
            now: SessionFrame::new(0),
            delivery: FrameCount::new(128),
            deck_delivery: FrameCount::new(128),
            output: &output,
            deck: &deck,
            planned_tempo: &mock::planned_tempo(),
            tempo_revision: None,
        };
        {
            let mut scope = rig.ring.scope(rig.scope).expect("deck scope");
            let mut out = Outbox::new(&mut scope, &mut rig.dispatcher)
                .in_pass(pass)
                .lend_mix(&mut mix);
            HostedDeck::drain(&mut queue, pass, &mut out);
        }
        let answer = answered(ticket).expect("admitted");
        let receipts = rig.block(SessionFrame::new(0), 0.0).expect("one block");
        assert_eq!(receipts.len(), 1);
        let seq = receipts[0].seq();
        assert_ne!(post, seq);
        assert_eq!(answer, Some(seq));
        assert!(control.edit_pending(seq));
    }

    #[kithara::test]
    fn queue_control_post_preserves_order_and_reports_the_owner_outcome(
        #[by_ref] worker_owner: &WorkerOwner,
    ) {
        let (mut queue, mut rig) = make_queue(&worker_owner.0);
        let control = queue.control();
        let first = TrackId(41);
        let second = TrackId(42);
        let append = control
            .post(QueueCommand::Append {
                position: Position::ZERO,
                id: first,
                source: "https://example.com/first.mp3".into(),
            })
            .expect("post before the owner runs");
        let insert = control
            .post(QueueCommand::Insert {
                id: second,
                source: "https://example.com/second.mp3".into(),
                after: Some(first),
            })
            .expect("the second post shares the first mailbox");
        let unknown = TrackId(99);
        let refused = control
            .post(QueueCommand::Remove(unknown))
            .expect("a post does not claim owner acceptance");
        assert!(
            control.is_empty(),
            "posting must not mutate the published view"
        );
        let Err(append) = append.wait_until(kithara_platform::time::Instant::now()) else {
            panic!("the owner has not run yet");
        };
        with_outbox(&mut queue, &mut rig, |queue, pass, out| {
            HostedDeck::drain(queue, pass, out);
        });
        answered(append).expect("first command applied");
        answered(insert).expect("insertion observes the earlier append");
        assert!(matches!(
            answered(refused),
            Err(kithara_command::Refused::Owner(QueueError::UnknownTrackId(id))) if id == unknown
        ));
        assert_eq!(
            control
                .tracks()
                .iter()
                .map(|track| track.id)
                .collect::<Vec<_>>(),
            [first, second]
        );
        let unanswered = control.post(QueueCommand::Tick).expect("live mailbox");
        drop(queue);
        assert!(matches!(
            answered(unanswered),
            Err(kithara_command::Refused::Unanswered)
        ));
        assert!(matches!(
            control.post(QueueCommand::Tick),
            Err(QueueError::Play(PlayError::Closed))
        ));
    }

    #[kithara::test]
    fn queue_control_rejects_mutation_after_close(#[by_ref] worker_owner: &WorkerOwner) {
        let (mut queue, mut rig) = make_queue(&worker_owner.0);
        let control = queue.control();
        let close = control
            .postbox
            .post(QueueCommand::Close)
            .expect("post close");
        with_outbox(&mut queue, &mut rig, |queue, pass, out| {
            HostedDeck::drain(queue, pass, out);
        });
        answered(close).expect("unstarted fixture must close");
        assert!(queue.shutdown.is_cancelled());
        let append = control
            .postbox
            .post(QueueCommand::Append {
                position: Position::ZERO,
                id: TrackId(1),
                source: "https://example.com/a.mp3".into(),
            })
            .expect("owner still holds the closed queue's mailbox");
        with_outbox(&mut queue, &mut rig, |queue, pass, out| {
            HostedDeck::drain(queue, pass, out);
        });
        assert!(matches!(
            answered(append),
            Err(kithara_command::Refused::Owner(QueueError::Play(
                PlayError::Closed
            )))
        ));
        assert!(control.is_empty());
        assert!(queue.tracks.records().is_empty());
    }

    #[kithara::test]
    fn close_waits_for_an_admitted_queue_mutation(#[by_ref] worker_owner: &WorkerOwner) {
        let (mut queue, mut rig) = make_queue(&worker_owner.0);
        let control = queue.control();
        let mutation = control
            .postbox
            .post(QueueCommand::Append {
                position: Position::ZERO,
                id: TrackId(1),
                source: "https://example.com/a.mp3".into(),
            })
            .expect("admit mutation");
        let mut admitted = queue.mailbox.drain();
        let post = admitted.next().expect("one admitted mutation");
        assert!(admitted.next().is_none());
        let close = control
            .postbox
            .post(QueueCommand::Close)
            .expect("post close after admission");
        assert!(mutation.seq() < close.seq());
        assert!(
            !queue.shutdown.is_cancelled(),
            "close cannot overtake the admitted mutation"
        );
        assert!(queue.tracks.records().is_empty());

        let result = with_outbox(&mut queue, &mut rig, |queue, pass, out| {
            queue.apply_command(post.command, Some(pass.output), out)
        });
        assert!(result.is_ok());
        post.answer.answer(result);
        answered(mutation).expect("admitted mutation remains open");
        assert_eq!(queue.tracks.records().len(), 1);
        assert_eq!(queue.tracks.records()[0].id, TrackId(1));
        assert!(
            !queue.shutdown.is_cancelled(),
            "mutation completes before close"
        );

        with_outbox(&mut queue, &mut rig, |queue, pass, out| {
            HostedDeck::drain(queue, pass, out);
        });
        answered(close).expect("unstarted fixture must close");
        assert!(queue.shutdown.is_cancelled());
        assert!(matches!(queue.ensure_open(), Err(PlayError::Closed)));
    }

    #[kithara::test]
    fn closed_non_empty_queue_does_not_demand_output(#[by_ref] worker_owner: &WorkerOwner) {
        let (mut queue, mut rig) = make_queue(&worker_owner.0);
        let control = queue.control();
        let append = control
            .postbox
            .post(QueueCommand::Append {
                position: Position::ZERO,
                id: TrackId(1),
                source: "https://example.com/a.mp3".into(),
            })
            .expect("admit append");
        let post = queue.mailbox.drain().next().expect("queued append");
        let result = with_outbox(&mut queue, &mut rig, |queue, _, out| {
            queue.apply_command(post.command, None, out)
        });
        assert!(result.is_ok());
        post.answer.answer(result);
        answered(append).expect("append settles");
        assert!(!queue.tracks.records().is_empty());
        assert!(queue.current.is_none());
        assert!(queue.initial_load_pending());
        assert!(HostedDeck::wants_output(&queue));

        let close = control
            .postbox
            .post(QueueCommand::Close)
            .expect("post close");
        with_outbox(&mut queue, &mut rig, |queue, pass, out| {
            HostedDeck::drain(queue, pass, out);
        });
        answered(close).expect("close settles");
        assert!(queue.shutdown.is_cancelled());
        assert!(!queue.tracks.records().is_empty());
        assert!(queue.current.is_none());
        assert!(!queue.initial_load_pending());
        assert!(!HostedDeck::wants_output(&queue));
    }
}
