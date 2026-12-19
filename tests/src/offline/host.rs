use std::{num::NonZeroU32, ops::Deref};

use kithara::{
    bufpool::{HasPool, PoolRegion},
    command::{Refused, When},
    effects::graphic_eq::BANDS,
    host::{
        DeckControl, Host, HostConfig, HostCore, HostOwned, HostOwner as Owner,
        HostSettingsControl, Tap,
    },
    output::{OfflineRenderRequest, OfflineRenderer, OutputGroup, RenderSink, RenderSinkError},
    platform::{
        CancelScope,
        maybe_send::MaybeSend,
        sync::{
            Arc, Mutex,
            atomic::{AtomicU64, Ordering},
        },
        time::{Duration, Instant},
        tokio::sync::{broadcast, watch},
    },
    play::{
        DeckPass, FxRackSnapshot, FxSlotChange, HostedDeck, MixTapWriter, Outbox, PlayError,
        PlayWorker, TrackReceipt,
    },
    queue::Queue,
    render::{
        bridge::{DeckEvent, DeckSnapshot, RtMetricsSnapshot},
        rt::DeckMixerConfig,
    },
    signal::{AudioSpec, SessionFrame},
    warp::{BeatGrid, BeatGridSnapshot},
};
use ringbuf::{
    HeapCons, HeapRb,
    traits::{Consumer, Observer, Split},
};

pub use super::render_clock::RenderClock;
use super::{owner::HostOwner, render_clock::RenderStamp};

pub struct ObservedDeck<P: DeckControl> {
    pub(super) inner: P,
    pub(super) snapshot: Arc<Mutex<DeckSnapshot>>,
    pub(super) underruns: Option<broadcast::Sender<DeckEvent>>,
}

impl<P: DeckControl> DeckControl for ObservedDeck<P> {
    type Control = P::Control;

    fn control(&self) -> Self::Control {
        self.inner.control()
    }
}

