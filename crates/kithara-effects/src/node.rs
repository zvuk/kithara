use core::{fmt::Write as _, num::NonZeroU32};

use firewheel::{
    StreamInfo,
    channel_config::{ChannelConfig, ChannelCount},
    mask::MaskType,
    node::{
        AudioNode, AudioNodeInfo, AudioNodeProcessor, ConstructProcessorContext, EmptyConfig,
        NodeError, ProcBuffers, ProcExtra, ProcInfo, ProcStore, ProcStreamCtx, ProcessStatus,
    },
};
use kithara_bufpool::{HasPool, PoolRegion};
use kithara_test_utils::kithara;

use crate::{
    LimiterConfig, LimiterControls, LimiterError, LowestGain, PeakLimiter, consts::STEREO,
};

/// The session side of a [`LimiterNode`]: the controls of each block, and where
/// each block's gain goes.
pub trait LimiterSession: Clone + Send + 'static {
    /// The controls over a block of `frames` frames, each from its frame, in
    /// frame order; none keeps the controls in force.
    fn controls(
        &self,
        store: &ProcStore,
        frames: usize,
    ) -> impl Iterator<Item = LimiterControls> + Clone;

    /// The lowest gain the limiter applied, reported when the processor is built, after each
    /// block it renders and after each successful retune.
    fn report(&mut self, gain: LowestGain);
}

/// Firewheel adapter around the shared [`PeakLimiter`]: the only site that sees
/// Firewheel buffers. Its session sets the limiter's controls from the frame
/// each applies on and takes the gain of every block.
#[derive_where::derive_where(Clone, Debug; C)]
pub struct LimiterNode<S, C> {
    config: LimiterConfig,
    enabled: bool,
    max_rate: NonZeroU32,
    pools: PoolRegion<S>,
    session: C,
}

impl<S, C> LimiterNode<S, C> {
    /// Wrap `config` in a node the session graph can install, limiting from its
    /// ceiling and, unless `enabled` is false, on. A processor takes its storage
    /// for every stream rate up to `max_rate` from `pools` once, when it is built.
    #[must_use]
    pub const fn new(
        config: LimiterConfig,
        enabled: bool,
        max_rate: NonZeroU32,
        pools: PoolRegion<S>,
        session: C,
    ) -> Self {
        Self {
            config,
            enabled,
            max_rate,
            pools,
            session,
        }
    }
}

impl<S, C> AudioNode for LimiterNode<S, C>
where
    S: HasPool<f32> + Send + Sync + 'static,
    C: LimiterSession,
{
    type Configuration = EmptyConfig;

    fn construct_processor(
        &self,
        _config: &Self::Configuration,
        cx: ConstructProcessorContext,
    ) -> Result<impl AudioNodeProcessor, NodeError> {
        LimiterProcessor::new(
            cx.stream_info.sample_rate,
            self.max_rate,
            self.config,
            self.enabled,
            &self.pools,
            self.session.clone(),
        )
        .map_err(|error| NodeError(Box::new(error)))
    }

    fn info(&self, _config: &Self::Configuration) -> Result<AudioNodeInfo, NodeError> {
        Ok(AudioNodeInfo::new()
            .debug_name("session_limiter")
            .channel_config(ChannelConfig {
                num_inputs: ChannelCount::STEREO,
                num_outputs: ChannelCount::STEREO,
            }))
    }
}

struct LimiterProcessor<C> {
    limiter: PeakLimiter,
    /// Set while the stream rate needs more lookahead than the limiter holds: the
    /// output stays silent until a stream that fits, which starts at the controls
    /// of the last silent block.
    muted: bool,
    session: C,
}

impl<C: LimiterSession> LimiterProcessor<C> {
    fn new<S: HasPool<f32>>(
        sample_rate: NonZeroU32,
        max_rate: NonZeroU32,
        config: LimiterConfig,
        enabled: bool,
        pools: &PoolRegion<S>,
        mut session: C,
    ) -> Result<Self, LimiterError> {
        let mut limiter = PeakLimiter::new(sample_rate, max_rate, STEREO, config, pools)?;
        limiter.set_enabled(enabled);
        limiter.reset();
        session.report(limiter.take_lowest_gain());
        Ok(Self {
            limiter,
            session,
            muted: false,
        })
    }
}

