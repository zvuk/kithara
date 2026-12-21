use bungee_sys::Request;
use kithara_bufpool::HasPool;
use kithara_signal::PlanarBuffer;
use num_traits::ToPrimitive;

use super::{
    buffer::{InputBuffer, planar_buffer},
    ffi::NativeStretcher,
    output::OutputCursor,
};
use crate::{ElasticConfig, ElasticError, ElasticRateEnvelope};

#[derive(fieldwork::Fieldwork)]
#[fieldwork(opt_in)]
pub(super) struct StreamCore {
    pub(super) rate_envelope: ElasticRateEnvelope,
    pub(super) input: InputBuffer,
    pub(super) native: NativeStretcher,
    pub(super) anchor: Option<f64>,
    pub(super) output_cursor: Option<OutputCursor>,
    pub(super) output: PlanarBuffer,
    pub(super) request: Request,
    pub(super) cue_grain_pending: bool,
    pub(super) request_pending: bool,
    pub(super) unprimed_started: bool,
    pub(super) grain_output_position: f64,
    pub(super) grain_pitch: f64,
    pub(super) samples_needed: f64,
    pub(super) audible_output_end: u64,
    pub(super) audible_source_end: u64,
    pub(super) source_latency_frames: usize,
    #[field(get, copy, vis = "pub(super)")]
    max_input_frames: usize,
}

impl StreamCore {
    pub(super) const PIPELINE_GRAINS: usize = 4;
    pub(super) const TERMINAL_GRAIN_LIMIT: usize = 64;

    pub(super) fn new<S>(
        config: &ElasticConfig<S>,
        max_source_frames: usize,
    ) -> Result<Self, ElasticError>
    where
        S: HasPool<f32>,
    {
        let native = NativeStretcher::new(
            config.sample_rate(),
            config.channels(),
            *config.backends().bungee(),
        )?;
        let max_input_frames = native.max_input_frames()?;
        let source_latency_frames = max_input_frames / 2;
        Ok(Self {
            anchor: None,
            audible_source_end: 0,
            audible_output_end: 0,
            grain_output_position: 0.0,
            grain_pitch: 1.0,
            cue_grain_pending: false,
            input: InputBuffer::new(config, max_input_frames, max_source_frames)?,
            max_input_frames,
            native,
            output: planar_buffer(config, max_input_frames)?,
            output_cursor: None,
            request: Request {
                position: f64::NAN,
                speed: 1.0,
                pitch: 1.0,
                reset: 0,
            },
            request_pending: false,
            rate_envelope: config.rate_envelope(),
            samples_needed: 0.0,
            source_latency_frames,
            unprimed_started: false,
        })
    }

    pub(super) fn prepare_input_capacity(&mut self, capacity: usize) -> Result<(), ElasticError> {
        self.input.prepare_source_capacity(capacity)
    }

    pub(super) const fn set_source_latency_frames(
        &mut self,
        frames: usize,
    ) -> Result<(), ElasticError> {
        if frames == 0 || frames > self.max_input_frames / 2 {
            return Err(ElasticError::EnginePreparation(
                "Bungee reported an invalid source latency",
            ));
        }
        self.source_latency_frames = frames;
        Ok(())
    }

    pub(super) fn source_latency_frames(&self) -> Result<usize, ElasticError> {
        let (history, lookahead) = self.input.requested_window(self.request.position)?;
        if history > 0 && history == lookahead {
            return Ok(history);
        }
        Err(ElasticError::EnginePreparation(
            "Bungee reported an unsupported asymmetric input window",
        ))
    }

    /// Source frames the native stretcher advances between adjacent grains at
    /// unity speed and pitch.
    pub(super) fn unit_hop_frames(&mut self) -> Result<usize, ElasticError> {
        let mut request = Request {
            position: 0.0,
            speed: 1.0,
            pitch: 1.0,
            reset: 0,
        };
        self.native.next(&mut request);
        request
            .position
            .ceil()
            .to_usize()
            .filter(|frames| *frames > 0)
            .ok_or(ElasticError::EnginePreparation(
                "Bungee reported an invalid grain hop",
            ))
    }
}

