use std::num::{NonZeroU32, NonZeroUsize};

use kithara::{
    audio::AudioReader,
    decode::GaplessMode,
    download::Downloader,
    effects::eq::EqBandConfig,
    events::{EventReceiver, TrackId},
    host::{DeckControl, HostConfig, HostOwned, HostSettings},
    platform::{
        maybe_send::MaybeSend,
        sync::{Arc, Mutex},
        time::{Duration, Instant, WallInstant},
        tokio::sync::broadcast::{self, error::TryRecvError},
    },
    play::{
        CrossfadeSettings, DeckMixSettings, DeckMixSettingsChange, DeckMixerConfig, HostedDeck,
        PlayWorker, PlayWorkerConfig, PlayerEvent, PlayerFactory, Resource, ResourcePrep,
        TrackFactory, TrackSettings,
    },
    queue::{Queue, QueueConfig, QueueControl, QueueError, QueueSettings, TrackSource, Transition},
    warp::WarpConfig,
};
use kithara_command::When;
use kithara_render::bridge::{DeckEvent, DeckSnapshot, RtMetricsSnapshot};

use super::super::{
    LOCAL_LOAD_DEADLINE, OfflineHostHarness, append_source_loaded,
    host::{ObservedDeck, offline_pools},
};
#[cfg(not(target_arch = "wasm32"))]
use super::render::OfflinePlayerRender;
use crate::{
    assets_ext::memory_asset_store,
    bufpool_ext::{TestPools, pools},
    event::TestEvent,
};

/// Product queue on an offline Host, rendered deterministically by the test.
#[derive(fieldwork::Fieldwork)]
#[fieldwork(opt_in, get)]
pub struct OfflinePlayer<F: TrackFactory = PlayerFactory> {
    events: Arc<Mutex<EventReceiver<TestEvent>>>,
    underruns: broadcast::Sender<DeckEvent>,
    host: OfflineHostHarness<TestPools>,
    queue: HostOwned<ObservedDeck<Queue<TestPools, F>>>,
    snapshot: Arc<Mutex<DeckSnapshot>>,
    worker: PlayWorker<TestPools>,
    #[field(get = resource_prep)]
    prep: ResourcePrep<TestPools>,
    #[cfg(not(target_arch = "wasm32"))]
    pcm_decks: Mutex<Vec<crate::mock::PcmDeck>>,
}

/// Product player settings a test varies.
#[derive(Clone, bon::Builder)]
pub struct OfflinePlayerOptions {
    #[builder(default = CrossfadeSettings::default().duration)]
    crossfade_duration: f32,
    downloader: Option<Downloader>,
    #[builder(default)]
    gapless: bool,
    eq_layout: Option<Vec<EqBandConfig>>,
    #[builder(default)]
    gapless_mode: GaplessMode,
    #[builder(default)]
    mix: DeckMixSettings,
    /// FX units the deck is built with; the mixer default when unset.
    fx_units: Option<usize>,
    /// Effect parameters each FX unit has program room for; the mixer default when unset.
    fx_parameters: Option<usize>,
    /// Await producer PCM during offline preparation, before graph processing.
    /// PCM suites opt in so decoder underruns cannot appear as rendered silence.
    /// Decoder stalls still fail the existing no-progress watchdog.
    #[builder(default)]
    block_on_underrun: bool,
    warp: Option<WarpConfig>,
    output_block_frames: Option<NonZeroU32>,
    response_budget_frames: Option<NonZeroUsize>,
}

/// Build a paused queue with crossfade disabled for deterministic offline tests.
pub async fn offline_queue_fixture(sample_rate: u32) -> (OfflinePlayer, QueueControl<TestPools>) {
    offline_queue_fixture_with_options(
        OfflinePlayerOptions::builder()
            .crossfade_duration(0.0)
            .build(),
        sample_rate,
    )
    .await
}