impl<C: LimiterSession> AudioNodeProcessor for LimiterProcessor<C> {
    /// Retune in the storage the processor was built with; never takes from the region.
    fn new_stream(&mut self, stream_info: &StreamInfo, context: &mut ProcStreamCtx) {
        match self.limiter.retune(stream_info.sample_rate) {
            Ok(()) => {
                self.session.report(self.limiter.take_lowest_gain());
                self.muted = false;
            }
            Err(error) => {
                if !self.muted {
                    let _ = context.logger.try_error_with(|line| {
                        let _ = write!(line, "the session limiter silences the output: {error}");
                    });
                }
                self.muted = true;
            }
        }
    }

    #[kithara::rtsan_forbid_blocking]
    fn process(
        &mut self,
        info: &ProcInfo,
        buffers: ProcBuffers,
        extra: &mut ProcExtra,
    ) -> ProcessStatus {
        let controls = self.session.controls(&extra.store, info.frames);
        if self.muted {
            let mut silent: [&mut [f32]; 2] = [&mut [], &mut []];
            self.limiter.process_planar(&mut silent, controls);
            return ProcessStatus::ClearAllOutputs;
        }
        if buffers.inputs.len() < STEREO.get() || buffers.outputs.len() < STEREO.get() {
            return ProcessStatus::Bypass;
        }

        buffers.outputs[0][..info.frames].copy_from_slice(&buffers.inputs[0][..info.frames]);
        buffers.outputs[1][..info.frames].copy_from_slice(&buffers.inputs[1][..info.frames]);

        let Some((out_l_slice, rest)) = buffers.outputs.split_first_mut() else {
            return ProcessStatus::Bypass;
        };
        let Some(out_r_slice) = rest.first_mut() else {
            return ProcessStatus::Bypass;
        };
        let mut channels: [&mut [f32]; 2] = [
            &mut out_l_slice[..info.frames],
            &mut out_r_slice[..info.frames],
        ];
        self.limiter.process_planar(&mut channels, controls);
        self.session.report(self.limiter.take_lowest_gain());

        if info.in_silence_mask.all_channels_silent(STEREO.get())
            && channels
                .iter()
                .all(|channel| channel.iter().all(|sample| *sample == 0.0))
        {
            ProcessStatus::OutputsModifiedWithMask(MaskType::Silence(info.in_silence_mask))
        } else {
            ProcessStatus::OutputsModified
        }
    }
}

#[cfg(test)]
mod tests {
    use core::time::Duration;

    use firewheel::{
        clock::InstantSamples,
        dsp::{buffer::ConstSequentialBuffer, declick::DeclickValues},
        log::{RealtimeLoggerConfig, RealtimeLoggerMainThread, realtime_logger},
        mask::{ConnectedMask, ConstantMask, SilenceMask},
        node::{NUM_SCRATCH_BUFFERS, ProcStore, StreamStatus},
    };

    use super::*;
    use crate::{
        Ceiling, LookaheadMs,
        test_pools::{pools, pools_with_budget},
    };

    const FRAMES: usize = 16;

    type Block = [f32; FRAMES];

    fn rate(hz: u32) -> NonZeroU32 {
        NonZeroU32::new(hz).unwrap()
    }

    fn lookahead(ms: f32) -> LimiterConfig {
        LimiterConfig::builder()
            .lookahead_ms(LookaheadMs::try_from(ms).unwrap())
            .build()
    }

    /// Firewheel's side of one processor: the block it hands over, the context a new
    /// stream brings, and the main-thread end of the realtime log.
    struct Rig {
        info: ProcInfo,
        extra: ProcExtra,
        log: RealtimeLoggerMainThread,
    }

