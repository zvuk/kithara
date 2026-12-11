use kithara_dsp::interleave_into;
use kithara_signal::PlanarBuffer;
use num_traits::ToPrimitive;

use super::{buffer::signal_error, ffi::NativeOutput};
use crate::ElasticError;

pub(super) struct OutputCursor {
    chunk: NativeOutput,
    consumed: usize,
}

impl OutputCursor {
    pub(super) const fn new(chunk: NativeOutput) -> Self {
        Self { chunk, consumed: 0 }
    }

    pub(super) fn advances(&self, previous_end: Option<f64>) -> bool {
        self.timed_chunk().is_some_and(|chunk| {
            chunk.end > chunk.begin && previous_end.is_none_or(|end| chunk.end > end)
        })
    }

    pub(super) fn consume(
        &mut self,
        audio: &PlanarBuffer,
        wanted: usize,
        output: Option<&mut [f32]>,
        output_frame: usize,
    ) -> Result<usize, ElasticError> {
        if !self.chunk.valid {
            return Ok(0);
        }
        let frames = wanted.min(self.chunk.frames.saturating_sub(self.consumed));
        if let Some(output) = output {
            let channels = usize::from(audio.spec().channels());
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
                audio
                    .view()
                    .range(self.consumed..self.consumed + frames)
                    .map_err(signal_error)?,
                destination,
            )
            .map_err(signal_error)?;
        }
        self.consumed += frames;
        Ok(frames)
    }

    pub(super) fn consume_pre_cue(
        &mut self,
        audio: &PlanarBuffer,
        capacity: usize,
        output: &mut [f32],
        output_frame: usize,
    ) -> Result<usize, ElasticError> {
        let Some(chunk) = self.timed_chunk() else {
            return Ok(0);
        };
        if chunk.end > 0.0 {
            return Err(ElasticError::EnginePreparation(
                "Bungee preroll produced post-cue output",
            ));
        }
        let frames = chunk.frames;
        let copied = self.consume(audio, capacity.min(frames), Some(output), output_frame)?;
        self.consumed = frames;
        Ok(copied)
    }

    pub(super) fn consume_to_end(
        &mut self,
        audio: &PlanarBuffer,
        source_end: f64,
        capacity: usize,
        output: Option<&mut [f32]>,
        output_frame: usize,
    ) -> Result<usize, ElasticError> {
        let Some(chunk) = self.timed_chunk() else {
            return Ok(0);
        };
        let until_end = if chunk.end <= chunk.begin {
            0
        } else {
            self.source_bound(source_end)?
        };
        let available = until_end.saturating_sub(self.consumed);
        self.consume(audio, available.min(capacity), output, output_frame)
    }

    pub(super) fn discard_before(&mut self, source_position: f64) -> Result<bool, ElasticError> {
        let Some(chunk) = self.timed_chunk() else {
            return Ok(false);
        };
        let discard = if chunk.end <= chunk.begin {
            chunk.frames
        } else {
            self.source_bound(source_position)?
        };
        let previous = self.consumed;
        self.consumed = self.consumed.max(discard);
        Ok(self.consumed > previous)
    }

    pub(super) fn end_position(&self) -> Option<f64> {
        self.timed_chunk().map(|chunk| chunk.end)
    }

    pub(super) const fn has_remaining(&self) -> bool {
        self.chunk.valid && self.chunk.frames > self.consumed
    }

    pub(super) fn position(&self) -> Option<f64> {
        let chunk = self.timed_chunk()?;
        let consumed = self
            .consumed
            .to_f64()
            .zip(chunk.frames.to_f64())
            .map(|(consumed, frames)| consumed / frames)?;
        Some(f64::mul_add(consumed, chunk.end - chunk.begin, chunk.begin))
    }

    fn source_bound(&self, source_position: f64) -> Result<usize, ElasticError> {
        let chunk = &self.chunk;
        let frames = chunk
            .frames
            .to_f64()
            .ok_or(ElasticError::SampleCountOverflow)?;
        ((source_position - chunk.begin) * frames / (chunk.end - chunk.begin))
            .ceil()
            .clamp(0.0, frames)
            .to_usize()
            .ok_or(ElasticError::SampleCountOverflow)
    }

    fn timed_chunk(&self) -> Option<&NativeOutput> {
        let chunk = &self.chunk;
        (chunk.valid && chunk.end.is_finite() && chunk.frames > 0).then_some(chunk)
    }
}

#[cfg(test)]
mod tests {
    use kithara_test_utils::kithara;

    use super::*;
    use crate::{
        ElasticConfig, backends::bungee::buffer::planar_buffer, consts, test_pools::pools,
    };

