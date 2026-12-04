use kithara_dsp::interleave_into;
use num_traits::ToPrimitive;

use super::{buffer::signal_error, stream::StreamCore};
use crate::{ElasticError, ElasticRequest};

#[derive(Clone, Copy)]
enum PumpMode {
    Anchored {
        anchor: f64,
    },
    Unprimed {
        input: f64,
        output_count: f64,
        input_end: i32,
    },
}

impl PumpMode {
    const fn bound_error(self) -> &'static str {
        match self {
            Self::Anchored { .. } => "Bungee anchored render exceeded its fixed iteration bound",
            Self::Unprimed { .. } => "Bungee render exceeded its fixed iteration bound",
        }
    }

    fn discard_step(self, core: &mut StreamCore) -> Result<bool, ElasticError> {
        let Self::Anchored { anchor } = self else {
            return Ok(false);
        };
        let output_consumed = core.output_consumed;
        core.discard_before(anchor)?;
        Ok(core.output_consumed > output_consumed)
    }

    fn schedule_step(
        self,
        core: &mut StreamCore,
        remaining: usize,
        end_of_input: bool,
    ) -> Result<(), ElasticError> {
        match self {
            Self::Anchored { .. } => core.schedule_anchored(end_of_input),
            Self::Unprimed {
                input,
                output_count,
                input_end,
            } => {
                let position = core.position(input_end, input, output_count, remaining)?;
                core.schedule_unprimed(position)?;
                core.input.set_requested(core.native.specify(&core.request));
                core.request_pending = true;
                core.synthesise(true, end_of_input)
            }
        }
    }

    const fn stall_error(self) -> &'static str {
        match self {
            Self::Anchored { .. } => "Bungee anchored output stopped advancing",
            Self::Unprimed { .. } => "Bungee output stopped advancing",
        }
    }
}

impl StreamCore {
    fn begin_request(
        &mut self,
        request: ElasticRequest,
        pitch: f64,
    ) -> Result<(PumpMode, usize), ElasticError> {
        let input = request
            .source_frames()
            .to_f64()
            .ok_or(ElasticError::SampleCountOverflow)?;
        let output_count = request
            .output_frames()
            .to_f64()
            .ok_or(ElasticError::SampleCountOverflow)?;
        let (audible_input, mode) = match self.anchor {
            Some(anchor) => {
                let audible_input = request
                    .output_source_frames()
                    .to_f64()
                    .ok_or(ElasticError::SampleCountOverflow)?;
                let source_frames = u64::try_from(request.output_source_frames())
                    .map_err(|_| ElasticError::SampleCountOverflow)?;
                let output_frames = u64::try_from(request.output_frames())
                    .map_err(|_| ElasticError::SampleCountOverflow)?;
                self.audible_source_end = self
                    .audible_source_end
                    .checked_add(source_frames)
                    .ok_or(ElasticError::SampleCountOverflow)?;
                self.audible_output_end = self
                    .audible_output_end
                    .checked_add(output_frames)
                    .ok_or(ElasticError::SampleCountOverflow)?;
                (audible_input, PumpMode::Anchored { anchor })
            }
            None => (
                input,
                PumpMode::Unprimed {
                    input,
                    output_count,
                    input_end: self.input.end(),
                },
            ),
        };
        let rate = audible_input / output_count;
        self.request.speed = rate;
        self.request.pitch = pitch;
        self.samples_needed += output_count;
        let target = self
            .samples_needed
            .round()
            .to_usize()
            .ok_or(ElasticError::SampleCountOverflow)?;
        Ok((mode, target))
    }

    pub(super) fn consume(
        &mut self,
        wanted: usize,
        output: Option<&mut [f32]>,
        output_frame: usize,
    ) -> Result<usize, ElasticError> {
        let Some(chunk) = self.output_chunk.as_ref().filter(|chunk| chunk.valid) else {
            return Ok(0);
        };
        let frames = wanted.min(chunk.frames.saturating_sub(self.output_consumed));
        if let Some(output) = output {
            let channels = usize::from(self.output.spec().channels);
            let destination_begin = output_frame
                .checked_mul(channels)
                .ok_or(ElasticError::SampleCountOverflow)?;
            let destination_end = frames
                .checked_mul(channels)
                .and_then(|samples| destination_begin.checked_add(samples))
                .ok_or(ElasticError::SampleCountOverflow)?;
            let actual = output.len();
            let destination = output.get_mut(destination_begin..destination_end).ok_or(
                ElasticError::OutputSampleCount {
                    actual,
                    expected: destination_end,
                },
            )?;
            interleave_into(
                self.output
                    .view()
                    .range(self.output_consumed..self.output_consumed + frames)
                    .map_err(signal_error)?,
                destination,
            )
            .map_err(signal_error)?;
        }
        self.output_consumed += frames;
        Ok(frames)
    }