#[cfg(test)]
mod tests {
    use kithara_test_fixtures::stretch_fixtures::{StretchPcm, stretch_pcm};
    use kithara_test_utils::kithara;

    use super::*;
    use crate::{ElasticRequest, consts, test_pools::pools};

    fn signal(pcm: &StretchPcm, frames: usize, offset: usize) -> Vec<f32> {
        pcm.bungee[offset * consts::CHANNELS..(offset + frames) * consts::CHANNELS].to_vec()
    }

    fn prepared_core() -> StreamCore {
        let config = ElasticConfig::builder()
            .pools(pools())
            .sample_rate(consts::SAMPLE_RATE)
            .channels(consts::CHANNELS)
            .max_source_frames(consts::CONTEXT_FRAMES)
            .max_output_frames(consts::CONTEXT_FRAMES)
            .build()
            .expect("the fixture shape is valid");
        let mut core = StreamCore::new(&config, consts::CONTEXT_FRAMES)
            .expect("the anchored fixture core prepares");
        core.prepare_input_capacity(consts::CONTEXT_FRAMES * 4)
            .expect("the fixture reserves its complete prime context");
        core
    }

    fn anchored_core(stretch_pcm: &StretchPcm) -> StreamCore {
        let mut core = prepared_core();
        let _ = prime_fixture(&mut core, stretch_pcm);
        core
    }

    fn prime_fixture(core: &mut StreamCore, stretch_pcm: &StretchPcm) -> Vec<f32> {
        let history = signal(stretch_pcm, consts::CONTEXT_FRAMES, 0);
        let lookahead = signal(stretch_pcm, consts::CONTEXT_FRAMES, consts::CONTEXT_FRAMES);
        let warm_source = signal(
            stretch_pcm,
            consts::CONTEXT_FRAMES,
            consts::CONTEXT_FRAMES * 2,
        );
        let mut discarded = vec![0.0; consts::CONTEXT_FRAMES * consts::CHANNELS];
        core.prime(
            &history,
            &lookahead,
            ElasticRequest::new(consts::CONTEXT_FRAMES, consts::CONTEXT_FRAMES)
                .expect("the warmup request is valid"),
            &warm_source,
            1.0,
            &mut discarded,
        )
        .expect("the fixture primes at the cue");
        discarded
    }

    #[kithara::test]
    #[case::buffered_output(false)]
    #[case::pending_request(true)]
    fn reprime_replaces_old_custody_with_exact_fresh_pcm(
        #[case] pending: bool,
        stretch_pcm: &'static StretchPcm,
    ) {
        let mut reference = prepared_core();
        let mut reused = anchored_core(stretch_pcm);
        reused.schedule_anchored(true).expect("old cue grain");
        if pending {
            reused.native.next(&mut reused.request);
            reused
                .input
                .set_requested(reused.native.specify(&reused.request));
            reused.request_pending = true;
        }
        let expected = prime_fixture(&mut reference, stretch_pcm);
        let actual = prime_fixture(&mut reused, stretch_pcm);
        assert_eq!(actual.len(), expected.len(), "discarded sample count");
        assert_eq!(
            actual.iter().zip(&expected).position(|(a, b)| a != b),
            None,
            "reprime replaces discarded PCM exactly",
        );
        let source = signal(stretch_pcm, 385, consts::CONTEXT_FRAMES * 3);
        let request = ElasticRequest::new(385, 257).expect("post-prime request");
        let mut expected = vec![0.0; 257 * consts::CHANNELS];
        let mut actual = vec![0.0; expected.len()];
        reference
            .render(Some(&source), request, 1.25, Some(&mut expected))
            .expect("fresh output");
        reused
            .render(Some(&source), request, 1.25, Some(&mut actual))
            .expect("reprimed output");
        assert_eq!(actual.len(), expected.len(), "audible sample count");
        assert_eq!(
            actual.iter().zip(&expected).position(|(a, b)| a != b),
            None,
            "reprime replaces audible PCM exactly",
        );
    }

