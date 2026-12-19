use std::ops::Range;

use kithara_sample::{Finite, RawLayoutRepr, SamplePolicy, SampleRepr, SampleSlice, SliceError};

use crate::{AudioSpec, FrameCount, SignalError};

mod sealed {
    pub trait Sealed {}
    impl<E> Sealed for &[E] {}
    impl<T: kithara_sample::SampleRepr, P> Sealed for kithara_sample::SampleSlice<'_, T, P> {}
}

/// Borrowed storage used by interleaved signal views.
pub trait FrameSamples: sealed::Sealed + Copy {
    /// Get the stored sample count.
    fn len(self) -> usize;

    /// Check if the sample extent is empty.
    fn is_empty(self) -> bool {
        self.len() == 0
    }

    /// Select a checked sample range with the same lifetime and policy.
    fn subslice(self, range: Range<usize>) -> Option<Self>;
}

impl<E> FrameSamples for &[E] {
    fn len(self) -> usize {
        <[E]>::len(self)
    }

    fn subslice(self, range: Range<usize>) -> Option<Self> {
        self.get(range)
    }
}

impl<T: SampleRepr, P: SamplePolicy<T>> FrameSamples for SampleSlice<'_, T, P> {
    fn len(self) -> usize {
        <[kithara_sample::Sample<T, P>]>::len(&self)
    }

    fn subslice(self, range: Range<usize>) -> Option<Self> {
        SampleSlice::subslice(self, range)
    }
}

/// Checked borrowed storage over complete interleaved frames.
#[derive(Clone, Copy, Debug, PartialEq)]
#[non_exhaustive]
pub struct InterleavedStorage<B> {
    samples: B,
    spec: AudioSpec,
    frames: FrameCount,
}

/// Raw numerical float view for existing callers.
pub type InterleavedView<'a> = InterleavedStorage<&'a [f32]>;

/// Borrowed interleaved PCM with a fixed representation and policy.
///
/// ```compile_fail
/// use kithara_signal::{AudioSpec, FrameCount, Interleaved};
/// fn mutate(spec: AudioSpec) {
///     let mut raw = [0.0_f32; 2];
///     let view = Interleaved::<f32>::try_from_raw(&raw, spec, FrameCount::new(1)).unwrap();
///     raw[0] = f32::NAN;
///     let _ = view.samples();
/// }
/// ```
pub type Interleaved<'a, T, P = <T as SampleRepr>::DefaultPolicy> =
    InterleavedStorage<SampleSlice<'a, T, P>>;

impl<B: FrameSamples> InterleavedStorage<B> {
    /// Check borrowed storage against an explicit signal shape.
    /// # Errors
    /// Returns an error for invalid channels, frame math, or storage shape.
    pub fn new(samples: B, spec: AudioSpec, frames: FrameCount) -> Result<Self, SignalError> {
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

    /// Get the logical frame count.
    #[must_use]
    pub const fn frames(&self) -> FrameCount {
        self.frames
    }

    /// Select a relative frame range without scanning or allocating.
    /// # Errors
    /// Returns an error if the range exceeds this view.
    pub fn range(self, range: Range<usize>) -> Result<Self, SignalError> {
        let available = self.frames.get();
        let error = SignalError::FrameRange {
            start: range.start,
            end: range.end,
            frames: available,
        };
        if range.start > range.end || range.end > available {
            return Err(error);
        }
        let channels = self.spec.channel_count()?.get();
        // The constructor checks the entire extent, so these products fit.
        let samples = self
            .samples
            .subslice(range.start * channels..range.end * channels)
            .ok_or(error)?;
        Ok(Self {
            samples,
            spec: self.spec,
            frames: FrameCount::new(range.end - range.start),
        })
    }

    /// Get the stored sample borrow.
    #[must_use]
    pub const fn samples(&self) -> B {
        self.samples
    }

    /// Get the signal format and channel layout.
    #[must_use]
    pub const fn spec(&self) -> AudioSpec {
        self.spec
    }
}

impl<'a> InterleavedView<'a> {
    /// Admit raw float samples under the finite policy.
    /// # Errors
    /// Returns an error at the first non-finite sample.
    pub fn try_as_samples(&self) -> Result<SampleSlice<'a, f32, Finite>, SliceError> {
        self.try_as_samples_with::<Finite>()
    }

    /// Admit raw float samples under policy `P`.
    /// # Errors
    /// Returns an error for an invalid policy or sample.
    pub fn try_as_samples_with<P: SamplePolicy<f32>>(
        &self,
    ) -> Result<SampleSlice<'a, f32, P>, SliceError> {
        SampleSlice::try_from_raw(self.samples)
    }
}

impl<'a, T: RawLayoutRepr, P: SamplePolicy<T>> Interleaved<'a, T, P> {
    /// Check raw PCM once and retain the admitted borrow.
    /// # Errors
    /// Returns an error for invalid samples, policy, or shape.
    pub fn try_from_raw(
        samples: &'a [T::Raw],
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
        Self::new(
            SampleSlice::try_from_raw(samples).map_err(SignalError::Samples)?,
            spec,
            frames,
        )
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