    /// Output frames between the previous grain centre and the next one.
    ///
    /// Bungee resamples its output by the pitch and ramps that ratio linearly
    /// between adjacent grains, so the span is the next grain's `unit_hop`
    /// scaled by `2 * pitch / (previous_pitch + pitch)`.
    fn grain_output_hop(&self, unit_hop: f64) -> f64 {
        let pitch = self.request.pitch;
        unit_hop * 2.0 * pitch / (self.grain_pitch + pitch)
    }

    fn position(
        &self,
        input_end: i32,
        input_frames: f64,
        output_frames: f64,
        remaining_output_frames: usize,
    ) -> Result<f64, ElasticError> {
        let remaining_output_frames = remaining_output_frames
            .to_f64()
            .ok_or(ElasticError::SampleCountOverflow)?;
        let rate = input_frames / output_frames;
        let scheduling_offset = self.rate_aware_offset(rate)?;
        Ok(f64::from(input_end)
            - scheduling_offset
            - input_frames * remaining_output_frames / output_frames)
    }

    pub(super) fn probe_silence(&mut self, request: ElasticRequest) -> Result<(), ElasticError> {
        self.render_inner(None, request, 1.0, None, true)
    }

    fn rate_aware_offset(&self, rate: f64) -> Result<f64, ElasticError> {
        let native_center = (self.max_input_frames() / 2)
            .to_f64()
            .ok_or(ElasticError::SampleCountOverflow)?;
        let source_latency = self
            .source_latency_frames
            .to_f64()
            .ok_or(ElasticError::SampleCountOverflow)?;
        Ok(source_latency + rate * (native_center - source_latency))
    }

    pub(super) fn render(
        &mut self,
        source: Option<&[f32]>,
        request: ElasticRequest,
        pitch: f64,
        output: Option<&mut [f32]>,
    ) -> Result<(), ElasticError> {
        self.render_inner(source, request, pitch, output, false)
    }

    fn render_inner(
        &mut self,
        source: Option<&[f32]>,
        request: ElasticRequest,
        pitch: f64,
        output: Option<&mut [f32]>,
        end_of_input: bool,
    ) -> Result<(), ElasticError> {
        let result = (|| {
            self.input.append(source, request.source_frames())?;
            let (mode, target) = self.begin_request(request, pitch)?;
            self.render_pump(mode, target, output, end_of_input)
        })();
        if let Err(error) = result {
            self.recover()?;
            return Err(error);
        }
        Ok(())
    }

    fn render_pump(
        &mut self,
        mode: PumpMode,
        target: usize,
        mut output: Option<&mut [f32]>,
        end_of_input: bool,
    ) -> Result<(), ElasticError> {
        let iteration_limit = target
            .checked_add(Self::PIPELINE_GRAINS + 1)
            .ok_or(ElasticError::SampleCountOverflow)?;
        let mut rendered = 0;
        let mut stalled = 0usize;
        for _ in 0..iteration_limit {
            let discarded = mode.discard_step(self)?;
            let consumed = self.consume(target - rendered, output.as_deref_mut(), rendered)?;
            rendered += consumed;
            if matches!(mode, PumpMode::Unprimed { .. }) {
                self.unprimed_started |= consumed > 0;
            }
            if rendered == target {
                self.samples_needed -=
                    rendered.to_f64().ok_or(ElasticError::SampleCountOverflow)?;
                return Ok(());
            }
            mode.schedule_step(self, target - rendered, end_of_input)?;
            let produced = self
                .output_chunk
                .as_ref()
                .is_some_and(|chunk| chunk.valid && chunk.frames > self.output_consumed);
            if discarded || consumed > 0 || produced {
                stalled = 0;
            } else {
                stalled += 1;
                if stalled > Self::PIPELINE_GRAINS {
                    return Err(ElasticError::EnginePreparation(mode.stall_error()));
                }
            }
        }
        Err(ElasticError::EnginePreparation(mode.bound_error()))
    }

