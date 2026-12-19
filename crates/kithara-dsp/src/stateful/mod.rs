//! Arithmetic shared by typed filter and delay owners.

use std::ops::{Deref, Range};

use kithara_sample::{I24, Sample, SampleError, SamplePolicy, U24};
use num_traits::ToPrimitive;

use crate::pcm::{Store, TypedPcm, math};

#[cfg(test)]
mod tests;

const COEFFICIENT_BITS: u32 = 56;
const GUARD_BITS: u32 = 16;
const STATE_LIMIT: i128 = 1_i128 << 88;

/// Refusal of a prepared stateful operation. Refusal commits no state or output.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum StatefulError {
    /// A plane, range or prepared block size does not match.
    #[error("invalid stateful block shape")]
    Shape,
    /// A coefficient, pole or delay lies outside its admitted range.
    #[error("invalid stateful parameter")]
    Parameters,
    /// Working arithmetic or the output policy rejected a sample.
    #[error("stateful sample rejected: {0}")]
    Sample(#[from] SampleError),
}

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

fn integer_coefficient(value: f64) -> Result<i128, StatefulError> {
    if !value.is_finite() || value.abs() > 8.0 {
        return Err(StatefulError::Parameters);
    }
    (value * 72_057_594_037_927_936.0)
        .round()
        .to_i128()
        .ok_or(StatefulError::Parameters)
}

fn integer_dot(values: &[i128], gains: &[i128]) -> Result<i128, SampleError> {
    let scale = 1_i128 << COEFFICIENT_BITS;
    let (whole, fraction) =
        values
            .iter()
            .zip(gains)
            .try_fold((0_i128, 0_i128), |(whole, fraction), (x, g)| {
                let high = (x / scale).checked_mul(*g);
                let low = (x % scale).checked_mul(*g);
                high.and_then(|v| whole.checked_add(v))
                    .zip(low.and_then(|v| fraction.checked_add(v)))
                    .ok_or(SampleError::ArithmeticOverflow)
            })?;
    let floor = whole
        .checked_add(fraction.div_euclid(scale))
        .ok_or(SampleError::ArithmeticOverflow)?;
    let remainder = fraction.rem_euclid(scale);
    let increment = remainder > scale / 2 || (remainder == scale / 2 && floor >= 0);
    let result = floor
        .checked_add(i128::from(increment))
        .ok_or(SampleError::ArithmeticOverflow)?;
    if result.unsigned_abs() > STATE_LIMIT.unsigned_abs() {
        return Err(SampleError::ArithmeticOverflow);
    }
    Ok(result)
}

macro_rules! integer {
    ($($ty:ty),+ $(,)?) => {$(
        impl StatefulSample for $ty {
            type History = i128;
            const ZERO: i128 = 0;
            fn coefficient(value: f64) -> Result<i128, StatefulError> {
                integer_coefficient(value)
            }
            fn coefficient_value(value: i128) -> f64 {
                value.to_f64().expect("bounded coefficient") / 72_057_594_037_927_936.0
            }
            fn complement(value: i128) -> i128 {
                (1_i128 << COEFFICIENT_BITS) - value
            }
            fn stable_poles(negative_a1: i128, negative_a2: i128) -> bool {
                let unity = 1_i128 << COEFFICIENT_BITS;
                negative_a2.abs() < unity && negative_a1.abs() < unity - negative_a2
            }
            fn input<P: SamplePolicy<Self>>(sample: Sample<Self, P>) -> Result<i128, SampleError> {
                math::centered(sample)?.checked_mul(1_i128 << GUARD_BITS)
                    .ok_or(SampleError::ArithmeticOverflow)
            }
            fn output<P: SamplePolicy<Self>>(value: i128, store: Store) -> Result<Sample<Self, P>, SampleError> {
                math::finish_int(math::round_shift(value, GUARD_BITS)?, store)
            }
            fn lerp(a: i128, b: i128, fraction: f64) -> Result<i128, SampleError> {
                let gain = integer_coefficient(fraction).map_err(|_| SampleError::ArithmeticOverflow)?;
                let difference = b.checked_sub(a).ok_or(SampleError::ArithmeticOverflow)?;
                a.checked_add(integer_dot(&[difference], &[gain])?)
                    .ok_or(SampleError::ArithmeticOverflow)
            }
            fn weighted_from(base: i128, values: &[i128], gains: &[i128]) -> Result<i128, SampleError> {
                let mut differences = [0_i128; 4];
                if values.len() > differences.len() { return Err(SampleError::ArithmeticOverflow); }
                for (slot, &value) in differences.iter_mut().zip(values) {
                    *slot = value.checked_sub(base).ok_or(SampleError::ArithmeticOverflow)?;
                }
                base.checked_add(integer_dot(&differences[..values.len()], gains)?)
                    .ok_or(SampleError::ArithmeticOverflow)
            }
            fn weighted(values: &[i128], gains: &[i128]) -> Result<i128, SampleError> {
                integer_dot(values, gains)
            }
            fn dot(values: &[i128], gains: &[i128]) -> Result<i128, SampleError> {
                integer_dot(values, gains)
            }
        }
    )+};
}
integer!(i8, u8, i16, u16, I24, U24, i32, u32, i64, u64);

