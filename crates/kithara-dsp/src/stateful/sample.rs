use kithara_sample::{Sample, SampleError, SamplePolicy};

use super::StatefulError;
use crate::pcm::{Store, TypedPcm};

/// Built-in PCM with unpacked recursive history.
///
/// Floats use `f64` history and coefficients, with subnormal results flushed to
/// zero. Integers use centered `i128` history with 16 fractional guard bits and
/// coefficients with 56 fractional bits. Each dot product rounds once, ties
/// away from zero. Coefficient magnitude is at most 8 and history magnitude is
/// at most `2^88`. Checked arithmetic rejects any larger intermediate.
/// Output clipping never changes the history.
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
    fn lerp(
        a: Self::History,
        b: Self::History,
        fraction: f64,
    ) -> Result<Self::History, SampleError>;
    /// Add weighted differences to an exact sample anchor.
    fn weighted_from(
        base: Self::History,
        values: &[Self::History],
        gains: &[Self::History],
    ) -> Result<Self::History, SampleError>;
    /// Ordered products without fused float accumulation.
    fn weighted(
        values: &[Self::History],
        gains: &[Self::History],
    ) -> Result<Self::History, SampleError>;
    #[doc(hidden)]
    fn dot(values: &[Self::History], gains: &[Self::History])
    -> Result<Self::History, SampleError>;
}
