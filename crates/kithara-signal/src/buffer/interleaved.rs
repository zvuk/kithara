use std::ops::Range;

use kithara_sample::{Finite, SamplePolicy, SampleSlice, SliceError};

use crate::{AudioSpec, FrameCount, SignalError};

/// Checked borrowed view over frame-major interleaved samples.
///
/// Current views stay raw `f32`; the storage successor will generalize `Chunk<T, P>`
/// and `Planar<T, P>` with `EQUILIBRIUM` pool initialization and concrete `f32` aliases.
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

    /// Strictly admit all samples in this view as a validated `SampleSlice<f32, Finite>`.
    /// # Errors
    /// Returns [`SliceError::InvalidElement`] at the first non-finite sample.
    pub fn try_as_samples(&self) -> Result<SampleSlice<'a, f32, Finite>, SliceError> {
        SampleSlice::try_from_raw(self.samples)
    }

    /// Strictly admit all samples in this view under an explicit float policy `P`.
    /// # Errors
    /// Returns [`SliceError::InvalidPolicy`] or [`SliceError::InvalidElement`].
    pub fn try_as_samples_with<P: SamplePolicy<f32>>(
        &self,
    ) -> Result<SampleSlice<'a, f32, P>, SliceError> {
        SampleSlice::try_from_raw(self.samples)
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

    #[kithara::test]
    fn typed_projection_range_reuse_and_numerical_boundary() {
        use kithara_sample::{Bounded, RatioBound, SampleError, SampleSliceMut};

        type Unit = Bounded<RatioBound<1>>;
        let bad = [0.5_f32, -0.25, f32::NAN, 0.75];
        let bad_v = InterleavedView::new(&bad, spec(2), FrameCount::new(2)).expect("shape");
        let err = Err(SliceError::InvalidElement {
            index: 2,
            source: SampleError::NonFinite,
        });
        assert_eq!(bad_v.try_as_samples(), err);
        let good = [1.0_f32, 1.0, 1.0, 3.0, 0.9, -1.0];
        let view = InterleavedView::new(&good, spec(2), FrameCount::new(3)).expect("shape");
        let typed = view.range(0..2).expect("r").try_as_samples().expect("fin");
        let (f0, f1) = (
            typed.subslice(0..2).expect("0"),
            typed.subslice(2..4).expect("1"),
        );
        assert_eq!((f0[0].get() + f0[1].get()) * 0.5, 1.0);
        assert_eq!((f1[0].get() + f1[1].get()) * 0.5, 2.0);
        let mut scratch = [0.0_f32; 4];
        let mut dst = SampleSliceMut::<f32, Finite>::try_from_raw_mut(&mut scratch).expect("d");
        dst.copy_from(typed).expect("len");
        dst.checked_scale(2.0).expect("headroom");
        assert_eq!(dst.as_raw(), &[2.0, 2.0, 2.0, 6.0]);
        let tail = view
            .range(2..3)
            .expect("t")
            .try_as_samples_with::<Unit>()
            .expect("u");
        assert!((tail[0].checked_mul_add(2.0, tail[1]).expect("fma").get() - 0.8).abs() < 1e-6);
        for s in [-0.0_f32, f32::from_bits(1), f32::NAN] {
            assert_eq!(crate::sanitize_sample(s).to_bits(), 0.0_f32.to_bits());
        }
    }
}