    fn cursor(begin: f64, end: f64, frames: usize) -> OutputCursor {
        OutputCursor::new(NativeOutput {
            begin,
            end,
            frames,
            valid: true,
        })
    }

    fn audio() -> PlanarBuffer {
        let config = ElasticConfig::builder()
            .pools(pools())
            .sample_rate(consts::SAMPLE_RATE)
            .channels(consts::CHANNELS)
            .max_source_frames(4)
            .max_output_frames(4)
            .build()
            .expect("the fixture shape is valid");
        let mut audio = planar_buffer(&config, 4).expect("the fixture audio prepares");
        for (channel, samples) in [[1.0, 2.0, 3.0, 4.0], [11.0, 12.0, 13.0, 14.0]]
            .iter()
            .enumerate()
        {
            audio
                .channel_mut(channel)
                .expect("the fixture channel exists")
                .copy_from_slice(samples);
        }
        audio
    }

    #[kithara::test]
    #[case::before(9.0, 0)]
    #[case::begin(10.0, 0)]
    #[case::fractional(10.5, 1)]
    #[case::round_up(11.0, 2)]
    #[case::middle(12.0, 3)]
    #[case::last(13.5, 5)]
    #[case::end(14.0, 5)]
    #[case::beyond(20.0, 5)]
    #[case::negative_infinity(f64::NEG_INFINITY, 0)]
    #[case::positive_infinity(f64::INFINITY, 5)]
    fn source_cuts_preserve_ceil_and_clamp(#[case] cut: f64, #[case] expected: usize) {
        let audio = audio();
        let mut discard = cursor(10.0, 14.0, 5);
        assert_eq!(discard.discard_before(cut), Ok(expected > 0));
        assert_eq!(discard.consumed, expected);
        assert_eq!(discard.discard_before(10.0), Ok(false));
        assert_eq!(discard.consumed, expected);

        let mut drain = cursor(10.0, 14.0, 5);
        assert_eq!(drain.consume_to_end(&audio, cut, 5, None, 0), Ok(expected));
        assert_eq!(drain.consumed, expected);
    }

    #[kithara::test]
    fn source_conversion_multiplies_before_dividing() {
        let audio = audio();
        let mut discard = cursor(0.0, 9.0, 5);
        assert_eq!(discard.discard_before(5.4), Ok(true));
        assert_eq!(discard.consumed, 3);
        let mut drain = cursor(0.0, 9.0, 5);
        assert_eq!(drain.consume_to_end(&audio, 5.4, 5, None, 0), Ok(3));
    }

    #[kithara::test]
    #[case::equal(4.0)]
    #[case::reversed(3.0)]
    fn degenerate_windows_discard_all_but_emit_nothing(#[case] end: f64) {
        let audio = audio();
        let mut discard = cursor(4.0, end, 4);
        assert_eq!(discard.discard_before(2.0), Ok(true));
        assert!(!discard.has_remaining());
        assert_eq!(discard.discard_before(8.0), Ok(false));

        let mut drain = cursor(4.0, end, 4);
        assert_eq!(drain.consume_to_end(&audio, 8.0, 4, None, 0), Ok(0));
        assert!(drain.has_remaining());
        assert!(!drain.advances(None));
    }

    #[kithara::test]
    #[case::invalid(false, 4.0, 4)]
    #[case::empty(true, 4.0, 0)]
    #[case::nan_end(true, f64::NAN, 4)]
    #[case::infinite_end(true, f64::INFINITY, 4)]
    #[case::negative_infinite_end(true, f64::NEG_INFINITY, 4)]
    fn untimed_receipts_keep_the_existing_operation_outcomes(
        #[case] valid: bool,
        #[case] end: f64,
        #[case] frames: usize,
    ) {
        let audio = audio();
        let mut output = cursor(0.0, end, frames);
        output.chunk.valid = valid;
        assert_eq!(output.discard_before(2.0), Ok(false));
        assert_eq!(output.consume_to_end(&audio, 2.0, 4, None, 0), Ok(0));
        assert_eq!(output.position(), None);
        assert_eq!(output.end_position(), None);
        assert!(!output.advances(None));
        let expected = if valid { frames } else { 0 };
        assert_eq!(output.consume(&audio, 4, None, 0), Ok(expected));
    }

    #[kithara::test]
    #[case::nan_cut(0.0, f64::NAN)]
    #[case::nan_begin(f64::NAN, 2.0)]
    #[case::infinite_span(f64::NEG_INFINITY, 2.0)]
    fn unconvertible_bounds_preserve_typed_errors_and_consumption(
        #[case] begin: f64,
        #[case] cut: f64,
    ) {
        let audio = audio();
        let mut output = cursor(begin, 4.0, 4);
        assert_eq!(
            output.discard_before(cut),
            Err(ElasticError::SampleCountOverflow)
        );
        assert_eq!(
            output.consume_to_end(&audio, cut, 4, None, 0),
            Err(ElasticError::SampleCountOverflow)
        );
        assert_eq!(output.consume(&audio, 4, None, 0), Ok(4));
    }