    impl Rig {
        fn new(sample_rate: NonZeroU32) -> Self {
            let (logger, log) = realtime_logger(RealtimeLoggerConfig::default());
            Self {
                info: ProcInfo {
                    sample_rate,
                    frames: FRAMES,
                    in_silence_mask: SilenceMask::default(),
                    out_silence_mask: SilenceMask::default(),
                    in_constant_mask: ConstantMask::default(),
                    out_constant_mask: ConstantMask::default(),
                    in_connected_mask: ConnectedMask::default(),
                    out_connected_mask: ConnectedMask::default(),
                    total_cpu_seconds_recip: 1.0,
                    process_to_playback_delay: None,
                    did_just_unbypass: false,
                    last_marker_instant: InstantSamples(0),
                    sample_rate_recip: f64::from(sample_rate.get()).recip(),
                    clock_samples: InstantSamples(0),
                    duration_since_stream_start: Duration::ZERO,
                    stream_status: StreamStatus::empty(),
                    dropped_frames: 0,
                },
                extra: ProcExtra {
                    logger,
                    store: ProcStore::with_capacity(0),
                    scratch_buffers: ConstSequentialBuffer::<f32, NUM_SCRATCH_BUFFERS>::new(FRAMES),
                    declick_values: DeclickValues::new(NonZeroU32::new(16).unwrap()),
                },
                log,
            }
        }

        fn errors(&mut self) -> Vec<String> {
            let mut errors = Vec::new();
            self.log
                .flush(|error| errors.push(error.to_owned()), |_debug| {});
            errors
        }

        /// One stereo block through `processor`, its input silence mask set from the PCM.
        fn process(
            &mut self,
            processor: &mut impl AudioNodeProcessor,
            left: &Block,
            right: &Block,
        ) -> (ProcessStatus, Block, Block) {
            self.info.in_silence_mask = if left.iter().chain(right).all(|&sample| sample == 0.0) {
                SilenceMask::new_all_silent(2)
            } else {
                SilenceMask::default()
            };
            let (mut out_left, mut out_right) = ([0.0; FRAMES], [0.0; FRAMES]);
            let status = processor.process(
                &self.info,
                ProcBuffers {
                    inputs: &[left, right],
                    outputs: &mut [&mut out_left, &mut out_right],
                },
                &mut self.extra,
            );
            (status, out_left, out_right)
        }

        fn restart(&mut self, processor: &mut impl AudioNodeProcessor, sample_rate: NonZeroU32) {
            self.info.sample_rate = sample_rate;
            self.info.sample_rate_recip = f64::from(sample_rate.get()).recip();
            let stream = StreamInfo {
                sample_rate,
                ..StreamInfo::default()
            };
            processor.new_stream(
                &stream,
                &mut ProcStreamCtx {
                    store: &mut self.extra.store,
                    logger: &mut self.extra.logger,
                },
            );
        }
    }

    /// `processor` runs `blocks` exactly as a limiter freshly built at `sample_rate`.
    fn assert_runs_as_fresh(
        rig: &mut Rig,
        processor: &mut impl AudioNodeProcessor,
        sample_rate: NonZeroU32,
        max_rate: NonZeroU32,
        config: LimiterConfig,
        blocks: &[(f32, f32)],
    ) {
        let mut fresh = PeakLimiter::new(sample_rate, max_rate, STEREO, config, &pools()).unwrap();
        for (index, &(left, right)) in blocks.iter().enumerate() {
            let (left, right) = ([left; FRAMES], [right; FRAMES]);
            let (mut expected_left, mut expected_right) = (left, right);
            fresh.process_planar(&mut [&mut expected_left, &mut expected_right], []);
            let (status, actual_left, actual_right) = rig.process(processor, &left, &right);
            assert_ne!(status, ProcessStatus::ClearAllOutputs, "block {index}");
            assert_eq!(
                actual_left.map(f32::to_bits),
                expected_left.map(f32::to_bits),
                "left block {index}"
            );
            assert_eq!(
                actual_right.map(f32::to_bits),
                expected_right.map(f32::to_bits),
                "right block {index}"
            );
        }
    }

