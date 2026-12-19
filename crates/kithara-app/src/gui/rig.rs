use std::num::NonZeroU32;

use arc_swap::ArcSwap;
use iced::window::Id;
#[cfg(feature = "broadcast")]
use kithara::worker::{Worker, WorkerConfig};
use kithara::{
    host::{DeckId, HostConfig, HostOwned},
    platform::{
        CancelToken,
        sync::{Arc, Mutex},
        thread,
        time::{Duration, Instant, WallInstant},
        tokio::{
            runtime::Runtime,
            sync::{
                mpsc::{self, UnboundedReceiver},
                watch,
            },
        },
    },
    queue::QueueConfigPatch,
    signal::AudioSpec,
    ui::render::{ControlAction, Published, ReadValue, Reads, Walk},
};
use kithara_app_library::Registration;
use kithara_test_utils::{clock::real_clock_verdict, kithara as test_attrs};

use super::{app::Kithara, message::Message, reads::ReadRoot, test_fixture, update::update};
use crate::{
    analysis::AnalysisHandle,
    broadcast::Broadcaster,
    config::{AppBroadcastConfig, AppConfig},
    deck::{DeckSet, EqMode, mock},
    engine::{Engine, EngineSnapshot, Envelope},
    pools::{AppHost, AppQueue, AppQueueControl},
    state::{GridPost, StateController},
};

/// The clock a device plays the rig's output on.
///
/// A block is due once the audio before it has played, counted from the
/// first block the device renders, and a late block renders at once: the
/// schedule of `OffThread::spawn_paced`, keyed by frames.
#[derive(Default)]
pub(crate) struct Device {
    origin: Option<(Instant, u64)>,
}

impl Device {
    /// Waits until the block starting at `frame` is due.
    pub(crate) fn wait(&mut self, spec: AudioSpec, frame: u64) {
        let (started, first) = *self.origin.get_or_insert_with(|| (Instant::now(), frame));
        let played = spec
            .duration_for(frame - first)
            .expect("the rig's output fits a duration");
        kithara_test_utils::pace((started + played).saturating_duration_since(Instant::now()));
    }
}

pub(crate) struct Rig {
    pub(crate) snapshots: Arc<ArcSwap<EngineSnapshot>>,
    pub(crate) engine: Engine,
    pub(crate) ui: Kithara,
    pub(crate) commands: UnboundedReceiver<Envelope>,
    pub(crate) queues: Vec<AppQueueControl>,
    pub(crate) deck_tokens: Vec<CancelToken>,
    pub(crate) shutdown: CancelToken,
    pub(crate) rendered_frames: u64,
    /// The device the output plays on; without one the rig renders as fast
    /// as it is asked to.
    pub(crate) device: Option<Device>,
    states: Vec<(DeckId, Arc<Mutex<crate::state::UiState>>)>,
    _runtime: Runtime,
}

impl Rig {
    /// Budget for a wait the engine answers on its own: a command lands, a
    /// snapshot publishes, a deck reports what it opened.
    pub(crate) const DEADLINE: Duration = Duration::from_secs(2);

    /// Frames one callback of the rig's device renders. The offline host
    /// takes each callback as a single quantum, so a callback costs one turn
    /// of the session task rather than one per default host block.
    pub(crate) const DEVICE_BLOCK_FRAMES: NonZeroU32 =
        NonZeroU32::new(1_024).expect("nonzero block");

    pub(crate) fn applied_seq(&self) -> u64 {
        self.snapshots.load().applied_seq
    }

    /// Applies the commands the UI sent and returns their sequence numbers.
    #[test_attrs::hang_watchdog(timeout = Duration::from_secs(2))]
    pub(crate) fn apply(&mut self) -> Vec<u64> {
        let mut applied = Vec::new();
        let _ = __hang_detector.remaining();
        hang_tick!();
        while let Ok(envelope) = self.commands.try_recv() {
            applied.push(envelope.seq);
            self.engine.apply(envelope);
            let remaining = __hang_detector.remaining();
            hang_tick!();
            assert!(
                !remaining.is_zero(),
                "app fixture command application exceeded its idle budget"
            );
            hang_reset!();
            let _ = __hang_detector.remaining();
        }
        applied
    }