/// Build a paused queue from explicit product player options.
pub async fn offline_queue_fixture_with_options(
    options: OfflinePlayerOptions,
    sample_rate: u32,
) -> (OfflinePlayer, QueueControl<TestPools>) {
    let harness = OfflinePlayer::with_sample_rate(options, sample_rate).await;
    let queue = harness.queue.control().clone();
    (harness, queue)
}

impl OfflinePlayer {
    /// Product defaults on the Host `session` describes.
    pub async fn new(session: HostConfig<TestPools>) -> Self {
        Self::with_options(OfflinePlayerOptions::builder().build(), session).await
    }

    /// `options` on a default offline Host at `sample_rate`.
    pub async fn with_sample_rate(options: OfflinePlayerOptions, sample_rate: u32) -> Self {
        let sample_rate =
            NonZeroU32::new(sample_rate).expect("offline player sample rate must be non-zero");
        let session = HostConfig::offline(pools())
            .settings(HostSettings::builder().sample_rate(sample_rate).build())
            .maybe_max_block_frames(options.output_block_frames)
            .build();
        Self::with_options(options, session).await
    }

    /// `options` on the Host `session` describes.
    ///
    /// # Panics
    ///
    /// Panics if the product offline Host cannot be created.
    pub async fn with_options(
        options: OfflinePlayerOptions,
        session: HostConfig<TestPools>,
    ) -> Self {
        Self::with_factory(options, session, PlayerFactory).await
    }
}