    #[kithara::test(native)]
    fn silent_blocks_preserve_the_same_limiter_lifecycle() {
        let rate = rate(48_000);
        let config = LimiterConfig::default();
        let mut processor =
            LimiterProcessor::new(rate, rate, config, true, &pools(), Script::default()).unwrap();
        let mut reference = PeakLimiter::new(rate, rate, STEREO, config, &pools()).unwrap();
        let mut rig = Rig::new(rate);

        // Authored planar f32 at 48 kHz: attack, two silent blocks, then a quiet
        // onset. The adapter must preserve the owner's PCM exactly (zero tolerance).
        for (block, value) in [4.0, 0.0, 0.0, 0.25].into_iter().enumerate() {
            let left = [value; FRAMES];
            let right = [value * 0.5; FRAMES];
            let mut expected_left = left;
            let mut expected_right = right;
            reference.process_planar(&mut [&mut expected_left, &mut expected_right], []);
            if block == 3 {
                assert!(expected_left[0] > 0.0 && expected_left[0] < value);
            }
            let (status, actual_left, actual_right) = rig.process(&mut processor, &left, &right);
            assert_eq!(
                actual_left.map(f32::to_bits),
                expected_left.map(f32::to_bits),
                "left block {block}"
            );
            assert_eq!(
                actual_right.map(f32::to_bits),
                expected_right.map(f32::to_bits),
                "right block {block}"
            );
            let expected_status = if value == 0.0 {
                ProcessStatus::OutputsModifiedWithMask(MaskType::Silence(
                    SilenceMask::new_all_silent(2),
                ))
            } else {
                ProcessStatus::OutputsModified
            };
            assert_eq!(status, expected_status, "status block {block}");
        }
    }

    #[kithara::test]
    fn silent_input_blocks_carry_the_delayed_audio_until_it_drains() {
        // 0.5 ms at 48 kHz trails by 24 frames: the sounding block leaves over the next two
        // silent-input blocks, and only the third is silence again.
        let rate = rate(48_000);
        let config = lookahead(0.5);
        assert_eq!(config.latency_frames(rate), 24);
        let mut processor =
            LimiterProcessor::new(rate, rate, config, true, &pools(), Script::default()).unwrap();
        let mut reference = PeakLimiter::new(rate, rate, STEREO, config, &pools()).unwrap();
        let mut rig = Rig::new(rate);
        let silence = ProcessStatus::OutputsModifiedWithMask(MaskType::Silence(
            SilenceMask::new_all_silent(2),
        ));
        let mut sounding = Vec::new();
        for (block, (value, expected_status)) in [
            (0.5, ProcessStatus::OutputsModified),
            (0.0, ProcessStatus::OutputsModified),
            (0.0, ProcessStatus::OutputsModified),
            (0.0, silence),
        ]
        .into_iter()
        .enumerate()
        {
            let (left, right) = ([value; FRAMES], [value * 0.5; FRAMES]);
            let (mut expected_left, mut expected_right) = (left, right);
            reference.process_planar(&mut [&mut expected_left, &mut expected_right], []);
            let (status, actual_left, actual_right) = rig.process(&mut processor, &left, &right);
            assert_eq!(
                actual_left.map(f32::to_bits),
                expected_left.map(f32::to_bits),
                "left block {block}"
            );
            assert_eq!(
                actual_right.map(f32::to_bits),
                expected_right.map(f32::to_bits),
                "right block {block}"
            );
            assert_eq!(status, expected_status, "status block {block}");
            sounding.extend(
                (0..FRAMES)
                    .filter(|&frame| actual_left[frame] != 0.0)
                    .map(|frame| block * FRAMES + frame),
            );
        }
        assert_eq!(sounding, (24..24 + FRAMES).collect::<Vec<_>>());
    }

    #[kithara::test]
    fn a_restart_takes_nothing_from_a_region_holding_exactly_the_reserve() {
        /// 0.25 ms at the highest rate, 96 kHz, trails by 24 frames: one f32 gain target each,
        /// and each delayed plane holds those frames and one 256-frame chunk. Every rate trails
        /// by less than the three blocks compared after a restart, so a restart that kept
        /// delayed audio would sound it.
        const RESERVE: usize = (24 + 2 * (24 + 256)) * size_of::<f32>();
        let max_rate = rate(96_000);
        let config = lookahead(0.25);
        let region = pools_with_budget(RESERVE);
        let mut processor = LimiterProcessor::new(
            rate(48_000),
            max_rate,
            config,
            true,
            &region,
            Script::default(),
        )
        .unwrap();
        let mut rig = Rig::new(rate(48_000));
        let (status, ..) = rig.process(&mut processor, &[4.0; FRAMES], &[2.0; FRAMES]);
        assert_eq!(status, ProcessStatus::OutputsModified);
        for restart in [48_000, 96_000, 44_100] {
            rig.restart(&mut processor, rate(restart));
            assert_runs_as_fresh(
                &mut rig,
                &mut processor,
                rate(restart),
                max_rate,
                config,
                &[(4.0, 2.0), (0.0, 0.0), (0.25, 0.125)],
            );
        }
        assert_eq!(rig.errors(), Vec::<String>::new());
    }

