use kithara_sample::{Sample, SampleError, SamplePolicy};

use super::StatefulError;
use crate::pcm::{Store, TypedPcm};

/// Floats use f64 and flush subnormals. Integers use i128 with 16 guard bits
/// and 56 fractional coefficient bits. Dot products round ties away from zero.
/// Coefficient and history magnitudes cannot exceed 8 and 2^88 for integers.
pub trait StatefulSample: TypedPcm {
    /// Unpacked working history, independent of the output policy.
    type History: Copy;
    #[doc(hidden)]
    const ZERO: Self::History;
    #[doc(hidden)]
    fn coefficient(value: f64) -> Result<Self::History, StatefulError>;
    #[doc(hidden)]
    fn coefficient_value(value: Self::History) -> f64;
    #[doc(hidden)]
    fn complement(value: Self::History) -> Self::History;
    #[doc(hidden)]
    fn stable_poles(negative_a1: Self::History, negative_a2: Self::History) -> bool;
    #[doc(hidden)]
    fn input<P: SamplePolicy<Self>>(sample: Sample<Self, P>) -> Result<Self::History, SampleError>;
    #[doc(hidden)]
    fn output<P: SamplePolicy<Self>>(
        value: Self::History,
        store: Store,
    ) -> Result<Sample<Self, P>, SampleError>;
    /// Linear interpolation in the unpacked sample domain.
    /// # Errors
    /// Rejects arithmetic outside the working range.
    fn lerp(
        a: Self::History,
        b: Self::History,
        fraction: f64,
    ) -> Result<Self::History, SampleError>;
    /// Add weighted differences to an exact sample anchor.
    /// # Errors
    /// Rejects arithmetic outside the working range.
    fn weighted_from(
        base: Self::History,
        values: &[Self::History],
        gains: &[Self::History],
    ) -> Result<Self::History, SampleError>;
    /// Ordered products without fused float accumulation.
    /// # Errors
    /// Rejects arithmetic outside the working range.
    fn weighted(
        values: &[Self::History],
        gains: &[Self::History],
    ) -> Result<Self::History, SampleError>;
    #[doc(hidden)]
    fn dot(values: &[Self::History], gains: &[Self::History])
    -> Result<Self::History, SampleError>;
}