    /// Anchors each grain to every audible source span, including calls served entirely from an
    /// already synthesised native output chunk.
    pub(super) fn schedule_anchored(&mut self, end_of_input: bool) -> Result<(), ElasticError> {
        if self.cue_grain_pending {
            self.cue_grain_pending = false;
        } else {
            let previous_position = self.request.position;
            let rate = self.request.speed;
            self.native.next(&mut self.request);
            let output_hop =
                self.grain_output_hop((self.request.position - previous_position) / rate);
            if !output_hop.is_finite() || output_hop <= 0.0 {
                return Err(ElasticError::EnginePreparation(
                    "Bungee reported an invalid anchored grain hop",
                ));
            }
            self.grain_output_position += output_hop;
            let source_end = self
                .audible_source_end
                .to_f64()
                .ok_or(ElasticError::SampleCountOverflow)?;
            let output_end = self
                .audible_output_end
                .to_f64()
                .ok_or(ElasticError::SampleCountOverflow)?;
            let desired_position =
                (self.grain_output_position - output_end).mul_add(rate, source_end);
            let minimum_position =
                previous_position + output_hop * self.rate_envelope.min_source_frames_per_output();
            let maximum_position =
                previous_position + output_hop * self.rate_envelope.max_source_frames_per_output();
            self.request.position = desired_position.clamp(minimum_position, maximum_position);
            self.request.reset = 0;
        }
        self.grain_pitch = self.request.pitch;
        self.input.set_requested(self.native.specify(&self.request));
        self.request_pending = true;
        self.synthesise(true, end_of_input)
    }

    fn schedule_unprimed(&mut self, desired_position: f64) -> Result<(), ElasticError> {
        if !self.unprimed_started {
            self.request.reset = u8::from(
                !self.request.position.is_finite() || desired_position <= self.request.position,
            );
            self.request.position = desired_position;
            return Ok(());
        }

        let previous_position = self.request.position;
        let requested_rate = self.request.speed;
        self.native.next(&mut self.request);
        let unit_hop = (self.request.position - previous_position) / requested_rate;
        if !previous_position.is_finite() || !unit_hop.is_finite() || unit_hop <= 0.0 {
            return Err(ElasticError::EnginePreparation(
                "Bungee reported an invalid running grain hop",
            ));
        }
        let minimum_position =
            previous_position + unit_hop * self.rate_envelope.min_source_frames_per_output();
        let maximum_position =
            previous_position + unit_hop * self.rate_envelope.max_source_frames_per_output();
        self.request.position = desired_position.clamp(minimum_position, maximum_position);
        self.request.reset = 0;
        Ok(())
    }

