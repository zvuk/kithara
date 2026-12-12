use std::num::NonZeroU32;

use bungee_sys::InputChunk;
use kithara_bufpool::HasPool;
use kithara_signal::{AudioSpec, ChannelLayout, FrameCount, PlanarBuffer, SignalError};
use num_traits::ToPrimitive;

use super::ffi::{AnalysisInput, NativeStretcher};
use crate::{ElasticConfig, ElasticError};

pub(super) fn planar_buffer<S>(
    config: &ElasticConfig<S>,
    frames: usize,
) -> Result<PlanarBuffer, ElasticError>
where
    S: HasPool<f32>,
{
    let channels = u16::try_from(config.channels())
        .map_err(|_| ElasticError::ChannelCountOutOfRange(config.channels()))?;
    let sample_rate =
        NonZeroU32::new(config.sample_rate()).ok_or(ElasticError::InvalidSampleRate)?;
    let mut buffer = PlanarBuffer::new(
        config.pools(),
        AudioSpec::new(ChannelLayout::unspecified(channels), sample_rate),
        FrameCount::new(frames),
    )
    .map_err(signal_error)?;
    buffer.shrink_to_fit();
    Ok(buffer)
}

fn frames_between(begin: i32, end: i32) -> Result<usize, ElasticError> {
    let frames = end
        .checked_sub(begin)
        .ok_or(ElasticError::SampleCountOverflow)?;
    usize::try_from(frames).map_err(|_| ElasticError::SampleCountOverflow)
}

pub(super) const fn signal_error(error: SignalError) -> ElasticError {
    match error {
        SignalError::ChannelCountZero => ElasticError::InvalidChannelCount,
        SignalError::SampleCountOverflow { .. } => ElasticError::SampleCountOverflow,
        SignalError::PoolCapacity { .. } => ElasticError::PoolCapacity,
        SignalError::Shape { .. }
        | SignalError::IncompleteFrame { .. }
        | SignalError::FrameRange { .. }
        | SignalError::ChannelRange { .. }
        | SignalError::ChannelCount { .. }
        | SignalError::ChannelFrames { .. }
        | SignalError::Capacity { .. }
        | SignalError::DurationOverflow { .. }
        | SignalError::FrameCountOverflow { .. } => {
            ElasticError::EnginePreparation("Bungee planar buffer invariant failed")
        }
        _ => ElasticError::EnginePreparation("Bungee planar buffer invariant failed"),
    }
}

#[derive(fieldwork::Fieldwork)]
#[fieldwork(opt_in)]
pub(super) struct InputBuffer {
    #[field(set, vis = "pub(super)")]
    requested: InputChunk,
    analysis: PlanarBuffer,
    audio: PlanarBuffer,
    begin: i32,
    dirty_frames: usize,
    #[field(get, copy, vis = "pub(super)")]
    end: i32,
}

impl InputBuffer {
    pub(super) fn new<S>(
        config: &ElasticConfig<S>,
        max_input_frames: usize,
        max_source_frames: usize,
    ) -> Result<Self, ElasticError>
    where
        S: HasPool<f32>,
    {
        let capacity = max_input_frames
            .checked_add(max_source_frames)
            .ok_or(ElasticError::SampleCountOverflow)?;
        Ok(Self {
            requested: InputChunk { begin: 0, end: 0 },
            analysis: planar_buffer(config, max_input_frames)?,
            audio: planar_buffer(config, capacity)?,
            begin: 0,
            dirty_frames: 0,
            end: 0,
        })
    }

    pub(super) fn analyse(
        &mut self,
        native: &mut NativeStretcher,
        valid: bool,
        end_of_input: bool,
    ) -> Result<(), ElasticError> {
        let input = self.prepare_analysis(valid, end_of_input)?;
        native.analyse(input)
    }

    pub(super) fn append(
        &mut self,
        source: Option<&[f32]>,
        input_frames: usize,
    ) -> Result<(), ElasticError> {
        let input_frames_i32 = i32::try_from(input_frames)
            .map_err(|_| ElasticError::SourceFrameLimitOutOfRange(input_frames))?;
        let discard = self.retain_requested(input_frames)?;

        let buffered = frames_between(self.begin, self.end)?;
        let appended = input_frames - discard;
        let required = buffered
            .checked_add(appended)
            .ok_or(ElasticError::SampleCountOverflow)?;
        let capacity = self.audio.stride().get();
        if required > capacity {
            return Err(ElasticError::InputStorage { required, capacity });
        }
        let channels = usize::from(self.audio.spec().channels());
        for channel in 0..channels {
            let destination =
                &mut self.audio.channel_mut(channel).map_err(signal_error)?[buffered..required];
            if let Some(source) = source {
                for (destination, frame) in destination.iter_mut().zip(discard..input_frames) {
                    *destination = source[frame * channels + channel];
                }
            } else {
                destination.fill(0.0);
            }
        }
        self.begin = self
            .begin
            .checked_add(i32::try_from(discard).map_err(|_| ElasticError::SampleCountOverflow)?)
            .ok_or(ElasticError::SampleCountOverflow)?;
        self.end = self
            .end
            .checked_add(input_frames_i32)
            .ok_or(ElasticError::SampleCountOverflow)?;
        Ok(())
    }