    #[kithara::test]
    fn a_stream_past_the_prepared_lookahead_is_silent_until_one_fits() {
        // 0.25 ms trails by 12 frames at 48 kHz and 11 at 44.1 kHz, less than a block.
        let prepared = rate(48_000);
        let config = lookahead(0.25);
        let mut processor = LimiterProcessor::new(
            prepared,
            prepared,
            config,
            true,
            &pools(),
            Script::default(),
        )
        .unwrap();
        let mut rig = Rig::new(prepared);
        for above in [96_000, 192_000] {
            rig.restart(&mut processor, rate(above));
            let (status, ..) = rig.process(&mut processor, &[0.5; FRAMES], &[0.25; FRAMES]);
            assert_eq!(status, ProcessStatus::ClearAllOutputs, "{above} Hz");
        }
        let errors = rig.errors();
        assert_eq!(
            errors.len(),
            1,
            "one line while the output stays silent: {errors:?}"
        );
        assert!(errors[0].contains("96000 Hz"), "{errors:?}");
        let fits = rate(44_100);
        rig.restart(&mut processor, fits);
        assert_runs_as_fresh(
            &mut rig,
            &mut processor,
            fits,
            prepared,
            config,
            &[(4.0, 2.0), (0.25, 0.125)],
        );
        assert_eq!(rig.errors(), Vec::<String>::new());
    }

    /// A session handing the node the same controls every block and keeping
    /// every report.
    #[derive(Clone, Debug, Default)]
    struct Script {
        controls: Vec<LimiterControls>,
        reports: Vec<LowestGain>,
    }

    impl LimiterSession for Script {
        fn controls(
            &self,
            _store: &ProcStore,
            _frames: usize,
        ) -> impl Iterator<Item = LimiterControls> + Clone {
            self.controls.iter().copied()
        }

        fn report(&mut self, gain: LowestGain) {
            self.reports.push(gain);
        }
    }

    #[kithara::test(native)]
    fn limiter_control_the_node_applies_each_control_from_its_frame_and_reports_each_block() {
        let rate = rate(48_000);
        let config = LimiterConfig::default();
        let (high, low) = (Ceiling::DEFAULT, Ceiling::try_from(0.5).unwrap());
        let at = |from, ceiling, enabled| LimiterControls {
            from,
            ceiling,
            enabled,
        };
        let mut processor =
            LimiterProcessor::new(rate, rate, config, true, &pools(), Script::default()).unwrap();
        let mut expected = PeakLimiter::new(rate, rate, STEREO, config, &pools()).unwrap();
        let mut rig = Rig::new(rate);
        let (left, right) = ([2.0; FRAMES], [-1.5; FRAMES]);
        for (block, controls) in [
            vec![at(0, high, true), at(5, low, true)],
            vec![],
            vec![at(0, low, false)],
            vec![at(0, low, false), at(3, high, true)],
        ]
        .into_iter()
        .enumerate()
        {
            processor.session.controls.clone_from(&controls);
            let (_, actual_left, actual_right) = rig.process(&mut processor, &left, &right);
            let (mut expected_left, mut expected_right) = (left, right);
            expected.process_planar(&mut [&mut expected_left, &mut expected_right], controls);
            assert_eq!(
                actual_left.map(f32::to_bits),
                expected_left.map(f32::to_bits),
                "left block {block}"
            );
            assert_eq!(
                actual_right.map(f32::to_bits),
                expected_right.map(f32::to_bits),
                "right block {block}"
            );
            assert_eq!(
                processor.session.reports.last().copied(),
                Some(expected.take_lowest_gain()),
                "report of block {block}"
            );
        }
        assert_eq!(
            processor.session.reports.len(),
            5,
            "one report when built and one per block"
        );
    }

