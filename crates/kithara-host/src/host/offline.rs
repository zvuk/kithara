use std::num::{NonZeroU16, NonZeroU32, NonZeroUsize};

use kithara_bufpool::{HasPool, PoolRegion};
use kithara_command::Live;
use kithara_effects::LimiterConfig;
use kithara_output::{
    OfflineRenderError, OfflineRenderReport, OfflineRenderRequest, OfflineRenderer, RenderSink,
};
use kithara_platform::{CancelToken, maybe_send::MaybeSend, sync::Arc, time::Duration};
use kithara_play::{PlayError, SlotCount};
use kithara_render::rt::DeckMixerConfig;
use kithara_signal::AudioSpec;
use kithara_worker::{DispatcherConfig, TaskConfig, Worker, WorkerConfig};

use super::{Host, HostConfig, platform::Platform};
use crate::{
    HostCore, HostOwner, HostSettings,
    rt::SessionOutput,
    session::{
        HostDispatcher, HostRoot, RootView,
        offline::{OfflineSessionClient, OfflineTaskConfig, OfflineTaskHandle},
    },
};

mod consts {
    use super::NonZeroU32;

    pub(super) const BLOCK_FRAMES: NonZeroU32 = match NonZeroU32::new(512) {
        Some(value) => value,
        None => unreachable!(),
    };
    #[cfg(test)]
    pub(super) const SAMPLE_RATE: NonZeroU32 = match NonZeroU32::new(44_100) {
        Some(value) => value,
        None => unreachable!(),
    };
}

fn default_dispatcher_config() -> DispatcherConfig {
    DispatcherConfig::builder()
        .name("kithara-engine-offline")
        .capacity(NonZeroUsize::MIN)
        .build()
}

#[bon::bon]
impl<S> HostConfig<S> {
    /// Maximum frames processed by one backend/task quantum.
    #[must_use]
    pub const fn max_block_frames(&self) -> Option<NonZeroU32> {
        match self {
            Self::Offline {
                max_block_frames, ..
            } => Some(*max_block_frames),
            Self::Realtime { .. } => None,
        }
    }

    /// Configure a device-free offline session.
    #[builder(finish_fn = build)]
    pub fn offline(
        #[builder(start_fn)] pools: PoolRegion<S>,
        #[builder(default = consts::BLOCK_FRAMES)] max_block_frames: NonZeroU32,
        #[builder(default = consts::BLOCK_FRAMES)] declick_frames: NonZeroU32,
        #[builder(default = Duration::ZERO)] declared_latency: Duration,
        #[builder(default = crate::consts::MAX_DECKS)] max_decks: NonZeroU16,
        #[builder(default = crate::consts::DECK_CAPACITY)] deck_capacity: NonZeroUsize,
        #[builder(default = DeckMixerConfig::default().slots(), into)] max_deck_slots: SlotCount,
        #[builder(default)] fx_rack: crate::rt::FxRack<S>,
        #[builder(default)] master_fx: crate::rt::FxRack<S>,
        #[builder(default)] limiter: LimiterConfig,
        #[builder(default = crate::consts::DEFAULT_MAX_SAMPLE_RATE)] max_sample_rate: NonZeroU32,
        #[builder(default)] settings: HostSettings,
        #[builder(default = WorkerConfig::new())] worker: WorkerConfig,
        #[builder(default = default_dispatcher_config())] dispatcher: DispatcherConfig,
        #[builder(default = TaskConfig::new())] task: TaskConfig,
    ) -> Self {
        Self::Offline {
            pools,
            max_block_frames,
            declick_frames,
            declared_latency,
            max_decks,
            deck_capacity,
            max_deck_slots,
            fx_rack,
            master_fx,
            limiter,
            max_sample_rate,
            settings: settings.started(limiter),
            worker,
            task,
            dispatcher: Box::new(dispatcher),
        }
    }
}

pub(super) struct OfflineRuntime<S, O: HostOwner<S>> {
    client: Arc<OfflineSessionClient<O::Command>>,
    _dispatcher: kithara_worker::Dispatcher,
    max_block_frames: NonZeroU32,
    _task: OfflineTaskHandle,
    _worker: Worker,
}