    fn terminal_pcm(core: &mut StreamCore, capacity: usize) -> Vec<f32> {
        let mut pcm = Vec::new();
        let mut output = vec![f32::NAN; capacity * consts::CHANNELS];
        for _ in 0..core.max_input_frames() * StreamCore::PIPELINE_GRAINS {
            let drain = core
                .terminal_tail(&mut output, capacity)
                .expect("the terminal tail drains within the native bound");
            let samples = &output[..drain.frames() * consts::CHANNELS];
            assert!(samples.iter().all(|sample| sample.is_finite()));
            pcm.extend_from_slice(samples);
            if drain.complete() {
                assert!(core.output_cursor.is_none());
                assert!(core.native.is_flushed());
                return pcm;
            }
        }
        panic!("the terminal tail did not complete");
    }

    #[kithara::test]
    fn synthesis_replaces_consumed_custody_and_clear_removes_it(stretch_pcm: &'static StretchPcm) {
        let mut core = anchored_core(stretch_pcm);
        assert!(core.output_cursor.is_none());
        core.schedule_anchored(true)
            .expect("the cue grain synthesises");
        assert!(
            core.consume(usize::MAX, None, 0)
                .expect("the cue chunk consumes")
                > 0
        );
        assert!(
            !core
                .output_cursor
                .as_ref()
                .expect("the cue cursor exists")
                .has_remaining()
        );

        core.schedule_anchored(true)
            .expect("the adjacent grain synthesises");
        assert!(
            core.consume(usize::MAX, None, 0)
                .expect("the new chunk starts unconsumed")
                > 0
        );
        core.clear();
        assert!(core.output_cursor.is_none());
        assert_eq!(core.output_position(), None);
        assert_eq!(core.consume(1, None, 0), Ok(0));
    }

    #[kithara::test]
    #[case::single_frame(1)]
    #[case::odd_partition(257)]
    fn terminal_tail_partitions_preserve_exact_pcm_after_control_changes(
        #[case] capacity: usize,
        stretch_pcm: &'static StretchPcm,
    ) {
        let mut whole = anchored_core(stretch_pcm);
        let mut partitioned = anchored_core(stretch_pcm);
        let mut source_position = consts::CONTEXT_FRAMES * 3;
        for (source_frames, output_frames, pitch) in
            [(64, 64, 1.0), (385, 257, 1.25), (256, 512, 0.85)]
        {
            let source = signal(stretch_pcm, source_frames, source_position);
            let request = ElasticRequest::new(source_frames, output_frames)
                .expect("the control-change request is valid");
            let mut reference = vec![0.0; output_frames * consts::CHANNELS];
            let mut candidate = vec![0.0; reference.len()];
            whole
                .render(Some(&source), request, pitch, Some(&mut reference))
                .expect("the reference renders");
            partitioned
                .render(Some(&source), request, pitch, Some(&mut candidate))
                .expect("the partitioned stream renders");
            assert_eq!(candidate, reference);
            source_position += source_frames;
        }
        let expected = terminal_pcm(&mut whole, consts::CONTEXT_FRAMES);
        let actual = terminal_pcm(&mut partitioned, capacity);
        assert!(!expected.is_empty());
        assert_eq!(actual, expected);
    }

    #[kithara::test]
    fn render_call_does_not_prefetch_a_grain_with_stale_controls(stretch_pcm: &'static StretchPcm) {
        const FRAMES: usize = 8192;

        let config = ElasticConfig::builder()
            .pools(pools())
            .sample_rate(48_000)
            .channels(2)
            .max_source_frames(FRAMES)
            .max_output_frames(FRAMES)
            .build()
            .expect("the fixture shape is valid");
        let mut core = StreamCore::new(&config, FRAMES).expect("the fixture core prepares");
        let request = ElasticRequest::new(FRAMES, FRAMES).expect("unity request");
        let source = stretch_pcm.silence[..FRAMES * config.channels()].to_vec();
        let mut output = vec![0.0; source.len()];

        core.render(Some(&source), request, 1.0, Some(&mut output))
            .expect("the first quantum renders");

        assert!(
            !core.request_pending,
            "no grain may remain specified with controls from a previous render call"
        );
    }