    pub(super) fn synthesise(
        &mut self,
        valid: bool,
        end_of_input: bool,
    ) -> Result<(), ElasticError> {
        if !self.request_pending {
            return Err(ElasticError::EnginePreparation(
                "Bungee synthesis has no specified input grain",
            ));
        }
        self.input.analyse(&mut self.native, valid, end_of_input)?;
        self.request_pending = false;
        let output_stride = self.output.stride().get();
        self.output_chunk = Some(
            self.native
                .synthesise(self.output.as_samples_mut(), output_stride)?,
        );
        self.output_consumed = 0;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use kithara_test_fixtures::stretch_fixtures::{StretchPcm, stretch_pcm};
    use kithara_test_utils::kithara;

    use super::*;
    use crate::{ElasticConfig, ElasticRequest, consts, test_pools::pools};

    fn anchored_core(stretch_pcm: &StretchPcm) -> StreamCore {
        let mut core = unprimed_core();
        core.prepare_input_capacity(consts::CONTEXT_FRAMES * 4)
            .expect("the fixture reserves its complete prime context");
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
        core
    }

    fn drain_to_end(core: &mut StreamCore) -> usize {
        const CHUNK: usize = 128;
        let mut total_tail = 0usize;
        let mut buf = vec![0.0; CHUNK * consts::CHANNELS];
        loop {
            let drain = core
                .terminal_tail(&mut buf, CHUNK)
                .expect("terminal drain finishes cleanly");
            assert!(
                buf[..drain.frames() * consts::CHANNELS]
                    .iter()
                    .all(|sample| sample.is_finite()),
                "terminal tail samples must be finite"
            );
            total_tail += drain.frames();
            if drain.complete() {
                assert!(core.native.is_flushed());
                return total_tail;
            }
        }
    }

    fn signal(pcm: &StretchPcm, frames: usize, offset: usize) -> Vec<f32> {
        pcm.bungee[offset * consts::CHANNELS..(offset + frames) * consts::CHANNELS].to_vec()
    }

    fn unprimed_core() -> StreamCore {
        let config = ElasticConfig::builder()
            .pools(pools())
            .sample_rate(consts::SAMPLE_RATE)
            .channels(consts::CHANNELS)
            .max_source_frames(consts::CONTEXT_FRAMES)
            .max_output_frames(consts::CONTEXT_FRAMES)
            .build()
            .expect("the fixture shape is valid");
        StreamCore::new(&config, consts::CONTEXT_FRAMES).expect("the unprimed core prepares")
    }

    #[kithara::test]
    fn anchored_discard_advances_without_stalling_until_iteration_bound(
        stretch_pcm: &'static StretchPcm,
    ) {
        const EXTRA_FRAMES: usize = consts::CONTEXT_FRAMES * 2;
        const REQUEST_FRAMES: usize = 16;

        let mut core = anchored_core(stretch_pcm);
        core.prepare_input_capacity(consts::CONTEXT_FRAMES * 6)
            .expect("extra input headroom prepares");
        let extra = signal(stretch_pcm, EXTRA_FRAMES, consts::CONTEXT_FRAMES * 3);
        core.input
            .append(Some(&extra), EXTRA_FRAMES)
            .expect("extra source fits buffered headroom");
        core.anchor = Some(1.0e9);

        let source = signal(
            stretch_pcm,
            REQUEST_FRAMES,
            consts::CONTEXT_FRAMES * 3 + EXTRA_FRAMES,
        );
        let request =
            ElasticRequest::new(REQUEST_FRAMES, REQUEST_FRAMES).expect("small request is valid");
        let mut output = vec![0.0; REQUEST_FRAMES * consts::CHANNELS];

        let err = core
            .render(Some(&source), request, 1.0, Some(&mut output))
            .expect_err("discarding ahead of every synthesized grain hits the iteration bound");
        assert_eq!(
            err,
            ElasticError::EnginePreparation(
                "Bungee anchored render exceeded its fixed iteration bound",
            )
        );
        assert!(!core.request_pending);
        assert!(core.output_chunk.is_none());
        assert_eq!(core.samples_needed, 0.0);
    }

    #[kithara::test]
    fn anchored_render_and_terminal_tail_account_for_frames_and_keep_unprimed_flag_clear(
        stretch_pcm: &'static StretchPcm,
    ) {
        let steps: &[(usize, usize, f64)] = &[(64, 64, 1.0), (385, 257, 1.25), (256, 512, 0.85)];
        let mut core = anchored_core(stretch_pcm);
        let mut cursor = consts::CONTEXT_FRAMES * 3;
        let mut expected_source = 0u64;
        let mut expected_output = 0u64;

        for &(source_frames, output_frames, pitch) in steps {
            let source = signal(stretch_pcm, source_frames, cursor);
            let mut output = vec![f32::NAN; output_frames * consts::CHANNELS];
            let request = ElasticRequest::new(source_frames, output_frames)
                .expect("anchored step request is valid");
            core.render(Some(&source), request, pitch, Some(&mut output))
                .expect("anchored step renders");
            assert!(output.iter().all(|sample| sample.is_finite()));
            assert!(output.iter().any(|sample| sample.abs() > 1.0e-5));
            cursor += source_frames;
            expected_source += u64::try_from(source_frames).expect("source fits u64");
            expected_output += u64::try_from(output_frames).expect("output fits u64");
            assert_eq!(core.anchor, Some(0.0));
            assert!(!core.unprimed_started);
            assert_eq!(core.samples_needed, 0.0);
            assert!(!core.request_pending);
            assert_eq!(core.audible_source_end, expected_source);
            assert_eq!(core.audible_output_end, expected_output);
        }

        assert!(drain_to_end(&mut core) > 0);
    }

    #[kithara::test]
    fn pump_mode_preserves_exact_error_messages() {
        let anchored = PumpMode::Anchored { anchor: 0.0 };
        let unprimed = PumpMode::Unprimed {
            input: 1.0,
            output_count: 1.0,
            input_end: 0,
        };
        assert_eq!(
            anchored.stall_error(),
            "Bungee anchored output stopped advancing"
        );
        assert_eq!(
            anchored.bound_error(),
            "Bungee anchored render exceeded its fixed iteration bound"
        );
        assert_eq!(unprimed.stall_error(), "Bungee output stopped advancing");
        assert_eq!(
            unprimed.bound_error(),
            "Bungee render exceeded its fixed iteration bound"
        );
    }

    #[kithara::test]
    #[case::anchored(true)]
    #[case::unprimed(false)]
    fn render_recovers_and_remains_reusable_on_output_shape_error(
        #[case] anchored: bool,
        stretch_pcm: &'static StretchPcm,
    ) {
        const QUANTUM: usize = 64;

        let mut core = if anchored {
            anchored_core(stretch_pcm)
        } else {
            unprimed_core()
        };
        let cursor = if anchored {
            consts::CONTEXT_FRAMES * 3
        } else {
            0
        };
        let source = signal(stretch_pcm, QUANTUM, cursor);
        let request = ElasticRequest::new(QUANTUM, QUANTUM).expect("valid quantum request");
        let mut short_output = vec![0.0; QUANTUM * consts::CHANNELS - 1];

        let err = core
            .render(Some(&source), request, 1.0, Some(&mut short_output))
            .expect_err("short destination slice must be rejected");
        assert!(matches!(err, ElasticError::OutputSampleCount { .. }));
        assert!(!core.request_pending);
        assert!(core.output_chunk.is_none());
        assert_eq!(core.samples_needed, 0.0);

        let recovery_source = signal(stretch_pcm, consts::CONTEXT_FRAMES, cursor + QUANTUM);
        let recovery_request = ElasticRequest::new(consts::CONTEXT_FRAMES, consts::CONTEXT_FRAMES)
            .expect("recovery request is valid");
        let mut recovery_output = vec![0.0; consts::CONTEXT_FRAMES * consts::CHANNELS];
        core.render(
            Some(&recovery_source),
            recovery_request,
            1.0,
            Some(&mut recovery_output),
        )
        .expect("recovered stream stays reusable");
        assert!(recovery_output.iter().all(|sample| sample.is_finite()));
    }

    #[kithara::test]
    fn unprimed_render_and_terminal_tail_account_for_frames_and_mark_started(
        stretch_pcm: &'static StretchPcm,
    ) {
        let steps: &[(usize, usize)] = &[
            (consts::CONTEXT_FRAMES, consts::CONTEXT_FRAMES),
            (64, 64),
            (385, 257),
            (256, 512),
        ];
        let mut core = unprimed_core();
        let mut cursor = 0usize;
        let mut saw_nonzero = false;

        for &(source_frames, output_frames) in steps {
            let source = signal(stretch_pcm, source_frames, cursor);
            let mut output = vec![f32::NAN; output_frames * consts::CHANNELS];
            let request = ElasticRequest::new(source_frames, output_frames)
                .expect("unprimed step request is valid");
            core.render(Some(&source), request, 1.0, Some(&mut output))
                .expect("unprimed step renders");
            assert!(output.iter().all(|sample| sample.is_finite()));
            saw_nonzero |= output.iter().any(|sample| sample.abs() > 1.0e-5);
            cursor += source_frames;
            assert!(core.anchor.is_none());
            assert!(core.unprimed_started);
            assert_eq!(
                core.source_end(),
                i32::try_from(cursor).expect("source_end fits i32")
            );
            assert_eq!(core.samples_needed, 0.0);
            assert!(!core.request_pending);
        }

        assert!(saw_nonzero);
        assert!(drain_to_end(&mut core) > 0);
    }
}