    pub(super) fn clear(&mut self) {
        self.set_position(0);
    }

    fn clear_analysis_tail(&mut self, from: usize, end: usize) -> Result<(), ElasticError> {
        if end <= from {
            return Ok(());
        }
        let channels = usize::from(self.analysis.spec().channels());
        for channel in 0..channels {
            self.analysis.channel_mut(channel).map_err(signal_error)?[from..end].fill(0.0);
        }
        Ok(())
    }

    fn copy_available(
        &mut self,
        available_begin: i32,
        copied: usize,
        clear_end: usize,
    ) -> Result<(), ElasticError> {
        let source_begin = frames_between(self.begin, available_begin)?;
        let destination_begin = frames_between(self.requested.begin, available_begin)?;
        let written_end = destination_begin
            .checked_add(copied)
            .ok_or(ElasticError::SampleCountOverflow)?;
        let channels = usize::from(self.audio.spec().channels());
        for channel in 0..channels {
            let source = &self.audio.channel(channel).map_err(signal_error)?
                [source_begin..source_begin + copied];
            let dst = self.analysis.channel_mut(channel).map_err(signal_error)?;
            if destination_begin > 0 {
                dst[..destination_begin].fill(0.0);
            }
            dst[destination_begin..written_end].copy_from_slice(source);
            if written_end < clear_end {
                dst[written_end..clear_end].fill(0.0);
            }
        }
        self.dirty_frames = written_end;
        Ok(())
    }

    fn prepare_analysis(
        &mut self,
        valid: bool,
        end_of_input: bool,
    ) -> Result<AnalysisInput<'_>, ElasticError> {
        if !valid {
            self.clear_analysis_tail(0, self.dirty_frames)?;
            self.dirty_frames = 0;
            return Ok(AnalysisInput {
                samples: self.analysis.as_samples(),
                channel_stride: self.analysis.stride().get(),
                mute_head: 0,
                mute_tail: 0,
            });
        }

        let requested_frames = self.requested_frames()?;
        if requested_frames > self.analysis.stride().get() {
            return Err(ElasticError::EnginePreparation(
                "Bungee requested an oversized input grain",
            ));
        }
        let available_begin = self.requested.begin.max(self.begin);
        let available_end = self.requested.end.min(self.end).max(available_begin);
        let copied = frames_between(available_begin, available_end)?;
        let mute_head = frames_between(self.requested.begin, self.begin.max(self.requested.begin))?
            .min(requested_frames);
        let mute_tail = frames_between(self.end.min(self.requested.end), self.requested.end)?
            .min(requested_frames);
        if mute_tail > 0 && mute_head < requested_frames && !end_of_input {
            return Err(ElasticError::EnginePreparation(
                "Bungee requested unavailable future input",
            ));
        }
        let clear_end = requested_frames.max(self.dirty_frames);
        if copied > 0 {
            self.copy_available(available_begin, copied, clear_end)?;
        } else {
            self.clear_analysis_tail(0, self.dirty_frames)?;
            self.dirty_frames = 0;
        }
        Ok(AnalysisInput {
            mute_head,
            mute_tail,
            samples: self.analysis.as_samples(),
            channel_stride: self.analysis.stride().get(),
        })
    }

    pub(super) fn prepare_source_capacity(&mut self, capacity: usize) -> Result<(), ElasticError> {
        self.audio
            .resize_frames(FrameCount::new(capacity))
            .map_err(signal_error)?;
        self.audio.shrink_to_fit();
        Ok(())
    }

    fn requested_frames(&self) -> Result<usize, ElasticError> {
        usize::try_from(
            self.requested
                .end
                .checked_sub(self.requested.begin)
                .ok_or(ElasticError::SampleCountOverflow)?,
        )
        .map_err(|_| ElasticError::EnginePreparation("Bungee requested an invalid input grain"))
    }

    pub(super) fn requested_window(&self, position: f64) -> Result<(usize, usize), ElasticError> {
        let position = position
            .to_i32()
            .filter(|converted| f64::from(*converted) == position)
            .ok_or(ElasticError::EnginePreparation(
                "Bungee reported an invalid processing center",
            ))?;
        let history = position
            .checked_sub(self.requested.begin)
            .and_then(|frames| usize::try_from(frames).ok());
        let lookahead = self
            .requested
            .end
            .checked_sub(position)
            .and_then(|frames| usize::try_from(frames).ok());
        history
            .zip(lookahead)
            .ok_or(ElasticError::EnginePreparation(
                "Bungee reported an input window outside its processing center",
            ))
    }

    fn retain_requested(&mut self, input_frames: usize) -> Result<usize, ElasticError> {
        let mut discard = 0;
        if self.requested.begin < self.end {
            if self.begin < self.requested.begin {
                let shift = frames_between(self.begin, self.requested.begin)?;
                let retained = frames_between(self.begin, self.end)?;
                let channels = usize::from(self.audio.spec().channels());
                for channel in 0..channels {
                    self.audio
                        .channel_mut(channel)
                        .map_err(signal_error)?
                        .copy_within(shift..retained, 0);
                }
                self.begin = self.requested.begin;
            }
        } else {
            discard = frames_between(self.end, self.requested.begin)?.min(input_frames);
            self.begin = self.end;
        }
        Ok(discard)
    }

    pub(super) const fn set_position(&mut self, position: i32) {
        self.begin = position;
        self.end = position;
        self.requested = InputChunk {
            begin: position,
            end: position,
        };
    }
}