    #[kithara::test]
    fn adjacent_unprimed_rate_extremes_do_not_reset_native_continuity(
        stretch_pcm: &'static StretchPcm,
    ) {
        const FAST_OUTPUT_FRAMES: usize = 2048;
        const FAST_SOURCE_FRAMES: usize = 8192;
        const SLOW_OUTPUT_FRAMES: usize = 8000;
        const SLOW_SOURCE_FRAMES: usize = 400;

        let config = ElasticConfig::builder()
            .pools(pools())
            .sample_rate(consts::SAMPLE_RATE)
            .channels(consts::CHANNELS)
            .max_source_frames(consts::CONTEXT_FRAMES)
            .max_output_frames(consts::CONTEXT_FRAMES)
            .build()
            .expect("the fixture shape is valid");
        let mut core =
            StreamCore::new(&config, consts::CONTEXT_FRAMES).expect("the fixture core prepares");
        let probe = ElasticRequest::new(consts::CONTEXT_FRAMES, consts::CONTEXT_FRAMES)
            .expect("the latency probe request is valid");
        for _ in 0..StreamCore::PIPELINE_GRAINS {
            core.probe_silence(probe)
                .expect("the latency probe renders");
        }
        let source_latency = core
            .source_latency_frames()
            .expect("the native source window is measurable");
        core.set_source_latency_frames(source_latency)
            .expect("the measured source latency is valid");
        core.discard().expect("the latency probe clears");
        let slow = ElasticRequest::new(SLOW_SOURCE_FRAMES, SLOW_OUTPUT_FRAMES)
            .expect("the slow request is valid");
        let slow_source = signal(stretch_pcm, SLOW_SOURCE_FRAMES, 0);
        let mut slow_output = vec![0.0; SLOW_OUTPUT_FRAMES * consts::CHANNELS];
        core.render(Some(&slow_source), slow, 1.0, Some(&mut slow_output))
            .expect("the slow request renders");
        let slow_position = core.request.position;

        let fast = ElasticRequest::new(FAST_SOURCE_FRAMES, FAST_OUTPUT_FRAMES)
            .expect("the fast request is valid");
        let fast_source = signal(stretch_pcm, FAST_SOURCE_FRAMES, SLOW_SOURCE_FRAMES);
        let mut fast_output = vec![0.0; FAST_OUTPUT_FRAMES * consts::CHANNELS];
        core.render(Some(&fast_source), fast, 1.0, Some(&mut fast_output))
            .expect("the adjacent fast request renders");

        assert_eq!(core.request.reset, 0);
        assert!(core.request.position > slow_position);
        assert!(fast_output.iter().all(|sample| sample.is_finite()));
    }

    #[kithara::test]
    fn adjacent_control_changes_keep_the_original_anchor_and_native_history(
        stretch_pcm: &'static StretchPcm,
    ) {
        const QUANTUM: usize = 64;
        const TRANSITIONS: usize = 32;

        let mut core = anchored_core(stretch_pcm);
        let mut source_position = consts::CONTEXT_FRAMES * 3;
        let mut previous: Option<[f32; consts::CHANNELS]> = None;
        for transition in 0..TRANSITIONS {
            let fast = transition.is_multiple_of(2);
            let source_frames = if fast { QUANTUM * 2 } else { QUANTUM };
            let pitch = if fast { 1.5 } else { 1.0 };
            let source = signal(stretch_pcm, source_frames, source_position);
            let mut output = vec![f32::NAN; QUANTUM * consts::CHANNELS];
            core.render(
                Some(&source),
                ElasticRequest::new(source_frames, QUANTUM)
                    .expect("the alternating request is non-empty"),
                pitch,
                Some(&mut output),
            )
            .expect("the adjacent control quantum renders");

            assert_eq!(core.anchor, Some(0.0));
            assert_eq!(core.request.reset, 0);
            assert!(!core.native.is_flushed());
            assert!(output.iter().all(|sample| sample.is_finite()));
            if let Some(previous) = previous {
                for channel in 0..consts::CHANNELS {
                    let after = output[channel];
                    assert!(
                        (after - previous[channel]).abs() <= 0.1,
                        "transition {transition} must preserve phase continuity on channel {channel}"
                    );
                }
            }
            previous = Some([
                output[(QUANTUM - 1) * consts::CHANNELS],
                output[QUANTUM * consts::CHANNELS - 1],
            ]);
            source_position += source_frames;
        }
    }