    #[test_attrs::hang_watchdog(timeout = Duration::from_secs(2))]
    fn build(
        runtime: Runtime,
        config: &AppConfig,
        host: AppHost,
        broadcast: Broadcaster,
        analysis: AnalysisHandle,
        plugins: Vec<Registration>,
        mut model: impl FnMut(&HostOwned<AppQueue>, &CancelToken, GridPost) -> StateController,
    ) -> Self {
        let mut deck_tokens = Vec::new();
        let mut session = DeckSet::new(config, host, |queue, cancel, grids| {
            deck_tokens.push(cancel.child());
            model(queue, cancel, grids)
        })
        .expect("host accepts the test decks");

        if config.eq_bands > 3 {
            hang_park!(|_| {
                assert!(
                    session.set_eq_mode(EqMode::FourBand, EqMode::ThreeBand),
                    "the fixture starts in three-band mode"
                );
            });
            hang_reset!();
            crate::mock::render_host(mock::host(&mut session), 0..128, &config.shutdown)
                .expect("the initial EQ layout renders");
            hang_reset!();
        }

        let queues = session
            .records()
            .iter()
            .map(|record| record.queue().clone())
            .collect();
        let (sender, commands) = mpsc::unbounded_channel();
        let snapshots = Arc::new(ArcSwap::from_pointee(EngineSnapshot::unpublished()));
        let boot = test_fixture::boot(
            runtime.handle(),
            config,
            Arc::clone(&snapshots),
            sender,
            plugins,
            test_fixture::bare_settings(),
        );

        let mut engine_config = config.clone();
        engine_config.eq_bands = EqMode::ThreeBand.bands().len();
        let engine = Engine::new(
            session,
            engine_config,
            broadcast,
            Arc::clone(&snapshots),
            analysis,
            Vec::new,
        );
        let ui = Kithara::mounted(boot, Id::unique());

        Self {
            _runtime: runtime,
            snapshots,
            engine,
            ui,
            commands,
            queues,
            deck_tokens,
            states: Vec::new(),
            shutdown: config.shutdown.clone(),
            rendered_frames: if config.eq_bands > 3 { 128 } else { 0 },
            device: None,
        }
    }

    pub(crate) fn close_window(&mut self) {
        assert_eq!(
            update(&mut self.ui, Message::WindowCloseRequested).units(),
            1
        );
    }

    #[cfg(all(feature = "zvuk", not(target_arch = "wasm32")))]
    pub(crate) fn configured(
        runtime: Runtime,
        config: &AppConfig,
        plugins: Vec<Registration>,
        host: AppHost,
    ) -> Self {
        let analysis = AnalysisHandle::channel(watch::channel(Arc::default()).1).0;
        Self::with_host(
            runtime,
            config,
            host,
            Broadcaster::new(idle_broadcast(config)),
            analysis,
            plugins,
        )
    }

    /// The host id of the deck the engine published under `letter`.
    pub(crate) fn deck(&self, letter: &str) -> DeckId {
        self.snapshots
            .load()
            .lettered(letter)
            .map(|deck| deck.id)
            .expect("the engine publishes the deck")
    }

    /// Drops a library row playing `source` on deck `deck` and applies the load.
    pub(crate) fn drop_on(&mut self, deck: &str, source: &str) {
        self.send(
            &format!("deck-{deck}/drop"),
            ControlAction::Record(test_fixture::dragged(source)),
        );
        self.pump();
    }

    pub(crate) fn flag(&self, key: &str) -> bool {
        let root = ReadRoot::new(&self.ui);
        match Walk::new(&root).get(key) {
            Some(ReadValue::Bool(value)) => value,
            other => panic!("{key} draws {other:?}, not a flag"),
        }
    }