impl<F> OfflinePlayer<F>
where
    F: TrackFactory + Send + 'static,
    F::Track: Send,
{
    pub async fn with_factory(
        options: OfflinePlayerOptions,
        session: HostConfig<TestPools>,
        factory: F,
    ) -> Self {
        let pools = offline_pools(&session).clone();
        let worker = PlayWorker::new(PlayWorkerConfig::builder(pools).build());
        let track = options
            .warp
            .as_ref()
            .map_or_else(TrackSettings::default, |warp| {
                TrackSettings::builder()
                    .speed(warp.speed())
                    .controls(warp.available_controls(warp.controls()).unwrap_or_default())
                    .build()
            });
        let prep = ResourcePrep::builder()
            .worker(worker.clone())
            .gapless_mode(options.gapless_mode)
            .block_on_underrun(options.block_on_underrun)
            .maybe_warp(options.warp)
            .maybe_response_budget_frames(options.response_budget_frames)
            .build();
        let settings = QueueSettings::builder()
            .gapless(options.gapless)
            .crossfade(CrossfadeSettings {
                duration: options.crossfade_duration,
                ..CrossfadeSettings::default()
            })
            .build();
        let queue = Queue::new(
            QueueConfig::with_factory(factory)
                .prep(prep.clone())
                .track(track)
                .mixer(
                    DeckMixerConfig::builder()
                        .mix(options.mix)
                        .fx_units(
                            options
                                .fx_units
                                .unwrap_or_else(|| DeckMixerConfig::default().fx_units()),
                        )
                        .fx_parameters(
                            options
                                .fx_parameters
                                .unwrap_or_else(|| DeckMixerConfig::default().fx_parameters()),
                        )
                        .build(),
                )
                .settings(settings)
                .store(memory_asset_store())
                .maybe_downloader(options.downloader)
                .build(),
        );
        let events = queue.control().subscribe();
        let host = OfflineHostHarness::new(session)
            .await
            .unwrap_or_else(|error| panic!("create product offline Host: {error}"));

        let (underruns, _) = broadcast::channel(kithara::events::DEFAULT_EVENT_BUS_CAPACITY);
        let snapshot = Arc::new(Mutex::new(DeckSnapshot::default()));
        let queue = host
            .insert(ObservedDeck {
                inner: queue,
                snapshot: snapshot.clone(),
                underruns: Some(underruns.clone()),
            })
            .await
            .unwrap_or_else(|error| panic!("insert product offline queue: {error}"));
        if let Some(layout) = options.eq_layout {
            let control = queue.control().clone();
            host.run(move || control.set_eq_layout(layout))
                .await
                .unwrap_or_else(|error| panic!("configure product offline queue EQ: {error}"));
        }
        Self {
            snapshot,
            events: Arc::new(Mutex::new(events)),
            underruns,
            host,
            queue,
            worker,
            prep,
            #[cfg(not(target_arch = "wasm32"))]
            pcm_decks: Mutex::new(Vec::new()),
        }
    }

    /// The resident queue's published control and observations.
    #[must_use]
    pub fn player(&self) -> &QueueControl<TestPools> {
        self.queue.control()
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub fn pcm_deck(&self, reader: Box<dyn AudioReader>) -> TrackSource<TestPools> {
        let deck = crate::mock::PcmDeck::new(reader);
        let source = deck.source();
        self.pcm_decks.lock().push(deck);
        source
    }

    delegate::delegate! {
        to self {
            /// Decode worker this player pulls from, for opening resources
            /// beside it.
            #[field(&worker)]
            pub const fn worker(&self) -> &PlayWorker<TestPools>;
            /// Offline Host owning this player, for probes the Host installs.
            #[field(&host)]
            pub const fn host(&self) -> &OfflineHostHarness<TestPools>;
        }
    }

    /// Set the transition duration used by the next load.
    pub async fn set_fade_duration(&self, seconds: f32) {
        self.with_queue(move |control| {
            control.set_crossfade_settings(CrossfadeSettings {
                duration: seconds,
                ..control.crossfade_settings()
            })
        })
        .await
        .unwrap_or_else(|error| panic!("configure offline crossfade: {error}"));
    }

    /// Set the player volume used by subsequent offline renders.
    ///
    /// # Errors
    /// Returns the player's refusal of the change.
    pub async fn set_volume(&self, volume: f32) -> Result<(), QueueError> {
        self.with_queue(move |control| {
            control.mix(When::Next, DeckMixSettingsChange::Volume(volume.into()))
        })
        .await
    }

    /// Current playback position in seconds.
    #[must_use]
    pub fn position(&self) -> f64 {
        self.queue.position_seconds().unwrap_or_default()
    }

    /// Observe raw mixer underrun edges before facade event translation.
    pub fn subscribe_underruns(&self) -> broadcast::Receiver<DeckEvent> {
        self.underruns.subscribe()
    }

    pub fn metrics(&self) -> RtMetricsSnapshot {
        self.snapshot.lock().metrics
    }

    pub fn deck_snapshot(&self) -> DeckSnapshot {
        self.snapshot.lock().clone()
    }

    /// Awaits queue control calls outside their session executor.
    pub async fn with_queue<R>(
        &self,
        use_queue: impl FnOnce(&QueueControl<TestPools>) -> R + Send + 'static,
    ) -> R
    where
        R: Send + 'static,
    {
        assert!(
            !self.queue.is_closed(),
            "the offline harness queue is closed; command a resident queue"
        );
        self.run(self.queue.control(), use_queue).await
    }

    /// Awaits a blocking control call outside the session executor.
    pub async fn run<C, R>(&self, control: &C, f: impl FnOnce(&C) -> R + Send + 'static) -> R
    where
        C: Clone + Send + 'static,
        R: Send + 'static,
    {
        let control = control.clone();
        self.host.run(move || f(&control)).await
    }

    /// # Panics
    ///
    /// Panics if the Host rejects the facade.
    pub async fn insert<P>(&self, player: P) -> HostOwned<P>
    where
        P: DeckControl + HostedDeck<TestPools> + MaybeSend + 'static,
        P::Control: MaybeSend,
    {
        self.host
            .insert(player)
            .await
            .unwrap_or_else(|error| panic!("insert player facade into offline Host: {error}"))
    }

    pub async fn insert_control<P>(&self, player: P) -> P::Control
    where
        P: DeckControl + HostedDeck<TestPools> + MaybeSend + 'static,
        P::Control: Clone + MaybeSend,
    {
        self.insert(player).await.control().clone()
    }

    /// Load one resource and start playback.
    ///
    /// # Panics
    ///
    /// Panics if the product player rejects the resource.
    pub async fn load_and_fadein(&self, source: impl Into<TrackSource<TestPools>>) {
        let id = append_source_loaded(self, self.player(), source).await;
        self.with_queue(move |control| {
            control
                .select(id, Transition::Crossfade)
                .unwrap_or_else(|error| panic!("select offline queue item: {error}"));
            control.play();
        })
        .await;
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub async fn load_config(&self, config: kithara::play::ResourceConfig<TestPools>) -> TrackId {
        let mut events = self.player().subscribe();
        let id = self
            .with_queue(move |control| {
                let id = control
                    .append(TrackSource::Config(Box::new(config)))
                    .expect("append configured fixture source");
                control
                    .select(id, Transition::Crossfade)
                    .expect("select configured fixture source");
                control.play();
                id
            })
            .await;
        crate::waits::wait_for_loader_done_event(
            &mut events,
            self.player(),
            id,
            LOCAL_LOAD_DEADLINE,
        )
        .await
        .expect("configured fixture source is ready");
        id
    }

    /// Render until selection is committed by the queue, not merely prepared by its loader.
    #[kithara_test_utils::kithara::flash(io)]
    #[kithara_test_utils::kithara::hang_watchdog(timeout = Duration::from_secs(1), ctx = String)]
    pub async fn render_until_current(
        &self,
        id: TrackId,
        block_frames: usize,
        deadline: WallInstant,
    ) {
        let mut observed = self.player().playback_view();
        while self.player().current().map(|entry| entry.id) != Some(id) {
            hang_tick!(format!(
                "render_until_current awaits {id:?}; playback={observed:?}"
            ));
            assert!(
                WallInstant::now() < deadline,
                "queue did not commit current track {id:?} before the render deadline"
            );
            self.render(block_frames).await;
            let _ = self.tick_and_drain().await;
            let progress = self.player().playback_view();
            if progress != observed {
                observed = progress;
                hang_reset!();
            }
        }
        hang_reset!();
    }

    /// Seek through the product player. The product runtime owns segments.
    ///
    /// # Panics
    ///
    /// Panics if the product player rejects the seek.
    pub async fn seek(&self, seconds: f64) {
        self.with_queue(move |control| control.seek(seconds))
            .await
            .unwrap_or_else(|error| panic!("seek offline player: {error}"));
    }

    /// Render `frames` of interleaved stereo audio through the product Host.
    /// A resident player then publishes what the block produced, as the app
    /// update loop would.
    pub async fn render(&self, frames: usize) -> Vec<f32> {
        #[cfg(target_arch = "wasm32")]
        {
            let output = self.host.render(frames).await;
            self.tick_player().await;
            output
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            let control = self.queue.control().clone();
            let (output, published) = self
                .host
                .render_then(frames, move || {
                    assert!(
                        !control.is_closed(),
                        "the offline harness queue is closed; command a resident queue"
                    );
                    control.tick()
                })
                .await;
            published.unwrap_or_else(|error| panic!("tick offline queue: {error}"));
            output
        }
    }

    /// Run a render sequence on the Host owner, preserving every callback boundary.
    /// The caller maintains per-block liveness and the enclosing test deadline.
    #[cfg(not(target_arch = "wasm32"))]
    pub async fn on_owner<R>(
        &self,
        render: impl FnOnce(OfflinePlayerRender<'_>) -> R + Send + 'static,
    ) -> R
    where
        R: Send + 'static,
    {
        let control = self.queue.control().clone();
        let snapshot = Arc::clone(&self.snapshot);
        let events = Arc::clone(&self.events);
        self.host
            .sequence(move |host| render(OfflinePlayerRender::new(host, control, snapshot, events)))
            .await
    }

    /// Render and publish a block, retaining its actual owner-thread start time.
    pub async fn render_timed(&self, frames: usize) -> (Instant, Vec<f32>) {
        let (started, output, ()) = self.host.render_timed(frames, |_| ()).await;
        self.tick_player().await;
        (started, output)
    }

    /// Pump the player's notification ringbuf and drain `PlayerEvent`s
    /// from the bus subscriber.
    pub async fn tick_and_drain(&self) -> Vec<PlayerEvent> {
        self.tick_player().await;
        self.drain_events()
            .into_iter()
            .filter_map(|event| match event {
                TestEvent::Player(event) => Some(event),
                _ => None,
            })
            .collect()
    }

    /// Drain the product event stream into the scenario observation tags.
    pub async fn take_notification_kinds(&self) -> Vec<NotificationKind> {
        self.tick_player().await;
        self.drain_events()
            .into_iter()
            .filter_map(|event| match event {
                TestEvent::Player(PlayerEvent::PlaybackStarted { .. }) => {
                    Some(NotificationKind::PlaybackStarted)
                }
                TestEvent::Player(
                    PlayerEvent::ItemDidPlayToEnd { .. } | PlayerEvent::ItemDidFail { .. },
                ) => Some(NotificationKind::PlaybackStopped),
                _ => None,
            })
            .collect()
    }

    pub async fn close(self) {
        let Self {
            events,
            underruns,
            host,
            queue,
            worker,
            prep,
            #[cfg(not(target_arch = "wasm32"))]
            pcm_decks,
            snapshot,
        } = self;
        drop(events);
        drop(underruns);
        drop(snapshot);
        drop(queue);
        drop(worker);
        host.close().await;
        drop(prep);
        #[cfg(not(target_arch = "wasm32"))]
        drop(pcm_decks);
    }

    /// Drain already-published events without another queue-owner turn.
    #[kithara_test_utils::kithara::hang_watchdog(timeout = Duration::from_secs(5), ctx = String)]
    pub fn drain_events(&self) -> Vec<TestEvent> {
        drain_events(&self.events)
    }

    /// Settles receipts and publishes observations through the queue owner.
    async fn tick_player(&self) {
        self.with_queue(QueueControl::tick)
            .await
            .unwrap_or_else(|error| panic!("tick offline queue: {error}"));
    }
}

#[kithara_test_utils::kithara::hang_watchdog(timeout = Duration::from_secs(5), ctx = String)]
pub(super) fn drain_events(receiver: &Mutex<EventReceiver<TestEvent>>) -> Vec<TestEvent> {
    let mut events = Vec::new();
    let mut rx = receiver.lock();
    loop {
        hang_tick!(format!(
            "offline player: draining {} observed events",
            events.len()
        ));
        match rx.try_recv() {
            Ok(envelope) => {
                events.push(envelope.event);
                hang_reset!();
            }
            Err(TryRecvError::Lagged(_)) => {
                hang_reset!();
            }
            Err(TryRecvError::Empty | TryRecvError::Closed) => break,
        }
    }
    events
}

/// Test observation tags retained for scenario assertions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotificationKind {
    PlaybackStarted,
    PlaybackStopped,
}

/// Thin wrapper around [`Resource::from_reader`] for tests.
pub fn resource_from_reader<R>(reader: R) -> Resource
where
    R: AudioReader + 'static,
{
    Resource::from_reader(reader, None)
}

/// Thin wrapper around [`Resource::from_reader`] with an explicit source tag.
pub fn resource_from_reader_with_src<R, S>(reader: R, src: S) -> Resource
where
    R: AudioReader + 'static,
    S: Into<Arc<str>>,
{
    Resource::from_reader(reader, Some(src.into()))
}