#[cfg(test)]
mod tests {
    use kithara_test_utils::kithara;

    use super::*;
    use crate::{consts, test_pools::pools};

    fn frames(count: usize, first_sample: usize) -> Vec<f32> {
        (first_sample..first_sample + count * consts::CHANNELS)
            .map(|sample| f32::from(u16::try_from(sample).expect("the sample index fits u16")))
            .collect()
    }

    #[kithara::test]
    #[case::empty(0)]
    #[case::holding_source(4)]
    fn an_append_behind_the_requested_window_keeps_only_requested_source(
        #[case] held_frames: usize,
    ) {
        const INPUT_FRAMES: usize = 8;
        const SKIPPED_FRAMES: usize = 3;

        let config = ElasticConfig::builder()
            .pools(pools())
            .sample_rate(consts::SAMPLE_RATE)
            .channels(consts::CHANNELS)
            .max_source_frames(consts::CONTEXT_FRAMES)
            .max_output_frames(consts::CONTEXT_FRAMES)
            .build()
            .expect("the fixture shape is valid");
        let mut buffer = InputBuffer::new(&config, consts::CONTEXT_FRAMES, consts::CONTEXT_FRAMES)
            .expect("the fixture buffer prepares");
        let held_end = i32::try_from(held_frames).expect("the held end fits i32");
        buffer.set_requested(InputChunk {
            begin: 0,
            end: held_end,
        });
        buffer
            .append(Some(&frames(held_frames, 1000)), held_frames)
            .expect("the held source fits the buffer");
        let begin =
            i32::try_from(held_frames + SKIPPED_FRAMES).expect("the requested frame fits i32");
        let end = begin + i32::try_from(INPUT_FRAMES).expect("the window fits i32");
        buffer.set_requested(InputChunk { begin, end });
        let source = frames(INPUT_FRAMES, 0);

        buffer
            .append(Some(&source), INPUT_FRAMES)
            .expect("the append fits the buffer");

        for channel in 0..consts::CHANNELS {
            let expected: Vec<f32> = (SKIPPED_FRAMES..INPUT_FRAMES)
                .map(|frame| source[frame * consts::CHANNELS + channel])
                .collect();
            let buffered = buffer.audio.channel(channel).expect("the fixture channel");
            assert_eq!(&buffered[..expected.len()], expected.as_slice());
        }
        assert_eq!(buffer.begin, begin);
    }

    #[kithara::test]
    fn analyse_clears_only_previously_dirty_frames_without_stale_samples() {
        let cfg = ElasticConfig::builder()
            .pools(pools())
            .sample_rate(consts::SAMPLE_RATE)
            .channels(consts::CHANNELS)
            .max_source_frames(consts::CONTEXT_FRAMES)
            .max_output_frames(consts::CONTEXT_FRAMES)
            .build()
            .expect("valid");
        let mut buf =
            InputBuffer::new(&cfg, consts::CONTEXT_FRAMES, consts::CONTEXT_FRAMES).expect("buf");
        buf.append(Some(&frames(512, 1)), 512).expect("append");

        for (begin, end, valid, eof, dest_begin, copied, expected_mute_head, expected_mute_tail) in [
            (0, 256, true, false, 0, 256, 0, 0),
            (-8, 120, true, true, 8, 120, 8, 0),
            (-8, 120, false, true, 0, 0, 0, 0),
            (0, 128, true, false, 0, 128, 0, 0),
            (1_000, 1_128, true, true, 0, 0, 0, 128),
        ] {
            buf.set_requested(InputChunk { begin, end });
            let (mute_head, mute_tail) = {
                let input = buf.prepare_analysis(valid, eof).expect("prepare_analysis");
                (input.mute_head, input.mute_tail)
            };
            assert_eq!(
                (mute_head, mute_tail),
                (expected_mute_head, expected_mute_tail),
            );
            for ch in 0..consts::CHANNELS {
                let s = buf.analysis.channel(ch).expect("channel");
                assert!(s[..dest_begin].iter().all(|v| v.to_bits() == 0));
                assert!(
                    s[dest_begin..dest_begin + copied]
                        .iter()
                        .all(|v| v.to_bits() != 0)
                );
                assert!(s[dest_begin + copied..].iter().all(|v| v.to_bits() == 0));
            }
        }
    }
}