    pub(crate) fn frame(&mut self) {
        self.message(Message::Tick);
    }

    pub(crate) fn message(&mut self, message: Message) {
        assert_eq!(update(&mut self.ui, message).units(), 0);
    }

    pub(crate) fn offline() -> Self {
        Self::offline_with(|_| {})
    }

    pub(crate) fn offline_with(configure: impl FnOnce(&mut AppConfig)) -> Self {
        let (runtime, mut config) = test_fixture::runtime_and_config();
        configure(&mut config);
        let host = crate::pools::host(
            HostConfig::offline(config.worker.pools().clone())
                .max_block_frames(Self::DEVICE_BLOCK_FRAMES)
                .build(),
        )
        .expect("test host");

        let mut states = Vec::new();
        let mut rig = Self::build(
            runtime,
            &config,
            host,
            Broadcaster::new(idle_broadcast(&config)),
            AnalysisHandle::channel(watch::channel(Arc::default()).1).0,
            Vec::new(),
            |queue, cancel, _grids| {
                let state = Arc::new(Mutex::new(crate::state::UiState::new(queue.control())));
                states.push((queue.id(), Arc::clone(&state)));
                crate::state::test_fixture::controller_on(
                    queue.control().clone(),
                    cancel.child(),
                    state,
                )
            },
        );

        rig.states = states;
        rig
    }

    /// The rig with its output played on a device at 1x.
    pub(crate) fn on_device(mut self) -> Self {
        self.device = Some(Device::default());
        self
    }

    pub(crate) fn playback() -> Self {
        Self::playback_on(QueueConfigPatch::default())
    }

    /// A playback rig whose decks apply `queue` over the default queue config.
    pub(crate) fn playback_on(queue: QueueConfigPatch) -> Self {
        Self::playback_rig(
            AnalysisHandle::channel(watch::channel(Arc::default()).1).0,
            queue,
        )
    }

    pub(super) fn playback_rig(analysis: AnalysisHandle, queue: QueueConfigPatch) -> Self {
        let (runtime, mut config) = test_fixture::runtime_and_config();
        config.queue = queue;
        let host = crate::pools::host(
            HostConfig::offline(config.worker.pools().clone())
                .max_block_frames(Self::DEVICE_BLOCK_FRAMES)
                .build(),
        )
        .expect("test host");
        Self::with_host(
            runtime,
            &config,
            host,
            Broadcaster::new(idle_broadcast(&config)),
            analysis,
            Vec::new(),
        )
    }

    /// A playback rig whose decks ask `analysis` for their tracks.
    pub(crate) fn playback_with(analysis: AnalysisHandle) -> Self {
        Self::playback_rig(analysis, QueueConfigPatch::default())
    }

    /// Budget for a wait that only ends once `audio` has played: a track
    /// reaching its own end, an entry quantized to the host's bar, a
    /// crossfade running out.
    ///
    /// Playing that audio IS the wait, so it is not slack inside
    /// [`DEADLINE`](Self::DEADLINE) — a span as long as that constant leaves
    /// the engine no time at all to answer, and the assert fires on a
    /// deadline no run could have met. The audio carries the budget and
    /// `DEADLINE` is what remains for the answer.
    pub(crate) const fn playout(audio: Duration) -> Duration {
        audio.saturating_add(Self::DEADLINE)
    }

    #[test_attrs::hang_watchdog(timeout = Duration::from_secs(2))]
    pub(crate) fn pump(&mut self) -> Vec<u64> {
        let applied = self.apply();
        let _ = __hang_detector.remaining();
        crate::engine::render_fixture(self, 128);
        self.engine.tick();
        self.engine.publish();
        let remaining = __hang_detector.remaining();
        hang_tick!();
        assert!(
            !remaining.is_zero(),
            "app fixture render and publication exceeded its idle budget"
        );
        applied
    }