type StartedOfflineRuntime<S, O> = (
    Arc<dyn HostDispatcher<<O as HostOwner<S>>::Command>>,
    OfflineRuntime<S, O>,
);
/// An offline session started beside the platform that holds its decks.
pub(super) type StartedOffline<S, O> = (
    Arc<dyn HostDispatcher<<O as HostOwner<S>>::Command>>,
    Platform<S, O>,
    OfflineRuntime<S, O>,
);

impl<S, O: HostOwner<S>> OfflineRuntime<S, O>
where
    S: HasPool<f32> + Send + Sync + 'static,
{
    pub(super) fn new(
        config: HostConfig<S>,
        output: SessionOutput<S>,
        root: HostRoot,
        root_view: RootView,
        layer: impl FnOnce(HostCore<S, O::Deck>) -> O + MaybeSend + 'static,
    ) -> Result<StartedOfflineRuntime<S, O>, PlayError> {
        let channel_config = config.channel_config();
        let HostConfig::Offline {
            pools,
            max_block_frames,
            declick_frames,
            declared_latency,
            settings,
            worker,
            dispatcher,
            task,
            ..
        } = config
        else {
            unreachable!("offline runtime requires offline Host config");
        };
        let settings = Live::new(settings)?;
        let worker = Worker::new(worker);
        let dispatcher = worker.dispatcher(*dispatcher);
        let (client, task_handle) = crate::session::offline::spawn(
            &dispatcher,
            task,
            root,
            root_view,
            OfflineTaskConfig::builder()
                .declared_latency(declared_latency)
                .output(output)
                .settings(settings)
                .channel_config(channel_config)
                .declick_frames(declick_frames)
                .max_block_frames(max_block_frames)
                .pools(pools)
                .build(),
            move |state, inbox| layer(HostCore::new(state, inbox)),
        )?;
        let host_dispatcher: Arc<dyn HostDispatcher<O::Command>> = client.clone();
        Ok((
            host_dispatcher,
            Self {
                client,
                max_block_frames,
                _worker: worker,
                _dispatcher: dispatcher,
                _task: task_handle,
            },
        ))
    }

    fn advance(
        &self,
        position: &mut u64,
        until: u64,
        cancel: &CancelToken,
        mut sink: Option<&mut dyn RenderSink>,
    ) -> Result<u64, OfflineRenderError> {
        let mut rendered_frames = 0;
        while *position < until {
            if cancel.is_cancelled() {
                return Err(OfflineRenderError::Cancelled { rendered_frames });
            }
            let remaining = until - *position;
            let frames = remaining.min(u64::from(self.max_block_frames.get()));
            let frames = u32::try_from(frames).map_err(OfflineRenderError::backend)?;
            let block = self.render_at(*position, frames)?;
            if let Some(sink) = sink.as_mut() {
                if cancel.is_cancelled() {
                    return Err(OfflineRenderError::Cancelled { rendered_frames });
                }
                sink.write(&block)
                    .map_err(|error| OfflineRenderError::sink(rendered_frames, error))?;
            }
            *position = position
                .checked_add(u64::from(frames))
                .ok_or_else(|| OfflineRenderError::backend(TimelineOverflow))?;
            if sink.is_some() {
                rendered_frames = rendered_frames
                    .checked_add(u64::from(frames))
                    .ok_or_else(|| OfflineRenderError::backend(TimelineOverflow))?;
            }
        }
        Ok(rendered_frames)
    }

    /// Renders `request` block by block, the Host's decks ticking ahead of
    /// each block.
    fn render(
        &mut self,
        request: &OfflineRenderRequest,
        spec: AudioSpec,
        cancel: &CancelToken,
        sink: &mut dyn RenderSink,
    ) -> Result<OfflineRenderReport, OfflineRenderError> {
        let requested_frames = request.frame_count()?;
        if request.spec() != spec {
            return Err(OfflineRenderError::SpecMismatch {
                expected: spec,
                actual: request.spec(),
            });
        }
        let mut position = self
            .client
            .published_position()
            .map_err(OfflineRenderError::backend)?;
        if request.frames().start < position {
            return Err(OfflineRenderError::RangeUnavailable {
                requested: request.frames().start,
                current: position,
            });
        }

        self.advance(&mut position, request.frames().start, cancel, None)?;
        let rendered_frames =
            self.advance(&mut position, request.frames().end, cancel, Some(sink))?;
        if cancel.is_cancelled() {
            return Err(OfflineRenderError::Cancelled { rendered_frames });
        }
        debug_assert_eq!(rendered_frames, requested_frames);
        Ok(OfflineRenderReport::new(rendered_frames))
    }

    fn render_at(
        &self,
        position: u64,
        frames: u32,
    ) -> Result<kithara_bufpool::SampleBuffer, OfflineRenderError> {
        self.client
            .render(position, frames)
            .map_err(|error| match error {
                crate::session::offline::OfflineSessionError::CursorChanged { actual, .. } => {
                    OfflineRenderError::RangeUnavailable {
                        requested: position,
                        current: actual,
                    }
                }
                error => OfflineRenderError::backend(error),
            })
    }
}