    #[kithara::test]
    fn refused_copy_keeps_the_same_pcm_available() {
        let audio = audio();
        let mut output = cursor(0.0, 4.0, 4);
        let mut short = [0.0; 3];
        assert_eq!(
            output.consume(&audio, 2, Some(&mut short), 0),
            Err(ElasticError::OutputSampleCount {
                actual: 3,
                expected: 4
            })
        );
        assert_eq!(output.position(), Some(0.0));
        let mut copied = [0.0; 8];
        assert_eq!(output.consume(&audio, 4, Some(&mut copied), 0), Ok(4));
        assert_eq!(copied, [1.0, 11.0, 2.0, 12.0, 3.0, 13.0, 4.0, 14.0]);
        assert_eq!(output.position(), Some(4.0));
    }

    #[kithara::test]
    fn destination_offset_overflow_does_not_consume_output() {
        let audio = audio();
        let mut output = cursor(0.0, 4.0, 4);
        assert_eq!(
            output.consume(&audio, 1, Some(&mut []), usize::MAX),
            Err(ElasticError::SampleCountOverflow)
        );
        assert_eq!(output.position(), Some(0.0));
        assert_eq!(output.consume(&audio, 4, None, 0), Ok(4));
    }

    #[kithara::test]
    fn silent_consumption_and_partitioned_copy_visit_each_frame_once() {
        let audio = audio();
        let mut output = cursor(0.0, 4.0, 4);
        assert_eq!(output.consume(&audio, 1, None, usize::MAX), Ok(1));
        let mut copied = [0.0; 8];
        assert_eq!(output.consume(&audio, 1, Some(&mut copied), 1), Ok(1));
        assert_eq!(output.consume(&audio, 8, Some(&mut copied), 2), Ok(2));
        assert_eq!(copied, [0.0, 0.0, 2.0, 12.0, 3.0, 13.0, 4.0, 14.0]);
        assert_eq!(output.consume(&audio, 1, None, 0), Ok(0));
        assert!(!output.has_remaining());
    }

    #[kithara::test]
    fn bounded_partitions_clip_an_already_discarded_prefix() {
        let audio = audio();
        let mut output = cursor(10.0, 18.0, 4);
        assert_eq!(output.discard_before(11.0), Ok(true));
        assert_eq!(output.position(), Some(12.0));
        let mut copied = [0.0; 4];
        assert_eq!(
            output.consume_to_end(&audio, 15.0, 1, Some(&mut copied), 0),
            Ok(1)
        );
        assert_eq!(
            output.consume_to_end(&audio, 15.0, 4, Some(&mut copied), 1),
            Ok(1)
        );
        assert_eq!(output.consume_to_end(&audio, 15.0, 4, None, 0), Ok(0));
        assert_eq!(copied, [2.0, 12.0, 3.0, 13.0]);
        assert_eq!(output.position(), Some(16.0));
        assert_eq!(output.consume_to_end(&audio, 18.0, 4, None, 0), Ok(1));
        assert!(!output.has_remaining());
    }

    #[kithara::test]
    fn preroll_copies_only_its_budget_and_discards_the_remainder() {
        let audio = audio();
        let mut output = cursor(-4.0, 0.0, 4);
        let mut copied = [0.0; 4];
        assert_eq!(output.consume_pre_cue(&audio, 2, &mut copied, 0), Ok(2));
        assert_eq!(copied, [1.0, 11.0, 2.0, 12.0]);
        assert!(!output.has_remaining());
        assert_eq!(output.position(), Some(0.0));

        let mut after_cue = cursor(-2.0, 2.0, 4);
        assert_eq!(
            after_cue.consume_pre_cue(&audio, 2, &mut copied, 0),
            Err(ElasticError::EnginePreparation(
                "Bungee preroll produced post-cue output"
            ))
        );
        assert_eq!(after_cue.position(), Some(-2.0));
    }

    #[kithara::test]
    fn progress_uses_chunk_geometry_instead_of_consumption() {
        let audio = audio();
        let mut output = cursor(10.0, 18.0, 4);
        assert_eq!(output.end_position(), Some(18.0));
        assert!(output.advances(None));
        assert!(output.advances(Some(17.0)));
        assert!(!output.advances(Some(18.0)));
        assert!(!output.advances(Some(19.0)));
        assert_eq!(output.consume(&audio, 4, None, 0), Ok(4));
        assert!(output.advances(Some(17.0)));
    }
}