    pub(crate) fn scalar(&self, key: &str) -> f64 {
        let root = ReadRoot::new(&self.ui);
        match Walk::new(&root).get(key) {
            Some(ReadValue::Scalar(value)) => value,
            other => panic!("{key} draws {other:?}, not a scalar"),
        }
    }

    pub(crate) fn send(&mut self, path: &str, action: ControlAction) {
        self.message(Message::Ui(Published::Gesture {
            action,
            path: path.to_owned(),
        }));
    }

    pub(crate) fn shows(&mut self, letter: &str, change: impl FnOnce(&mut crate::state::UiState)) {
        let id = self.deck(letter);
        let (_, state) = self
            .states
            .iter()
            .find(|(deck, _)| *deck == id)
            .expect("the rig models the deck");

        change(&mut state.lock());
        self.engine.publish();
        self.ui.refresh();
    }

    pub(crate) fn text(&self, key: &str) -> Option<String> {
        let root = ReadRoot::new(&self.ui);
        match Walk::new(&root).get(key) {
            Some(ReadValue::Text(value)) => Some(value.to_owned()),
            _ => None,
        }
    }

    /// Drive `step` until `done`, giving up after `within`.
    ///
    /// The wall-clock budget bounds fixture I/O as well as engine work. A
    /// playing deck's position or an applied command resets its idle budget.
    #[test_attrs::hang_watchdog(timeout = Duration::from_secs(2))]
    pub(crate) fn until(
        &mut self,
        what: &str,
        within: Duration,
        mut step: impl FnMut(&mut Self),
        mut done: impl FnMut(&mut Self) -> bool,
    ) {
        let deadline = WallInstant::now() + within;
        let started_real = WallInstant::now();
        let progress = |rig: &Self| {
            (
                rig.applied_seq(),
                rig.queues
                    .iter()
                    .map(|queue| {
                        (
                            queue.current_index(),
                            queue.position_seconds(),
                            queue.duration_seconds(),
                        )
                    })
                    .collect::<Vec<_>>(),
            )
        };
        loop {
            let _ = __hang_detector.remaining();
            let before = progress(self);
            crate::engine::render_fixture(self, Self::DEVICE_BLOCK_FRAMES.get().into());
            self.engine.tick();
            self.engine.publish();
            step(self);
            let reached = done(self);
            let after = progress(self);
            let remaining = __hang_detector.remaining();
            hang_tick!();
            assert!(
                !remaining.is_zero(),
                "{what}: app fixture step exceeded its idle budget"
            );
            assert!(
                WallInstant::now() < deadline,
                "{what}: not within {within:?} | {}",
                real_clock_verdict(started_real, within)
            );
            if reached {
                return;
            }
            if before != after {
                tracing::debug!(what, ?after, "the app fixture advanced");
                hang_reset!();
            }
            thread::paced_backoff(__hang_detector.remaining().min(Duration::from_millis(5)));
        }
    }

    fn with_host(
        runtime: Runtime,
        config: &AppConfig,
        host: AppHost,
        broadcast: Broadcaster,
        analysis: AnalysisHandle,
        plugins: Vec<Registration>,
    ) -> Self {
        let decks = analysis.clone();
        Self::build(
            runtime,
            config,
            host,
            broadcast,
            analysis,
            plugins,
            move |queue, cancel, grids| {
                StateController::new(
                    queue.control().clone(),
                    cancel.child(),
                    decks.clone(),
                    grids,
                )
            },
        )
    }
}

#[cfg(feature = "broadcast")]
fn idle_broadcast(config: &AppConfig) -> AppBroadcastConfig {
    AppBroadcastConfig::builder(
        Worker::new(WorkerConfig::new()),
        config.worker.pools().clone(),
    )
    .cancel(config.shutdown.child())
    .build()
}

#[cfg(not(feature = "broadcast"))]
fn idle_broadcast(_config: &AppConfig) -> AppBroadcastConfig {
    AppBroadcastConfig::default()
}