impl<S, O: HostOwner<S>> OfflineRenderer for Host<S, O>
where
    S: HasPool<f32> + Send + Sync + 'static,
{
    fn render(
        &mut self,
        request: &OfflineRenderRequest,
        cancel: &CancelToken,
        sink: &mut dyn RenderSink,
    ) -> Result<OfflineRenderReport, OfflineRenderError> {
        let rate = self.output_sample_rate().output();
        let rate = NonZeroU32::new(rate).ok_or_else(|| {
            OfflineRenderError::backend(PlayError::Internal(
                "offline session reported a zero output rate".into(),
            ))
        })?;
        let spec = AudioSpec::stereo(rate);
        let (_platform, runtime) = self
            ._session
            .offline_mut()
            .ok_or(OfflineRenderError::SessionModeUnavailable)?;
        runtime.render(request, spec, cancel, sink)
    }
}

#[derive(Debug, thiserror::Error)]
#[error("offline Host timeline overflow")]
struct TimelineOverflow;

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use kithara_command::When;
    use kithara_config::{Configure, LiveConfig};
    use kithara_effects::{Ceiling, LookaheadMs};
    use kithara_output::{
        OfflineRenderError, OfflineRenderRequest, OfflineRenderer, RenderSinkError,
    };
    use kithara_platform::CancelScope;
    use kithara_signal::{ChannelLayout, SessionFrame};
    use kithara_test_utils::{
        bufpool::{TestPools, pools},
        kithara,
    };
    use kithara_warp::{BeatGrid, BeatGridQuery, MapPoint, MapPosition};

    use super::*;
    use crate::{
        HostConfig, HostSettingsChange, HostSettingsControl, MetronomeConfigControl, api::Tempo,
    };

    struct Discard;

    impl RenderSink for Discard {
        fn write(&mut self, _samples: &[f32]) -> Result<(), RenderSinkError> {
            Ok(())
        }
    }

    #[derive(Default)]
    struct Capture(Vec<f32>);

    impl RenderSink for Capture {
        fn write(&mut self, samples: &[f32]) -> Result<(), RenderSinkError> {
            self.0.extend_from_slice(samples);
            Ok(())
        }
    }

    #[kithara::test(native)]
    fn offline_builder_configures_the_host_directly() {
        let sample_rate = NonZeroU32::new(48_000).expect("test sample rate is non-zero");
        let block_frames = NonZeroU32::new(128).expect("test block size is non-zero");
        let config = HostConfig::offline(pools())
            .settings(HostSettings::builder().sample_rate(sample_rate).build())
            .max_block_frames(block_frames)
            .build();

        assert_eq!(config.settings().sample_rate(), sample_rate);
        assert_eq!(config.max_block_frames(), Some(block_frames));

        let host = Host::<TestPools>::new(config).expect("fixture offline Host");
        assert_eq!(host.sample_rate(), sample_rate);
    }

    #[kithara::test(native)]
    #[case::configured(Some(96_000), 96_000)]
    #[case::default(None, 192_000)]
    #[case::ceiling(Some(768_000), 768_000)]
    fn a_rate_above_the_highest_a_session_serves_is_refused_at_start_and_on_change(
        #[case] configured_max: Option<u32>,
        #[case] highest: u32,
    ) {
        let highest = NonZeroU32::new(highest).expect("session maximum");
        let above = highest.saturating_add(1);
        let host_at = |sample_rate| {
            Host::<TestPools>::new(
                HostConfig::offline(pools())
                    .maybe_max_sample_rate(configured_max.and_then(NonZeroU32::new))
                    .settings(HostSettings::builder().sample_rate(sample_rate).build())
                    .build(),
            )
        };
        let refused = host_at(above).err();
        assert!(
            matches!(
                &refused,
                Some(PlayError::InvalidParameter { name, .. }) if name == "sample_rate"
            ),
            "{refused:?}"
        );
        let started_at_max = host_at(highest).expect("the highest rate starts");
        assert_eq!(started_at_max.sample_rate(), highest);
        let host = host_at(crate::consts::DEFAULT_SAMPLE_RATE).expect("initial offline rate");
        host.set_sample_rate(highest)
            .expect("a live change to the maximum is accepted");
        assert_eq!(host.sample_rate(), highest);
        let changed = host.set_sample_rate(above);
        assert!(
            matches!(
                &changed,
                Err(PlayError::InvalidParameter { name, .. }) if name == "sample_rate"
            ),
            "{changed:?}"
        );
        assert_eq!(host.sample_rate(), highest);
    }

    #[kithara::test(native)]
    fn a_master_volume_outside_zero_to_one_is_refused_at_start_and_on_change() {
        let host_at = |volume| {
            let settings = HostSettings::builder().master_volume(volume).build();
            Host::<TestPools>::new(HostConfig::offline(pools()).settings(settings).build())
        };
        let refuses = |error: Option<PlayError>| matches!(error, Some(PlayError::InvalidParameter { name, .. }) if name == "master_volume");
        let host = host_at(0.5).expect("a volume in range starts");
        assert_eq!(host.master_volume(), 0.5);
        for volume in [f32::NAN, f32::INFINITY, -0.01, 1.01] {
            assert!(refuses(host_at(volume).err()), "{volume} at start");
            assert!(
                refuses(host.set_master_volume(volume).err()),
                "{volume} on change"
            );
            assert_eq!(host.master_volume(), 0.5);
        }
        for volume in [0.0, 1.0] {
            host.set_master_volume(volume).expect("a bound is accepted");
            assert_eq!(host.master_volume(), volume);
        }
    }

    #[kithara::test(native)]
    fn realtime_host_rejects_offline_rendering() {
        let mut host = Host::<TestPools>::new(HostConfig::builder(pools()).build())
            .expect("fixture realtime Host");
        let request = OfflineRenderRequest::builder()
            .spec(AudioSpec::stereo(consts::SAMPLE_RATE))
            .frames(0..1)
            .build();
        let cancel = CancelScope::new(None);

        assert!(matches!(
            host.render(&request, &cancel.token(), &mut Discard),
            Err(OfflineRenderError::SessionModeUnavailable)
        ));
    }

    struct CancelOnFirstWrite {
        token: CancelToken,
        samples: Vec<f32>,
    }

    impl RenderSink for CancelOnFirstWrite {
        fn write(&mut self, samples: &[f32]) -> Result<(), RenderSinkError> {
            self.samples.extend_from_slice(samples);
            self.token.cancel();
            Ok(())
        }
    }

    #[derive(Clone, Copy)]
    enum CancelPhase {
        Skip,
        Sink,
    }

    #[kithara::test(native)]
    #[case::skip_phase(CancelPhase::Skip)]
    #[case::sink_phase(CancelPhase::Sink)]
    fn a_cancelled_offline_render_stops_where_it_lands(#[case] phase: CancelPhase) {
        let mut host = tempo_host();
        let spec = AudioSpec::stereo(consts::SAMPLE_RATE);
        match phase {
            CancelPhase::Skip => {
                let request = OfflineRenderRequest::builder()
                    .spec(spec)
                    .frames(256..384)
                    .build();
                let cancel = CancelScope::new(None);
                cancel.cancel();
                let mut sink = Capture::default();
                assert!(matches!(
                    host.render(&request, &cancel.token(), &mut sink),
                    Err(OfflineRenderError::Cancelled { rendered_frames: 0 })
                ));
                assert!(sink.0.is_empty());
                let follow = OfflineRenderRequest::builder()
                    .spec(spec)
                    .frames(0..128)
                    .build();
                let report = host
                    .render(&follow, &CancelScope::new(None).token(), &mut Discard)
                    .expect("a cancelled skip leaves the timeline at frame 0");
                assert_eq!(report.frames, 128);
            }
            CancelPhase::Sink => {
                let request = OfflineRenderRequest::builder()
                    .spec(spec)
                    .frames(0..512)
                    .build();
                let cancel = CancelScope::new(None);
                let mut sink = CancelOnFirstWrite {
                    token: cancel.token(),
                    samples: Vec::new(),
                };
                assert!(matches!(
                    host.render(&request, &cancel.token(), &mut sink),
                    Err(OfflineRenderError::Cancelled {
                        rendered_frames: 128
                    })
                ));
                assert_eq!(sink.samples.len(), 256);
            }
        }
    }

    #[kithara::test(native)]
    fn offline_host_requires_positioned_stereo_and_rejects_unspecified_layout() {
        let mut host = tempo_host();
        let rate = host.sample_rate();
        let unspecified = AudioSpec::new(ChannelLayout::unspecified(2), rate);
        let bad_request = OfflineRenderRequest::builder()
            .spec(unspecified)
            .frames(0..4)
            .build();
        let ok_request = OfflineRenderRequest::builder()
            .spec(AudioSpec::stereo(rate))
            .frames(0..4)
            .build();
        let cancel = CancelScope::new(None);

        assert!(matches!(
            host.render(&bad_request, &cancel.token(), &mut Discard),
            Err(OfflineRenderError::SpecMismatch { expected, actual })
                if expected == AudioSpec::stereo(rate) && actual == unspecified
        ));
        let report = host
            .render(&ok_request, &cancel.token(), &mut Discard)
            .expect("positioned stereo offline capture request succeeds");
        assert_eq!(report.frames, 4);
    }

    /// The output block of [`tempo_host`]: one block is the delivery of a
    /// change its owner pass sends.
    const BLOCK_FRAMES: u32 = 128;

    fn tempo_host() -> Host<TestPools> {
        let block_frames = NonZeroU32::new(BLOCK_FRAMES).expect("test block size is non-zero");
        let config = HostConfig::offline(pools())
            .max_block_frames(block_frames)
            .build();
        Host::<TestPools>::new(config).expect("fixture offline Host")
    }

    fn render_frames(host: &mut Host<TestPools>, frames: std::ops::Range<u64>) {
        render_into(host, frames, &mut Discard);
    }

    /// The interleaved samples `frames` render to.
    fn render_samples(host: &mut Host<TestPools>, frames: std::ops::Range<u64>) -> Vec<f32> {
        let mut capture = Capture::default();
        render_into(host, frames, &mut capture);
        capture.0
    }

    fn render_into(
        host: &mut Host<TestPools>,
        frames: std::ops::Range<u64>,
        sink: &mut dyn RenderSink,
    ) {
        let request = OfflineRenderRequest::builder()
            .spec(AudioSpec::stereo(consts::SAMPLE_RATE))
            .frames(frames)
            .build();
        let cancel = CancelScope::new(None);
        host.render(&request, &cancel.token(), sink)
            .expect("offline render");
    }

    fn tempo(beats_per_minute: f64) -> Tempo {
        Tempo::new(beats_per_minute).expect("fixture tempo is in range")
    }

    /// Tempo the Host grid resolves at session frame `frame`.
    fn grid_bpm(host: &Host<TestPools>, frame: i64) -> f64 {
        let grid = host.snapshot();
        let position = MapPoint::new(grid.stamp(), MapPosition::Session(SessionFrame::new(frame)));
        let BeatGridQuery::Resolved(estimate) = grid.tempo_at(position) else {
            panic!("the Host grid resolves its tempo at frame {frame}");
        };
        f64::from(*estimate.value())
    }

    #[kithara::test(native)]
    fn a_tempo_change_at_a_frame_reanchors_the_transport_on_that_frame() {
        let mut host = tempo_host();
        render_frames(&mut host, 0..256);
        assert_eq!(host.tempo(), tempo(120.0), "a Host starts at 120 BPM");
        assert_eq!(grid_bpm(&host, 200), 120.0, "the transport counts 120 BPM");

        host.configure(
            HostSettingsChange::Tempo(tempo(128.0)),
            When::At(SessionFrame::new(1_000)),
        )
        .expect("a frame two blocks ahead is reachable");
        render_frames(&mut host, 256..896);
        assert_eq!(
            host.tempo(),
            tempo(120.0),
            "the getter keeps 120 BPM until the change applies"
        );

        render_frames(&mut host, 896..1_024);
        assert_eq!(
            host.tempo(),
            tempo(128.0),
            "the getter shows the change once its receipt arrives"
        );
        assert_eq!(
            grid_bpm(&host, 999),
            120.0,
            "the frame before the change keeps 120 BPM"
        );
        let settled = grid_bpm(&host, 1_000 + i64::from(consts::SAMPLE_RATE.get()));
        assert!(
            (settled - 128.0).abs() < 1e-9,
            "a second after the change the transport counts 128 BPM, got {settled}"
        );
    }

    #[kithara::test(native)]
    fn a_tempo_change_at_a_rendered_frame_is_late() {
        let mut host = tempo_host();
        render_frames(&mut host, 0..2_048);

        assert!(matches!(
            host.configure(
                HostSettingsChange::Tempo(tempo(128.0)),
                When::At(SessionFrame::new(1_000)),
            ),
            Err(PlayError::Late)
        ));
        assert_eq!(host.tempo(), tempo(120.0), "a late change changes nothing");
    }

    #[kithara::test(native)]
    fn a_change_one_block_ahead_is_accepted_offline() {
        let mut host = tempo_host();
        render_frames(&mut host, 0..128);

        host.configure(
            HostSettingsChange::Tempo(tempo(128.0)),
            When::At(SessionFrame::new(256)),
        )
        .expect("one block gives the offline owner enough delivery lead");
        assert_eq!(host.tempo(), tempo(120.0));
        render_frames(&mut host, 128..384);
        assert_eq!(host.tempo(), tempo(128.0));
    }

    #[kithara::test(native)]
    fn without_a_render_context_a_frame_has_no_clock_and_the_next_moment_applies_at_once() {
        let mut host = tempo_host();

        assert!(matches!(
            host.configure(
                HostSettingsChange::Tempo(tempo(128.0)),
                When::At(SessionFrame::new(1_000)),
            ),
            Err(PlayError::Untimed)
        ));
        host.set_tempo(tempo(128.0))
            .expect("the next moment needs no clock");
        assert_eq!(host.tempo(), tempo(128.0), "the change applies at once");

        render_frames(&mut host, 0..128);
        assert_eq!(
            grid_bpm(&host, 64),
            128.0,
            "the transport starts at the configured tempo"
        );
    }

    #[kithara::test(native)]
    fn an_offline_metronome_level_change_sounds_from_the_first_frame_its_pass_reaches() {
        // Beat 1 at 120 BPM falls on frame 22 050, inside the block from 22 016.
        let beat_block = 22_016..22_144;
        // A change for the next moment lands one delivery after its pass.
        let pass_block = beat_block.start - u64::from(BLOCK_FRAMES)..beat_block.start;
        let mut full_host = tempo_host();
        let mut quiet_host = tempo_host();
        for host in [&mut full_host, &mut quiet_host] {
            host.metronome()
                .set_enabled(true)
                .expect("the metronome switches on");
            render_frames(host, 0..pass_block.start);
        }

        quiet_host
            .metronome()
            .set_level(0.5)
            .expect("half level is in bounds");
        for host in [&mut full_host, &mut quiet_host] {
            render_frames(host, pass_block.clone());
        }
        assert_eq!(
            quiet_host.metronome().level(),
            1.0,
            "the change waits for the first frame its pass can reach"
        );
        let full = render_samples(&mut full_host, beat_block.clone());
        let quiet = render_samples(&mut quiet_host, beat_block);

        assert_eq!(
            quiet_host.metronome().level(),
            0.5,
            "the getter shows the level once its receipt arrives"
        );
        assert!(
            full.iter().any(|sample| sample.abs() > 0.1),
            "the block carries the click of beat 1"
        );
        for (index, (full, quiet)) in full.iter().zip(&quiet).enumerate() {
            assert!(
                (quiet - full * 0.5).abs() < 1e-6,
                "sample {index} sounds at half level: full {full}, quiet {quiet}"
            );
        }
    }

    /// A [`tempo_host`] under `limiter` with its metronome on.
    fn clicking_host(limiter: LimiterConfig) -> Host<TestPools> {
        let block_frames = NonZeroU32::new(128).expect("test block size is non-zero");
        let config = HostConfig::offline(pools())
            .limiter(limiter)
            .max_block_frames(block_frames)
            .build();
        let host = Host::<TestPools>::new(config).expect("fixture offline Host");
        host.metronome()
            .set_enabled(true)
            .expect("the metronome switches on");
        host
    }

    #[kithara::test(native)]
    fn a_recording_under_a_lookahead_holds_its_content_the_lookahead_later() {
        /// Beat 1 at 120 BPM clicks on frame 22 050; the content holds its whole click.
        const CONTENT: std::ops::Range<u64> = 21_504..25_600;
        let lookahead = LimiterConfig::builder()
            .lookahead_ms(LookaheadMs::try_from(10.0).expect("limiter lookahead"))
            .build();
        let latency =
            u64::try_from(lookahead.latency_frames(consts::SAMPLE_RATE)).expect("latency frames");
        let mut direct = clicking_host(LimiterConfig::default());
        let mut delayed = clicking_host(lookahead);

        render_frames(&mut direct, 0..CONTENT.start);
        let content = render_samples(&mut direct, CONTENT);
        let pre_roll = render_samples(&mut delayed, 0..latency);
        render_frames(&mut delayed, latency..CONTENT.start + latency);
        let request = OfflineRenderRequest::builder()
            .spec(AudioSpec::stereo(consts::SAMPLE_RATE))
            .frames(CONTENT.start + latency..CONTENT.end + latency)
            .build();
        let mut recording = Capture::default();
        let report = delayed
            .render(&request, &CancelScope::new(None).token(), &mut recording)
            .expect("offline render");

        assert!(
            content.iter().any(|sample| *sample != 0.0),
            "the content holds the click of beat 1"
        );
        assert!(
            pre_roll.iter().all(|sample| *sample == 0.0),
            "the first lookahead frames are silent pre-roll"
        );
        assert_eq!(
            report.frames,
            CONTENT.end - CONTENT.start,
            "the report counts the frames asked for"
        );
        assert!(
            recording.0 == content,
            "the frames the lookahead later hold the content bit for bit"
        );
    }

    fn ceiling(value: f32) -> Ceiling {
        Ceiling::try_from(value).expect("fixture ceilings are in range")
    }

    #[kithara::test(native)]
    fn limiter_control_a_host_starts_on_at_its_limiter_ceiling() {
        let mut settings = HostSettings::default();
        settings.apply_change(HostSettingsChange::LimiterCeiling(ceiling(0.9)));
        settings.apply_change(HostSettingsChange::LimiterEnabled(false));
        let config = HostConfig::offline(pools())
            .limiter(LimiterConfig::builder().ceiling(ceiling(0.5)).build())
            .max_block_frames(NonZeroU32::new(BLOCK_FRAMES).expect("test block size is non-zero"))
            .settings(settings)
            .build();
        assert_eq!(
            config.settings().limiter_ceiling(),
            ceiling(0.5),
            "a config starts at its limiter's ceiling"
        );
        assert!(
            config.settings().limiter_enabled(),
            "a config starts with its limiter on"
        );

        let host = Host::<TestPools>::new(config).expect("fixture offline Host");
        assert_eq!(host.limiter_ceiling(), ceiling(0.5));
        assert!(
            host.limiter_enabled(),
            "every Host starts with its limiter on"
        );
        host.set_limiter_ceiling(ceiling(0.7))
            .expect("the next moment needs no clock");
        host.set_limiter_enabled(false)
            .expect("the next moment needs no clock");
        assert_eq!(
            (host.limiter_ceiling(), host.limiter_enabled()),
            (ceiling(0.7), false),
            "without a render context both changes apply at once"
        );
    }

    #[kithara::test(native)]
    fn limiter_control_a_late_ceiling_change_changes_nothing() {
        let mut host = tempo_host();
        render_frames(&mut host, 0..2_048);

        assert!(matches!(
            host.configure(
                HostSettingsChange::LimiterCeiling(ceiling(0.5)),
                When::At(SessionFrame::new(1_000)),
            ),
            Err(PlayError::Late)
        ));
        assert_eq!(
            host.limiter_ceiling(),
            Ceiling::DEFAULT,
            "a late change changes nothing"
        );
        render_frames(&mut host, 2_048..4_096);
        assert_eq!(
            host.limiter_ceiling(),
            Ceiling::DEFAULT,
            "nor does it apply later"
        );
    }

    #[kithara::test(native)]
    fn limiter_control_a_click_sounds_under_the_ceiling_of_its_delayed_frame() {
        /// Beat 1 at 120 BPM clicks on frame 22 050; the content holds its whole click.
        const CONTENT: std::ops::Range<u64> = 21_504..25_600;
        /// After beat 1 is generated, and more than the 5 ms the ceiling takes to settle
        /// before its click leaves the 10 ms lookahead.
        const CHANGE: i64 = 22_150;
        let lookahead = LimiterConfig::builder()
            .lookahead_ms(LookaheadMs::try_from(10.0).expect("limiter lookahead"))
            .build();
        let latency =
            u64::try_from(lookahead.latency_frames(consts::SAMPLE_RATE)).expect("latency frames");
        let content = CONTENT.start + latency..CONTENT.end + latency;
        let mut full = clicking_host(lookahead);
        let mut half = clicking_host(lookahead);
        for host in [&mut full, &mut half] {
            render_frames(host, 0..CONTENT.start);
        }

        half.configure(
            HostSettingsChange::LimiterCeiling(ceiling(0.49)),
            When::At(SessionFrame::new(CHANGE)),
        )
        .expect("a change ahead of the render is in time");
        for host in [&mut full, &mut half] {
            render_frames(host, CONTENT.start..content.start);
        }
        let full_click = render_samples(&mut full, content.clone());
        let half_click = render_samples(&mut half, content);

        assert_eq!(
            half.limiter_ceiling(),
            ceiling(0.49),
            "the getter shows the ceiling the render applied"
        );
        assert!(
            full_click.iter().any(|sample| sample.abs() > 0.1),
            "the content holds the click of beat 1"
        );
        let onset = |pcm: &[f32]| pcm.iter().position(|sample| *sample != 0.0);
        assert_eq!(
            onset(&half_click),
            onset(&full_click),
            "the click keeps its frame under the lookahead"
        );
        for (index, (full, half)) in full_click.iter().zip(&half_click).enumerate() {
            assert!(
                (half - full * 0.5).abs() < 1e-6,
                "sample {index} sounds at half the ceiling: full {full}, half {half}"
            );
        }
    }
}