    #[kithara::test]
    fn recovery_closes_an_open_grain_and_remains_reusable(stretch_pcm: &'static StretchPcm) {
        const QUANTUM: usize = 64;

        let mut core = anchored_core(stretch_pcm);
        let source = signal(stretch_pcm, QUANTUM, consts::CONTEXT_FRAMES * 3);
        core.input
            .append(Some(&source), QUANTUM)
            .expect("the grain source fits");
        core.input.set_requested(core.native.specify(&core.request));
        core.request_pending = true;

        core.recover().expect("an open grain recovers");

        assert!(!core.request_pending);
        assert_eq!(core.samples_needed, 0.0);
        assert!(core.output_cursor.is_none());
        let recovery_source = signal(
            stretch_pcm,
            consts::CONTEXT_FRAMES,
            consts::CONTEXT_FRAMES * 3 + QUANTUM,
        );
        let mut recovery_output = vec![0.0; consts::CONTEXT_FRAMES * consts::CHANNELS];
        core.render(
            Some(&recovery_source),
            ElasticRequest::new(consts::CONTEXT_FRAMES, consts::CONTEXT_FRAMES)
                .expect("the recovery request is valid"),
            1.0,
            Some(&mut recovery_output),
        )
        .expect("the recovered stream accepts a new request");
    }

    #[kithara::test]
    #[case::even_quantum(64)]
    #[case::odd_quantum(257)]
    fn anchored_half_rate_keeps_every_quantized_request_in_its_phase(
        #[case] quantum: usize,
        stretch_pcm: &'static StretchPcm,
    ) {
        use num_traits::ToPrimitive;

        const OUTPUT_FRAMES: usize = 64 * 257 * 8;
        let mut core = anchored_core(stretch_pcm);
        let mut produced = 0usize;
        let mut admitted = 0usize;
        let mut output = vec![f32::NAN; quantum * consts::CHANNELS];
        while produced < OUTPUT_FRAMES {
            let next = produced + quantum;
            let source_frames = next / 2 - produced / 2;
            let source = &stretch_pcm.bungee[..source_frames * consts::CHANNELS];
            core.render(
                Some(source),
                ElasticRequest::new(source_frames, quantum).expect("quantized half-rate request"),
                1.0,
                Some(&mut output),
            )
            .expect("the anchored source renders each exact request");
            produced = next;
            admitted += source_frames;
            assert!(output.iter().all(|sample| sample.is_finite()));
        }
        assert_eq!(admitted, OUTPUT_FRAMES / 2);
        assert_eq!(
            core.audible_source_end,
            u64::try_from(admitted).expect("source count")
        );
        assert_eq!(
            core.audible_output_end,
            u64::try_from(produced).expect("output count")
        );
        let expected = core.grain_output_position * 0.5;
        let phase_error = (core.request.position - expected).abs();
        let quantization_bound = core.max_input_frames().to_f64().expect("native window")
            / quantum.to_f64().expect("quantum")
            + 1.0;
        assert!(
            phase_error <= quantization_bound,
            "native phase accumulated callback rounding: error={phase_error}, bound={quantization_bound}, quantum={quantum}"
        );
    }
}