fn finite(value: f64) -> Result<f64, SampleError> {
    if !value.is_finite() {
        Err(SampleError::ArithmeticOverflow)
    } else if value.is_subnormal() {
        Ok(0.0)
    } else {
        Ok(value)
    }
}

macro_rules! float {
    ($ty:ty, $convert:ident) => {
        impl StatefulSample for $ty {
            type History = f64;
            const ZERO: f64 = 0.0;
            fn coefficient(value: f64) -> Result<f64, StatefulError> {
                if value.is_finite() {
                    Ok(value)
                } else {
                    Err(StatefulError::Parameters)
                }
            }
            fn coefficient_value(value: f64) -> f64 {
                value
            }
            fn complement(value: f64) -> f64 {
                1.0 - value
            }
            fn stable_poles(negative_a1: f64, negative_a2: f64) -> bool {
                negative_a2.abs() < 1.0 && negative_a1.abs() < 1.0 - negative_a2
            }
            fn input<P: SamplePolicy<Self>>(sample: Sample<Self, P>) -> Result<f64, SampleError> {
                Ok(f64::from(sample.get()))
            }
            fn output<P: SamplePolicy<Self>>(
                value: f64,
                store: Store,
            ) -> Result<Sample<Self, P>, SampleError> {
                let raw = value.$convert().ok_or(SampleError::ArithmeticOverflow)?;
                math::finish_float(raw, store)
            }
            fn lerp(a: f64, b: f64, fraction: f64) -> Result<f64, SampleError> {
                let value = if size_of::<$ty>() == size_of::<f64>()
                    && a.is_sign_negative() != b.is_sign_negative()
                {
                    a * (1.0 - fraction) + b * fraction
                } else {
                    (b - a).mul_add(fraction, a)
                };
                finite(value)
            }
            fn weighted_from(base: f64, values: &[f64], gains: &[f64]) -> Result<f64, SampleError> {
                finite(
                    values
                        .iter()
                        .zip(gains)
                        .filter(|(_, gain)| **gain != 0.0)
                        .fold(base, |sum, (x, g)| sum + (x - base) * g),
                )
            }
            fn weighted(values: &[f64], gains: &[f64]) -> Result<f64, SampleError> {
                finite(
                    values
                        .iter()
                        .zip(gains)
                        .fold(0.0, |sum, (x, g)| sum + x * g),
                )
            }
            fn dot(values: &[f64], gains: &[f64]) -> Result<f64, SampleError> {
                finite(
                    values
                        .iter()
                        .zip(gains)
                        .fold(0.0, |sum, (x, g)| x.mul_add(*g, sum)),
                )
            }
        }
    };
}
float!(f32, to_f32);
float!(f64, to_f64);

pub(crate) fn shape<T, P, B>(
    planes: &[B],
    range: &Range<usize>,
    channels: usize,
    block: usize,
) -> Result<(), StatefulError>
where
    T: StatefulSample,
    P: SamplePolicy<T>,
    B: Deref<Target = [Sample<T, P>]>,
{
    if planes.len() != channels
        || range.start > range.end
        || range.len() > block
        || planes.iter().any(|p| p.get(range.clone()).is_none())
    {
        Err(StatefulError::Shape)
    } else {
        Ok(())
    }
}
