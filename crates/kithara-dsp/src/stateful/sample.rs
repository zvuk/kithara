use kithara_sample::{Sample, SampleError, SamplePolicy};

use super::{StatefulError, channel_window_len, validate_fraction};
use crate::pcm::{Store, TypedPcm};

/// Memory held by a prepared DSP processor.
pub trait PreparedStorage {
    /// Heap bytes for persistent state, candidate state and output scratch.
    #[must_use]
    fn storage_bytes(&self) -> usize;
}

/// Floats use f64 and flush subnormal arithmetic results. Integers use i128 with 16 guard bits
/// and 56 fractional coefficient bits. Dot products round ties away from zero.
/// Coefficient and history magnitudes cannot exceed 8 and 2^88 for integers.
pub trait StatefulSample: TypedPcm {
    /// Unpacked working history, independent of the output policy.
    type History: Copy;
    #[doc(hidden)]
    const ZERO: Self::History;

    #[doc(hidden)]
    fn checked_history(value: Self::History) -> Result<Self::History, SampleError>;

    #[doc(hidden)]
    fn coefficient(value: f64) -> Result<Self::History, StatefulError>;

    #[doc(hidden)]
    fn coefficient_value(value: Self::History) -> f64;

    #[doc(hidden)]
    fn complement(value: Self::History) -> Self::History;

    #[doc(hidden)]
    fn dot(values: &[Self::History], gains: &[Self::History])
    -> Result<Self::History, SampleError>;

    #[doc(hidden)]
    fn input<P: SamplePolicy<Self>>(sample: Sample<Self, P>) -> Result<Self::History, SampleError>;

    /// Interpolate typed frame prefixes. A zero fraction copies sample bits.
    /// # Errors
    /// Invalid fractions, policy errors and overflow leave all output unchanged.
    fn interpolate_typed_frame<P: SamplePolicy<Self>>(
        current: &[Sample<Self, P>],
        next: &[Sample<Self, P>],
        fraction: f64,
        output: &mut [Sample<Self, P>],
    ) -> Result<usize, StatefulError> {
        validate_fraction(fraction)?;
        let pairs = current.iter().take(output.len()).zip(next);
        let channels = pairs.len();
        let values = pairs.map(|(&a, &b)| {
            if fraction == 0.0 {
                return Ok(a);
            }
            let value = Self::lerp(Self::input(a)?, Self::input(b)?, fraction)?;
            Self::output(value, Store::Saturating).map_err(StatefulError::from)
        });
        write_frame(output, values)?;
        Ok(channels)
    }

    /// Linear interpolation in the unpacked sample domain.
    /// # Errors
    /// Rejects arithmetic outside the working range.
    fn lerp(
        a: Self::History,
        b: Self::History,
        fraction: f64,
    ) -> Result<Self::History, SampleError>;

    #[doc(hidden)]
    fn output<P: SamplePolicy<Self>>(
        value: Self::History,
        store: Store,
    ) -> Result<Sample<Self, P>, SampleError>;

    #[doc(hidden)]
    fn stable_poles(negative_a1: Self::History, negative_a2: Self::History) -> bool;

    /// Ordered products without fused float accumulation.
    /// # Errors
    /// Rejects arithmetic outside the working range.
    fn weighted(
        values: &[Self::History],
        gains: &[Self::History],
    ) -> Result<Self::History, SampleError>;

    /// Add weighted differences to an exact sample anchor.
    /// # Errors
    /// Rejects arithmetic outside the working range.
    fn weighted_from(
        base: Self::History,
        values: &[Self::History],
        gains: &[Self::History],
    ) -> Result<Self::History, SampleError>;

    /// Accumulate resolved typed frames in tap order without packing the result.
    /// # Errors
    /// Invalid shapes, coefficient errors and overflow leave all output unchanged.
    fn weighted_typed_frames<P: SamplePolicy<Self>>(
        samples: &[Sample<Self, P>],
        offsets: &[usize],
        weights: &[f64],
        channels: usize,
        output: &mut [Self::History],
    ) -> Result<(), StatefulError> {
        if channels == 0 {
            return Ok(());
        }
        let output = output.get_mut(..channels).ok_or(StatefulError::Shape)?;
        let width = channel_window_len(samples.len(), channels).ok_or(StatefulError::Shape)?;
        let valid = !offsets.is_empty() && offsets.len() == weights.len();
        if !valid || offsets.iter().any(|&i| i >= width) {
            return Err(StatefulError::Shape);
        }
        for &weight in weights {
            Self::coefficient(weight)?;
        }
        let unity = Self::coefficient(1.0)?;
        let values = samples.windows(width).map(|window| {
            let mut sum = Self::ZERO;
            for (&offset, &weight) in offsets.iter().zip(weights) {
                let sample = window.get(offset).ok_or(StatefulError::Shape)?;
                let gains = [unity, Self::coefficient(weight)?];
                sum = Self::weighted(&[sum, Self::input(*sample)?], &gains)?;
            }
            Ok(sum)
        });
        write_frame(output, values)
    }
}

fn write_frame<T, I>(output: &mut [T], values: I) -> Result<(), StatefulError>
where
    I: Iterator<Item = Result<T, StatefulError>> + Clone,
{
    for value in values.clone() {
        value?;
    }
    for (out, value) in output.iter_mut().zip(values) {
        *out = value?;
    }
    Ok(())
}