impl<P, S> HostedDeck<S> for ObservedDeck<P>
where
    P: DeckControl + HostedDeck<S>,
    S: HasPool<u8> + HasPool<f32> + Send + Sync + 'static,
{
    fn drain(&mut self, pass: DeckPass<'_>, out: &mut Outbox<'_>) {
        self.snapshot.lock().clone_from(pass.deck);
        self.inner.drain(pass, out);
    }

    fn settle(&mut self, receipt: TrackReceipt<'_>, pass: DeckPass<'_>, out: &mut Outbox<'_>) {
        self.snapshot.lock().clone_from(pass.deck);
        if let Some(underruns) = &self.underruns
            && let TrackReceipt::Event(event) = &receipt
            && matches!(
                event,
                DeckEvent::UnderrunStarted { .. } | DeckEvent::UnderrunEnded { .. }
            )
        {
            // No subscriber means no observation was requested; lag is checked by receivers.
            let _ = underruns.send(*event);
        }
        self.inner.settle(receipt, pass, out);
    }

    fn tick(&mut self, pass: DeckPass<'_>, out: &mut Outbox<'_>) {
        self.snapshot.lock().clone_from(pass.deck);
        self.inner.tick(pass, out);
    }

    delegate::delegate! {
        to self.inner {
            fn accept_tempo(&mut self, trajectory: &kithara::play::TempoTrajectory);
            fn tempo_bounds(&self, pass: DeckPass<'_>) -> kithara::play::TempoBounds;
            fn prepare_tempo(&mut self, proposal: &mut kithara::play::TempoProposal<'_>, out: &mut Outbox<'_>) -> Result<(), PlayError>;
            fn wants_output(&self) -> bool;
            fn worker(&self) -> Option<&PlayWorker<S>>;
            fn mixer_config(&self) -> DeckMixerConfig;
            fn close(&mut self, out: &mut Outbox<'_>) -> Result<(), PlayError>;
            fn hold(&mut self, waker: std::task::Waker);
            fn release(&mut self);
        }
    }
}

/// Render cadence when the test does not pull the playhead. Acts as the
/// audio-device tick missing from an offline session.
pub const RENDER_PACE: Duration = Duration::from_millis(10);

/// Audio-device cadence for the block geometry carried by `config`.
#[must_use]
pub fn audio_clock_pace<S>(config: &HostConfig<S>) -> Duration {
    let frames = config
        .max_block_frames()
        .expect("offline Host config must have a render block size");
    Duration::from_secs_f64(
        f64::from(frames.get()) / f64::from(config.settings().sample_rate().get()),
    )
}

/// Progress publication quantum. Sampling the latest committed event between
/// render blocks bounds each endpoint's reporting lag by this quantum.
const PROGRESS_QUANTUM_SECS: f64 = 0.1;

pub(super) const fn offline_pools<S>(config: &HostConfig<S>) -> &PoolRegion<S> {
    match config {
        HostConfig::Offline { pools, .. } => pools,
        _ => panic!("BUG: offline harness requires offline Host config"),
    }
}

#[derive(Clone, Copy, Debug)]
struct RenderProgress {
    frames: u64,
    at: Option<Instant>,
}

impl RenderProgress {
    const INITIAL: Self = Self {
        frames: 0,
        at: None,
    };
}

fn record_render_progress(progress: &watch::Sender<RenderProgress>, frames: u64) {
    if frames == 0 {
        return;
    }
    let current = progress.borrow().frames;
    progress.send_replace(RenderProgress {
        frames: current.saturating_add(frames),
        at: Some(Instant::now()),
    });
}

pub(super) struct HostState<S, O: Owner<S>>
where
    S: HasPool<u8> + HasPool<f32> + Send + Sync + 'static,
{
    host: Host<S, RenderClock<O>>,
    position: Arc<AtomicU64>,
    progress: watch::Sender<RenderProgress>,
    render_started: watch::Sender<Option<RenderStamp>>,
}

#[cfg(not(target_arch = "wasm32"))]
impl<S, O: Owner<S>> HostState<S, O>
where
    S: HasPool<u8> + HasPool<f32> + Send + Sync + 'static,
{
    pub(super) fn position(&self) -> u64 {
        self.position.load(Ordering::Relaxed)
    }

    pub(super) fn render(&mut self, frames: usize) -> Vec<f32> {
        render_on(self, frames)
    }
}

/// Test owner for the product offline Host and its monotonic render cursor.
pub struct OfflineHostHarness<S, O: Owner<S> = HostCore<S>>
where
    S: HasPool<u8> + HasPool<f32> + Send + Sync + 'static,
{
    off: HostOwner<HostState<S, O>>,
    position: Arc<AtomicU64>,
    progress: watch::Receiver<RenderProgress>,
    max_block_frames: NonZeroU32,
}

/// Owner-thread render handle for batched multi-block offline sequences.
#[cfg(not(target_arch = "wasm32"))]
#[non_exhaustive]
pub struct OfflineHostRender<'a, S, O: Owner<S>>
where
    S: HasPool<u8> + HasPool<f32> + Send + Sync + 'static,
{
    state: &'a mut HostState<S, O>,
    max_block_frames: NonZeroU32,
}

#[cfg(not(target_arch = "wasm32"))]
impl<S, O: Owner<S>> OfflineHostRender<'_, S, O>
where
    S: HasPool<u8> + HasPool<f32> + Send + Sync + 'static,
{
    /// Render one callback directly into `out`, returning the engine start timestamp.
    pub fn render_into(&mut self, frames: usize, out: &mut Vec<f32>) -> Instant {
        assert!(frames > 0 && frames <= self.max_block_frames.get() as usize);
        let render_started = self.state.render_started.subscribe();
        let start = self.state.position.load(Ordering::Relaxed);
        render_into_on(self.state, frames, out);
        let stamp = (*render_started.borrow()).expect("the engine observed the rendered callback");
        assert_eq!(
            stamp.position, start,
            "timestamp belongs to the requested callback"
        );
        stamp.started
    }

    delegate::delegate! {
        to self.state {
            #[field(&mut host)]
            pub fn host(&mut self) -> &mut Host<S, RenderClock<O>>;
            #[must_use]
            pub fn position(&self) -> u64;
        }
    }
}

/// Product Host plus the typed control for one resident test facade.
pub struct OfflineResident<P, S>
where
    P: DeckControl,
    S: HasPool<u8> + HasPool<f32> + Send + Sync + 'static,
{
    host: OfflineHostHarness<S>,
    member: HostOwned<ObservedDeck<P>>,
    snapshot: Arc<Mutex<DeckSnapshot>>,
    underruns: broadcast::Sender<DeckEvent>,
}

impl<P, S> OfflineResident<P, S>
where
    P: DeckControl + HostedDeck<S> + MaybeSend + 'static,
    P::Control: MaybeSend,
    S: HasPool<u8> + HasPool<f32> + Send + Sync + 'static,
{
    pub async fn new(config: HostConfig<S>, player: P) -> Result<Self, PlayError> {
        Self::open(OfflineHostHarness::new(config).await?, player).await
    }

    /// Drops the resident before waiting for Host session teardown.
    #[kithara_test_utils::kithara::hang_watchdog(timeout = Duration::from_secs(5), ctx = String)]
    pub async fn close(self) {
        hang_tick!("resident close: dropping member before Host teardown".to_owned());
        let Self {
            host,
            member,
            snapshot,
            underruns,
        } = self;
        drop(underruns);
        drop(snapshot);
        drop(member);
        let _real_io = kithara::platform::flash::real_io();
        kithara::platform::time::timeout(__hang_detector.remaining(), host.close())
            .await
            .expect("offline resident teardown completes within its liveness budget");
        hang_tick!("resident close: Host teardown completed".to_owned());
        hang_reset!();
    }

    pub fn control(&self) -> P::Control
    where
        P::Control: Clone,
    {
        self.member.control().clone()
    }

    pub fn deck_snapshot(&self) -> DeckSnapshot {
        self.snapshot.lock().clone()
    }

    pub fn metrics(&self) -> RtMetricsSnapshot {
        self.snapshot.lock().metrics
    }

    async fn open(host: OfflineHostHarness<S>, player: P) -> Result<Self, PlayError> {
        let (underruns, _) = broadcast::channel(kithara::events::DEFAULT_EVENT_BUS_CAPACITY);
        let (member, snapshot) = host
            .insert_observed_with_underruns(player, Some(underruns.clone()))
            .await?;
        Ok(Self {
            host,
            member,
            snapshot,
            underruns,
        })
    }

    /// Like [`Self::new`], with the Host rendering itself at `interval` so the
    /// playhead advances while the test waits on state rather than on renders.
    #[cfg(not(target_arch = "wasm32"))]
    pub async fn paced(
        config: HostConfig<S>,
        player: P,
        interval: Duration,
    ) -> Result<Self, PlayError> {
        Self::open(OfflineHostHarness::paced(config, interval).await?, player).await
    }

    pub async fn render(&self, frames: usize) -> Vec<f32> {
        self.host.render(frames).await
    }

    /// Awaits a blocking control call outside the session executor.
    pub async fn run<R>(&self, f: impl FnOnce(&P::Control) -> R + Send + 'static) -> R
    where
        P::Control: Clone + Send + 'static,
        R: Send + 'static,
    {
        let control = self.control();
        self.host.run(move || f(&control)).await
    }

    /// Observes complete mixer underrun edges before facade event translation.
    pub fn subscribe_underruns(&self) -> broadcast::Receiver<DeckEvent> {
        self.underruns.subscribe()
    }

    delegate::delegate! {
        to self {
            #[field(&host)]
            pub const fn host(&self) -> &OfflineHostHarness<S>;
        }
    }
}

/// Reads the control in place. A command goes through [`OfflineResident::run`]:
/// it waits for the control's owner, which an async test body must not.
impl<P, S> Deref for OfflineResident<P, S>
where
    P: DeckControl,
    S: HasPool<u8> + HasPool<f32> + Send + Sync + 'static,
{
    type Target = P::Control;

    fn deref(&self) -> &Self::Target {
        self.member.control()
    }
}

pub type OfflineQueue<S> = OfflineResident<Queue<S>, S>;

impl<S> OfflineHostHarness<S>
where
    S: HasPool<u8> + HasPool<f32> + Send + Sync + 'static,
{
    /// Build the same offline Host used by product rendering. The playhead
    /// then moves only where the test renders.
    pub async fn new(config: HostConfig<S>) -> Result<Self, PlayError> {
        #[cfg(target_arch = "wasm32")]
        return Self::open(config).await;
        #[cfg(not(target_arch = "wasm32"))]
        Self::open(config, None).await
    }

    async fn open(
        config: HostConfig<S>,
        #[cfg(not(target_arch = "wasm32"))] pacing: Option<Duration>,
    ) -> Result<Self, PlayError> {
        Self::layered(
            config,
            #[cfg(not(target_arch = "wasm32"))]
            pacing,
            |core| core,
        )
        .await
    }

    /// Like [`Self::new`], plus one render block per `interval` of the clock,
    /// but long a render or a call takes. Supplies the missing device tick so
    /// tests can wait on playback state like an app.
    #[cfg(not(target_arch = "wasm32"))]
    pub async fn paced(config: HostConfig<S>, interval: Duration) -> Result<Self, PlayError> {
        Self::open(config, Some(interval)).await
    }
}

impl<S, O> OfflineHostHarness<S, O>
where
    S: HasPool<u8> + HasPool<f32> + Send + Sync + 'static,
    O: Owner<S> + 'static,
{
    pub async fn attach_outputs(&self, tap: Tap, outputs: OutputGroup) -> Result<(), PlayError> {
        self.call(move |state| state.host.attach_outputs(tap, outputs))
            .await
    }

    pub async fn attach_tap(&self, tap: Tap, capacity: usize) -> Result<TapProbe, PlayError> {
        let (writer, probe) = TapProbe::channel(capacity);
        let mut outputs = OutputGroup::new();
        outputs.push(writer);
        self.attach_outputs(tap, outputs).await?;
        Ok(probe)
    }

    #[kithara_test_utils::kithara::hang_watchdog(timeout = Duration::from_secs(5), ctx = String)]
    pub(super) async fn call<R>(
        &self,
        job: impl FnOnce(&mut HostState<S, O>) -> R + MaybeSend + 'static,
    ) -> R
    where
        R: MaybeSend + 'static,
    {
        hang_tick!("Host call: awaiting owner-thread operation answer".to_owned());
        let answer =
            kithara::platform::time::timeout(__hang_detector.remaining(), self.off.call(job)).await;
        hang_tick!("Host call: checking owner-thread operation answer".to_owned());
        let answer = answer.expect("offline Host operation completes within its liveness budget");
        hang_reset!();
        answer
    }

    #[kithara_test_utils::kithara::hang_watchdog(timeout = Duration::from_secs(5), ctx = String)]
    async fn call_progress<R>(
        &self,
        job: impl FnOnce(&mut HostState<S, O>) -> R + MaybeSend + 'static,
    ) -> R
    where
        R: MaybeSend + 'static,
    {
        /// Per-block zero-progress timeout enforced by [`OfflineHostHarness`].
        const RENDER_LIVENESS_BUDGET: Duration = Duration::from_secs(5);

        let mut seen = self.progress.borrow().frames;
        let mut deadline = Instant::now() + RENDER_LIVENESS_BUDGET;
        let mut call = std::pin::pin!(self.off.call(job));
        loop {
            let remaining = deadline
                .saturating_duration_since(Instant::now())
                .min(__hang_detector.remaining());
            hang_tick!(format!(
                "Host render: awaiting owner-thread progress (rendered_frames={seen}, remaining={remaining:?})"
            ));
            if let Ok(answer) = kithara::platform::time::timeout(remaining, call.as_mut()).await {
                hang_reset!();
                return answer;
            }
            let current = *self.progress.borrow();
            let now = Instant::now();
            if current.frames > seen
                && let Some(last_progress) = current.at
            {
                let next_deadline = last_progress.min(now) + RENDER_LIVENESS_BUDGET;
                if next_deadline > now {
                    seen = current.frames;
                    deadline = next_deadline;
                    hang_reset!();
                    continue;
                }
            }
            hang_tick!(format!(
                "Host render: no rendered-frame progress within liveness budget (rendered_frames={}, seen={seen})",
                current.frames
            ));
            panic!("offline Host render made no progress within its liveness budget");
        }
    }

    /// Waits until the owner drops Host and session teardown completes.
    #[kithara_test_utils::kithara::hang_watchdog(timeout = Duration::from_secs(5), ctx = String)]
    pub async fn close(self) {
        hang_tick!("Host close: awaiting owner and session teardown".to_owned());
        let _real_io = kithara::platform::flash::real_io();
        let completed =
            kithara::platform::time::timeout(__hang_detector.remaining(), self.off.close()).await;
        hang_tick!("Host close: checking owner teardown answer".to_owned());
        completed.expect("offline Host teardown completes within its liveness budget");
        hang_reset!();
    }

    pub async fn detach_tap(&self, tap: Tap) -> Result<(), PlayError> {
        self.call(move |state| state.host.detach_outputs(tap)).await
    }

    pub async fn fx(&self, at: When<SessionFrame>, c: Vec<FxSlotChange>) -> Result<(), PlayError> {
        self.call(move |state| state.host.fx(at, c)).await
    }

    pub async fn fx_snapshot(&self) -> FxRackSnapshot {
        self.call(|state| state.host.fx_snapshot()).await
    }

    pub async fn take_master_band_levels(&self) -> Option<[f32; BANDS]> {
        self.call(|state| state.host.take_master_band_levels())
            .await
    }

    pub async fn invalidate_audio_route(&self, reason: impl Into<String>) -> Result<(), PlayError> {
        let reason = reason.into();
        self.call(move |state| state.host.invalidate_audio_route(reason))
            .await
    }

    #[kithara_test_utils::kithara::hang_watchdog(timeout = Duration::from_secs(5), ctx = String)]
    pub async fn layered<L>(
        config: HostConfig<S>,
        #[cfg(not(target_arch = "wasm32"))] pacing: Option<Duration>,
        layer: L,
    ) -> Result<Self, PlayError>
    where
        L: FnOnce(HostCore<S, O::Deck>) -> O + MaybeSend + 'static,
    {
        let max_block_frames = config
            .max_block_frames()
            .expect("offline Host config must have a render block size");
        #[cfg(not(target_arch = "wasm32"))]
        let block = u64::from(max_block_frames.get());
        let position = Arc::new(AtomicU64::new(0));
        let owned = Arc::clone(&position);
        let (progress_tx, progress_rx) = watch::channel(RenderProgress::INITIAL);
        let (render_started, _) = watch::channel(None);
        let started = render_started.clone();
        let start = move || {
            Host::layered(config, move |core| RenderClock::new(layer(core), started)).map(|host| {
                HostState {
                    host,
                    position: owned,
                    progress: progress_tx,
                    render_started,
                }
            })
        };
        hang_tick!("layered: awaiting Host owner initialization".to_owned());
        let _real_io = kithara::platform::flash::real_io();
        let off = kithara::platform::time::timeout(__hang_detector.remaining(), async {
            #[cfg(target_arch = "wasm32")]
            let off = HostOwner::spawn("offline-host", start).await?;
            #[cfg(not(target_arch = "wasm32"))]
            let off = match pacing {
                None => HostOwner::spawn("offline-host", start).await?,
                Some(interval) => {
                    HostOwner::spawn_paced("offline-host", start, interval, move |state| {
                        render_forward_on(state, block, block);
                    })
                    .await?
                }
            };
            Ok::<_, PlayError>(off)
        })
        .await;
        hang_tick!("layered: awaiting Host owner initialization".to_owned());
        let off = off.expect("offline Host initializes within its liveness budget")?;
        hang_reset!();
        Ok(Self {
            off,
            position,
            progress: progress_rx,
            max_block_frames,
        })
    }

    /// Configured product render quantum.
    #[must_use]
    pub const fn max_block_frames(&self) -> NonZeroU32 {
        self.max_block_frames
    }

    /// Samples an observation and the render cursor between completed blocks.
    /// The renderer cannot advance while `sample` reads its committed events.
    pub async fn observe<R>(&self, sample: impl FnOnce() -> R + MaybeSend + 'static) -> (R, u64)
    where
        R: MaybeSend + 'static,
    {
        self.call(move |state| (sample(), state.position.load(Ordering::Relaxed)))
            .await
    }

    /// Current finite-render cursor maintained by this harness.
    #[must_use]
    pub fn position(&self) -> u64 {
        self.position.load(Ordering::Relaxed)
    }

    /// Render the next finite block through the product offline protocol.
    pub async fn render(&self, frames: usize) -> Vec<f32> {
        self.call_progress(move |state| render_on(state, frames))
            .await
    }

    /// Render `frames` forward from the renderer's own cursor through the
    /// product offline protocol, at the speed the decoder sustains. Returns
    /// the frames the timeline advanced.
    pub async fn render_forward(&self, frames: u64) -> u64 {
        self.render_forward_with_block(frames, self.max_block_frames)
            .await
    }

    /// Render forward using finite requests of at most `block` frames, in one
    /// owner turn. Attached taps retain every rendered sample.
    pub async fn render_forward_with_block(&self, frames: u64, block: NonZeroU32) -> u64 {
        assert!(
            block <= self.max_block_frames,
            "request fits the output quantum"
        );
        let block = u64::from(block.get());
        self.call_progress(move |state| render_forward_on(state, block, frames))
            .await
    }

    /// Render the next finite block with `observe` run on the owner thread
    /// directly before and after it, all in one owner turn.
    pub async fn render_observed<R>(
        &self,
        frames: usize,
        mut observe: impl FnMut(&mut Host<S, RenderClock<O>>) -> R + MaybeSend + 'static,
    ) -> (R, Vec<f32>, R)
    where
        R: MaybeSend + 'static,
    {
        self.call_progress(move |state| {
            let before = observe(&mut state.host);
            let samples = render_on(state, frames);
            let after = observe(&mut state.host);
            (before, samples, after)
        })
        .await
    }

    /// Render one callback, then observe Host in the same owner turn.
    /// Returns the engine-thread start time beside the samples and observation.
    pub async fn render_timed<R>(
        &self,
        frames: usize,
        observe: impl FnOnce(&mut Host<S, RenderClock<O>>) -> R + MaybeSend + 'static,
    ) -> (Instant, Vec<f32>, R)
    where
        R: MaybeSend + 'static,
    {
        assert!(frames > 0 && frames <= self.max_block_frames.get() as usize);
        self.call(move |state| {
            let render_started = state.render_started.subscribe();
            let start = state.position.load(Ordering::Relaxed);
            let samples = render_on(state, frames);
            let stamp =
                (*render_started.borrow()).expect("the engine observed the rendered callback");
            assert_eq!(
                stamp.position, start,
                "timestamp belongs to the requested callback"
            );
            let observation = observe(&mut state.host);
            (stamp.started, samples, observation)
        })
        .await
    }

    /// Render one callback, returning its engine-thread CPU duration beside the samples.
    ///
    /// Measures on-CPU execution time (`CLOCK_THREAD_CPUTIME_ID` / Mach thread info /
    /// `GetThreadTimes`) so OS scheduler preemption under CPU contention does not inflate
    /// the DSP callback cost. Falls back to wall time on targets without a thread CPU clock.
    pub async fn render_cpu_elapsed(&self, frames: usize) -> (Duration, Vec<f32>) {
        assert!(frames > 0 && frames <= self.max_block_frames.get() as usize);
        self.call(move |state| {
            let render_started = state.render_started.subscribe();
            let start = state.position.load(Ordering::Relaxed);
            let samples = render_on(state, frames);
            let stamp = (*render_started.borrow()).expect("rendered callback");
            assert_eq!(stamp.position, start);
            (stamp.cpu.unwrap_or(stamp.wall), samples)
        })
        .await
    }

    /// Runs controls on the native owner or the harness's persistent browser control worker.
    pub async fn run<R>(&self, f: impl FnOnce() -> R + Send + 'static) -> R
    where
        R: Send + 'static,
    {
        #[cfg(not(target_arch = "wasm32"))]
        return self.call(move |_| f()).await;
        #[cfg(target_arch = "wasm32")]
        self.off.run(f).await
    }

    /// Posts a command and observes the canonical owner's answer.
    #[kithara_test_utils::kithara::hang_watchdog(timeout = Duration::from_secs(5), ctx = String)]
    pub async fn send(&self, command: O::Command) -> Result<(), PlayError>
    where
        O::Command: 'static,
    {
        hang_tick!("Host send: awaiting owner admission".to_owned());
        let remaining = __hang_detector.remaining();
        let answer = self
            .with(move |host| {
                host.send(command)?
                    .wait_until(Instant::now() + remaining)
                    .ok()
                    .expect("Host admission completes within its liveness budget")
                    .map_err(|refused| match refused {
                        Refused::Owner(error) => error,
                        Refused::Unanswered => PlayError::SessionGone {
                            reason: "the owner dropped a command unanswered",
                        },
                    })
            })
            .await;
        hang_reset!();
        answer
    }

    /// The session grid the Host publishes as its own beat grid.
    pub async fn session_grid(&self) -> BeatGridSnapshot {
        self.call(|state| state.host.snapshot()).await
    }

    pub async fn set_sample_rate(&self, sample_rate: NonZeroU32) -> Result<(), PlayError> {
        self.call(move |state| state.host.set_sample_rate(sample_rate))
            .await
    }

    /// Product offline output format at the rate the session renders now.
    pub async fn spec(&self) -> AudioSpec {
        self.call(|state| output_spec(&state.host)).await
    }

    /// Runs an arbitrary Host operation on the owner thread.
    pub async fn with<R>(
        &self,
        f: impl FnOnce(&mut Host<S, RenderClock<O>>) -> R + MaybeSend + 'static,
    ) -> R
    where
        R: MaybeSend + 'static,
    {
        self.call(move |state| f(&mut state.host)).await
    }
}

#[cfg(not(target_arch = "wasm32"))]
use {
    crate::usdt_trace,
    kithara::play::{SessionError, TransportRevision},
    std::num::NonZeroU64,
};

#[cfg(not(target_arch = "wasm32"))]
impl<S, O> OfflineHostHarness<S, O>
where
    S: HasPool<u8> + HasPool<f32> + Send + Sync + 'static,
    O: Owner<S> + 'static,
{
    /// Runs an owner-thread render sequence supervised by the per-block progress liveness watchdog.
    pub async fn on_owner<R>(
        &self,
        job: impl FnOnce(OfflineHostRender<'_, S, O>) -> R + Send + 'static,
    ) -> R
    where
        R: Send + 'static,
    {
        let max_block_frames = self.max_block_frames;
        self.call_progress(move |state| {
            job(OfflineHostRender {
                state,
                max_block_frames,
            })
        })
        .await
    }

    /// Render and apply `then` before another owner operation can run.
    pub(super) async fn render_then<R>(
        &self,
        frames: usize,
        then: impl FnOnce() -> R + MaybeSend + 'static,
    ) -> (Vec<f32>, R)
    where
        R: MaybeSend + 'static,
    {
        self.call_progress(move |state| {
            let samples = render_on(state, frames);
            (samples, then())
        })
        .await
    }

    /// Runs a render sequence supervised by the per-block progress liveness watchdog.
    pub(super) async fn sequence<R>(
        &self,
        job: impl FnOnce(&mut HostState<S, O>) -> R + Send + 'static,
    ) -> R
    where
        R: Send + 'static,
    {
        self.call_progress(job).await
    }

    /// The transport revision the callback last presented PCM under.
    pub async fn transport_revision(&self) -> Result<TransportRevision, PlayError> {
        usdt_trace::last("pcm_consumed_identity")
            .and_then(|event| event.field("transport_revision"))
            .and_then(NonZeroU64::new)
            .map(TransportRevision::from)
            .ok_or(PlayError::Session(SessionError::TransportNotProcessed))
    }
}

fn render_into_on<S, O: Owner<S>>(state: &mut HostState<S, O>, frames: usize, out: &mut Vec<f32>)
where
    S: HasPool<u8> + HasPool<f32> + Send + Sync + 'static,
{
    let frame_count = u64::try_from(frames).expect("offline render frame count fits u64");
    let spec = output_spec(&state.host);
    let start = state.position.load(Ordering::Relaxed);
    let end = start
        .checked_add(frame_count)
        .expect("offline render timeline fits u64");
    let request = OfflineRenderRequest::builder()
        .spec(spec)
        .frames(start..end)
        .build();
    let cancel = CancelScope::new(None);
    let mut sink = ProgressSink {
        samples: out,
        channels: usize::from(spec.channels()),
        progress: &state.progress,
    };
    state
        .host
        .render(&request, &cancel.token(), &mut sink)
        .unwrap_or_else(|error| panic!("render product offline Host: {error}"));
    state.position.store(end, Ordering::Relaxed);
}

fn render_on<S, O: Owner<S>>(state: &mut HostState<S, O>, frames: usize) -> Vec<f32>
where
    S: HasPool<u8> + HasPool<f32> + Send + Sync + 'static,
{
    let channels = usize::from(output_spec(&state.host).channels());
    let mut samples = Vec::with_capacity(frames.saturating_mul(channels));
    render_into_on(state, frames, &mut samples);
    samples
}

/// Renders `frames` forward from the cursor the owner thread keeps, in `block`
/// quanta. Every render of this session runs on that thread, so the session's
/// own cursor and this one never disagree and a request never needs re-anchoring.
#[kithara_test_utils::kithara::hang_watchdog(timeout = Duration::from_secs(5), ctx = String)]
fn render_forward_on<S, O: Owner<S>>(state: &mut HostState<S, O>, block: u64, frames: u64) -> u64
where
    S: HasPool<u8> + HasPool<f32> + Send + Sync + 'static,
{
    let spec = output_spec(&state.host);
    let cancel = CancelScope::new(None);
    let mut cursor = state.position.load(Ordering::Relaxed);
    let mut rendered = 0;
    while rendered < frames {
        hang_tick!(format!(
            "Host render: {rendered}/{frames} frames complete, cursor {cursor}, block {block}"
        ));
        let end = cursor
            .checked_add(block.min(frames - rendered))
            .expect("offline render timeline fits u64");
        let request = OfflineRenderRequest::builder()
            .spec(spec)
            .frames(cursor..end)
            .build();
        let report = state
            .host
            .render(&request, &cancel.token(), &mut DiscardSink)
            .unwrap_or_else(|error| panic!("render product offline Host forward: {error}"));
        cursor = end;
        rendered += report.frames;
        if report.frames > 0 {
            record_render_progress(&state.progress, report.frames);
            hang_reset!();
        }
    }
    state.position.store(cursor, Ordering::Relaxed);
    rendered
}

/// Drops rendered audio: a forward render is taken for the timeline it
/// advances, not for the samples it produces.
struct DiscardSink;

impl RenderSink for DiscardSink {
    fn write(&mut self, _samples: &[f32]) -> Result<(), RenderSinkError> {
        Ok(())
    }
}

struct ProgressSink<'a> {
    samples: &'a mut Vec<f32>,
    channels: usize,
    progress: &'a watch::Sender<RenderProgress>,
}

impl RenderSink for ProgressSink<'_> {
    fn write(&mut self, samples: &[f32]) -> Result<(), RenderSinkError> {
        self.samples.extend_from_slice(samples);
        let frames = u64::try_from(samples.len() / self.channels)
            .expect("rendered block frame count fits u64");
        record_render_progress(self.progress, frames);
        Ok(())
    }
}

pub type FxSlot = Arc<dyn kithara::effects::FxSlot<crate::bufpool_ext::TestPools>>;

struct FixtureEffect<F>(F, Vec<kithara::effects::FxSlotParam>);

impl<F> kithara::effects::FxSlot<crate::bufpool_ext::TestPools> for FixtureEffect<F>
where
    F: Fn() -> Box<dyn kithara::effects::DeckEffect> + Send + Sync,
{
    fn parameters(&self) -> Vec<kithara::effects::FxSlotParam> {
        self.1.clone()
    }

    fn prepare(
        &self,
        _: NonZeroU32,
        _: NonZeroU32,
        _: &PoolRegion<crate::bufpool_ext::TestPools>,
    ) -> Result<Box<dyn kithara::effects::DeckEffect>, kithara::effects::FxPrepareError> {
        Ok((self.0)())
    }
}

/// A fixture slot with no declared slot parameters.
pub fn fx_slot(
    build: impl Fn() -> Box<dyn kithara::effects::DeckEffect> + Send + Sync + 'static,
) -> FxSlot {
    fx_slot_with_params(Vec::new(), build)
}

/// A fixture slot with explicit declared parameter domains and initial values.
pub fn fx_slot_with_params(
    params: Vec<kithara::effects::FxSlotParam>,
    build: impl Fn() -> Box<dyn kithara::effects::DeckEffect> + Send + Sync + 'static,
) -> FxSlot {
    Arc::new(FixtureEffect(build, params))
}

pub struct TapProbe {
    drops: Arc<AtomicU64>,
    pcm: HeapCons<f32>,
}

impl TapProbe {
    pub(crate) fn channel(capacity: usize) -> (MixTapWriter, Self) {
        let (pcm_tx, pcm_rx) = HeapRb::<f32>::new(capacity).split();
        let drops = Arc::new(AtomicU64::new(0));
        (
            MixTapWriter::new(pcm_tx, Arc::clone(&drops)),
            Self { drops, pcm: pcm_rx },
        )
    }

    pub fn drain(&mut self) -> Vec<f32> {
        self.pcm.pop_iter().collect()
    }

    /// Drains a delivered batch into preallocated storage, rejecting incomplete PCM.
    pub(crate) fn drain_exact_into(
        &mut self,
        samples: &mut Vec<f32>,
        frames: u64,
        channels: u16,
    ) -> Result<(), String> {
        let start = samples.len();
        samples.extend(self.pcm.pop_iter());
        let expected = usize::try_from(frames)
            .expect("batch frames fit usize")
            .checked_mul(usize::from(channels))
            .expect("batch samples fit usize");
        assert!(channels > 0, "capture channels must be non-zero");
        let drops = self.drops();
        if drops != 0 {
            return Err(format!(
                "Output tap lost samples: observed {drops}, expected 0"
            ));
        }
        let captured = samples.len() - start;
        if captured != expected {
            return Err(format!(
                "Output tap captures every delivered channel: captured {captured}, expected {expected}"
            ));
        }
        if samples[start..].iter().any(|sample| !sample.is_finite()) {
            return Err("non-finite Output PCM".to_owned());
        }
        Ok(())
    }

    pub fn drain_into(&mut self, samples: &mut Vec<f32>) -> usize {
        let before = samples.len();
        samples.extend(self.pcm.pop_iter());
        samples.len() - before
    }

    #[must_use]
    pub fn drops(&self) -> u64 {
        self.drops.load(Ordering::Relaxed)
    }

    #[must_use]
    pub fn writer_alive(&self) -> bool {
        self.pcm.write_is_held()
    }
}

/// Asserts the position the player reported over one measurement window tracks
/// the frames the renderer put through it. Use [`OfflineHostHarness::observe`]
/// to sample the latest committed position alongside the cursor: an observer
/// can be descheduled between receiving an event and reading the cursor.
///
/// Different owners keep the two numbers: the offline renderer keeps the
/// cursor, and the player keeps position. Their agreement reflects playback,
/// not render cadence, at any cadence.
///
/// # Panics
///
/// Panics when the playhead and the cursor disagree by more than one progress
/// quantum, naming both numbers.
pub fn assert_playhead_tracks_renderer(gain: f64, frames: u64, spec: AudioSpec, label: &str) {
    let rendered = spec
        .duration_for(frames)
        .expect("render cursor advance fits a duration")
        .as_secs_f64();
    let drift = gain - rendered;
    assert!(
        drift.abs() <= PROGRESS_QUANTUM_SECS,
        "playhead lost the renderer [{label}]: position gained {gain:.3}s while the renderer \
         advanced {rendered:.3}s ({frames} frames), a drift of {drift:.3}s over the \
         {PROGRESS_QUANTUM_SECS}s progress quantum"
    );
}

/// The output format the session renders at now; a rate change moves it.
fn output_spec<S, O: Owner<S>>(host: &Host<S, O>) -> AudioSpec
where
    S: HasPool<u8> + HasPool<f32> + Send + Sync + 'static,
{
    let rate = host.output_sample_rate().output();
    AudioSpec::stereo(
        NonZeroU32::new(rate).expect("product offline Host renders at a non-zero rate"),
    )
}

impl<S> OfflineHostHarness<S>
where
    S: HasPool<u8> + HasPool<f32> + Send + Sync + 'static,
{
    /// Transfer one configured player facade into the product Host.
    pub async fn insert<P>(&self, player: P) -> Result<HostOwned<P>, PlayError>
    where
        P: DeckControl + HostedDeck<S> + MaybeSend + 'static,
        P::Control: MaybeSend,
    {
        self.call(move |state| state.host.insert(player)).await
    }

    pub async fn insert_control<P>(&self, player: P) -> Result<P::Control, PlayError>
    where
        P: DeckControl + HostedDeck<S> + MaybeSend + 'static,
        P::Control: Clone + MaybeSend,
    {
        self.insert(player)
            .await
            .map(|owned| owned.control().clone())
    }

    pub async fn insert_observed<P>(
        &self,
        player: P,
    ) -> Result<(HostOwned<ObservedDeck<P>>, Arc<Mutex<DeckSnapshot>>), PlayError>
    where
        P: DeckControl + HostedDeck<S> + MaybeSend + 'static,
        P::Control: MaybeSend,
    {
        self.insert_observed_with_underruns(player, None).await
    }

    async fn insert_observed_with_underruns<P>(
        &self,
        player: P,
        underruns: Option<broadcast::Sender<DeckEvent>>,
    ) -> Result<(HostOwned<ObservedDeck<P>>, Arc<Mutex<DeckSnapshot>>), PlayError>
    where
        P: DeckControl + HostedDeck<S> + MaybeSend + 'static,
        P::Control: MaybeSend,
    {
        let snapshot = Arc::new(Mutex::new(DeckSnapshot::default()));
        let member = self
            .insert(ObservedDeck {
                inner: player,
                snapshot: snapshot.clone(),
                underruns,
            })
            .await?;
        Ok((member, snapshot))
    }
}

#[cfg(test)]
mod capture_tests {
    use ringbuf::traits::Producer;

    use super::*;

    #[kithara_test_utils::kithara::test(native)]
    fn output_capture_preserves_all_channels_and_empty_tail() {
        let (mut writer, pcm) = HeapRb::<f32>::new(4).split();
        let input = [0.0_f32, -0.0, 0.25, -0.5];
        assert_eq!(writer.push_slice(&input), input.len());
        let mut tap = TapProbe {
            pcm,
            drops: Arc::new(AtomicU64::new(0)),
        };
        let mut captured = Vec::with_capacity(input.len());
        tap.drain_exact_into(&mut captured, 2, 2)
            .expect("complete Output PCM");
        tap.drain_exact_into(&mut captured, 0, 2)
            .expect("empty Output tail");
        assert_eq!(
            captured
                .iter()
                .map(|sample| sample.to_bits())
                .collect::<Vec<_>>(),
            input.map(f32::to_bits)
        );
        assert!(tap.writer_alive());
        drop(writer);
        assert!(!tap.writer_alive());
    }

    #[kithara_test_utils::kithara::test(native)]
    fn output_capture_rejects_missing_extra_dropped_and_nonfinite_samples() {
        for (input, drops, expected) in [
            (
                vec![0.0_f32],
                0,
                "Output tap captures every delivered channel: captured 1, expected 2",
            ),
            (
                vec![0.0, 0.0, 0.0],
                0,
                "Output tap captures every delivered channel: captured 3, expected 2",
            ),
            (
                vec![0.0, 0.0],
                1,
                "Output tap lost samples: observed 1, expected 0",
            ),
            (vec![0.0, f32::NAN], 0, "non-finite Output PCM"),
            (vec![f32::INFINITY, 0.0], 0, "non-finite Output PCM"),
        ] {
            let (mut writer, pcm) = HeapRb::<f32>::new(4).split();
            assert_eq!(writer.push_slice(&input), input.len());
            let mut tap = TapProbe {
                drops: Arc::new(AtomicU64::new(drops)),
                pcm,
            };
            assert_eq!(
                tap.drain_exact_into(&mut Vec::with_capacity(4), 1, 2)
                    .expect_err("invalid capture must not become a passing witness"),
                expected
            );
        }
    }
}
