use std::ops::Range;

use crate::{AudioSpec, FrameCount, SignalError};

/// Checked borrowed view over frame-major interleaved samples.
#[derive(Clone, Copy, Debug, PartialEq)]
#[non_exhaustive]
pub struct InterleavedView<'a> {
    samples: &'a [f32],
    spec: AudioSpec,
    frames: FrameCount,
}

impl<'a> InterleavedView<'a> {
    /// Validate borrowed interleaved storage against an explicit signal shape.
    ///
    /// # Errors
    ///
    /// Returns [`SignalError`] when channels, frame math, or storage shape is invalid.
    pub fn new(
        samples: &'a [f32],
        spec: AudioSpec,
        frames: FrameCount,
    ) -> Result<Self, SignalError> {
        let expected_samples = spec.sample_count(frames)?.get();
        if samples.len() != expected_samples {
            return Err(SignalError::Shape {
                expected_samples,
                actual_samples: samples.len(),
            });
        }
        Ok(Self {
            samples,
            spec,
            frames,
        })
    }

    #[must_use]
    pub const fn frames(&self) -> FrameCount {
        self.frames
    }

    /// Select a relative frame range.
    ///
    /// # Errors
    ///
    /// Returns [`SignalError`] when `range` exceeds this view.
    pub fn range(self, range: Range<usize>) -> Result<Self, SignalError> {
        let available = self.frames.get();
        if range.start > range.end || range.end > available {
            return Err(SignalError::FrameRange {
                start: range.start,
                end: range.end,
                frames: available,
            });
        }
        let channels = self.spec.channel_count()?.get();
        let sample_start =
            range
                .start
                .checked_mul(channels)
                .ok_or(SignalError::SampleCountOverflow {
                    channels,
                    frames: range.start,
                })?;
        let sample_end =
            range
                .end
                .checked_mul(channels)
                .ok_or(SignalError::SampleCountOverflow {
                    channels,
                    frames: range.end,
                })?;
        Self::new(
            &self.samples[sample_start..sample_end],
            self.spec,
            FrameCount::new(range.end - range.start),
        )
    }

    #[must_use]
    pub const fn samples(&self) -> &'a [f32] {
        self.samples
    }

    #[must_use]
    pub const fn spec(&self) -> AudioSpec {
        self.spec
    }
}

#[cfg(test)]
mod tests {
    use kithara_core_test_fixtures::pcm_ramp;
    use kithara_test_utils::kithara;

    use super::*;
    use crate::{ChannelLayout, consts};

    fn spec(channels: u16) -> AudioSpec {
        AudioSpec::new(
            ChannelLayout::unspecified(channels),
            consts::INTERLEAVED_RATE,
        )
    }

    #[kithara::test]
    fn range_shape_and_capacity_failures_are_typed() {
        let pcm_ramp = pcm_ramp();
        let source = &pcm_ramp[..4];
        assert_eq!(
            InterleavedView::new(source, spec(2), FrameCount::new(3)),
            Err(SignalError::Shape {
                expected_samples: 6,
                actual_samples: 4,
            })
        );
        let view = InterleavedView::new(source, spec(2), FrameCount::new(2))
            .expect("fixture shape is exact");
        assert_eq!(
            view.range(1..3),
            Err(SignalError::FrameRange {
                start: 1,
                end: 3,
                frames: 2,
            })
        );
    }
}