    #[kithara::test(native)]
    fn limiter_control_a_restart_publishes_switch_off_before_the_next_block() {
        let rate = rate(48_000);
        let mut processor = LimiterProcessor::new(
            rate,
            rate,
            LimiterConfig::default(),
            true,
            &pools(),
            Script::default(),
        )
        .unwrap();
        let mut rig = Rig::new(rate);
        let (left, right) = ([2.0; FRAMES], [-1.5; FRAMES]);
        rig.process(&mut processor, &left, &right);
        processor.session.controls.push(LimiterControls {
            from: 0,
            ceiling: Ceiling::DEFAULT,
            enabled: false,
        });
        // One 16-frame block leaves the 5 ms switch-off transition in progress.
        rig.process(&mut processor, &left, &right);
        assert!(matches!(
            processor.session.reports.last(),
            Some(LowestGain::Continued(gain)) if *gain < 1.0
        ));

        rig.restart(&mut processor, rate);

        assert_eq!(processor.session.reports.len(), 4);
        assert_eq!(
            processor.session.reports.last().copied(),
            Some(LowestGain::Restarted(1.0)),
            "the cleared interval is published before any further audio block"
        );
        assert_eq!(rig.errors(), Vec::<String>::new());
    }

    #[kithara::test(native)]
    fn limiter_control_controls_set_while_silent_hold_from_the_next_stream_that_fits() {
        // 0.25 ms trails by 12 frames at the prepared 48 kHz and by 24 at 96 kHz.
        let prepared = rate(48_000);
        let trail = LookaheadMs::try_from(0.25).unwrap();
        let (left, right) = ([2.0; FRAMES], [-1.5; FRAMES]);
        for (ceiling, enabled) in [
            (Ceiling::try_from(0.5).unwrap(), true),
            (Ceiling::DEFAULT, false),
        ] {
            let controls = vec![LimiterControls {
                from: 0,
                ceiling,
                enabled,
            }];
            let config = LimiterConfig::builder().lookahead_ms(trail).build();
            let mut processor = LimiterProcessor::new(
                prepared,
                prepared,
                config,
                true,
                &pools(),
                Script::default(),
            )
            .unwrap();
            let mut rig = Rig::new(prepared);
            rig.process(&mut processor, &left, &right);
            rig.restart(&mut processor, rate(96_000));
            processor.session.controls.clone_from(&controls);
            let (status, ..) = rig.process(&mut processor, &left, &right);
            assert_eq!(status, ProcessStatus::ClearAllOutputs);
            rig.restart(&mut processor, prepared);

            let config = LimiterConfig::builder()
                .ceiling(ceiling)
                .lookahead_ms(trail)
                .build();
            let mut expected =
                PeakLimiter::new(prepared, prepared, STEREO, config, &pools()).unwrap();
            expected.set_enabled(enabled);
            expected.reset();
            assert_eq!(
                processor.session.reports.last().copied(),
                Some(expected.take_lowest_gain()),
                "the restart reports as a limiter built at {ceiling:?}, on {enabled}"
            );
            for block in 0..2 {
                let (_, actual_left, actual_right) = rig.process(&mut processor, &left, &right);
                let (mut expected_left, mut expected_right) = (left, right);
                expected.process_planar(
                    &mut [&mut expected_left, &mut expected_right],
                    controls.iter().copied(),
                );
                assert_eq!(
                    actual_left.map(f32::to_bits),
                    expected_left.map(f32::to_bits),
                    "left block {block} at {ceiling:?}, on {enabled}"
                );
                assert_eq!(
                    actual_right.map(f32::to_bits),
                    expected_right.map(f32::to_bits),
                    "right block {block} at {ceiling:?}, on {enabled}"
                );
            }
        }
    }

    #[kithara::test(native)]
    fn limiter_control_a_node_built_off_reports_no_reduction_and_passes_its_first_block_at_unity() {
        let rate = rate(48_000);
        let mut processor = LimiterProcessor::new(
            rate,
            rate,
            LimiterConfig::default(),
            false,
            &pools(),
            Script::default(),
        )
        .unwrap();
        assert_eq!(
            processor.session.reports,
            [LowestGain::Restarted(1.0)],
            "a node built off ends the interval before its first block"
        );
        let mut rig = Rig::new(rate);
        let (left, right) = ([2.0; FRAMES], [-1.5; FRAMES]);
        let (_, actual_left, actual_right) = rig.process(&mut processor, &left, &right);
        assert_eq!(actual_left.map(f32::to_bits), left.map(f32::to_bits));
        assert_eq!(actual_right.map(f32::to_bits), right.map(f32::to_bits));
        assert_eq!(
            processor.session.reports.last().copied(),
            Some(LowestGain::Restarted(1.0)),
            "off reports no reduction"
        );
    }
}
