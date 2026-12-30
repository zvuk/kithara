use kithara_sample::{I24, Sample, SampleError, SamplePolicy, U24};
use num_traits::ToPrimitive;

use super::{StatefulError, StatefulSample};
use crate::{
    consts::{COEFFICIENT_BITS, GUARD_BITS, STATE_LIMIT},
    pcm::{Store, math},
};

fn integer_coefficient(value: f64) -> Result<i128, StatefulError> {
    if !value.is_finite() || value.abs() > 8.0 {
        return Err(StatefulError::Parameters);
    }
    (value * 72_057_594_037_927_936.0)
        .round()
        .to_i128()
        .ok_or(StatefulError::Parameters)
}

fn integer_dot(base: i128, values: &[i128], gains: &[i128]) -> Result<i128, SampleError> {
    const SCALE: i128 = 1_i128 << COEFFICIENT_BITS;
    let (whole, fraction) =
        values
            .iter()
            .zip(gains)
            .try_fold((0_i128, 0_i128), |(whole, fraction), (x, g)| {
                let high = (x / SCALE).checked_mul(*g);
                let low = (x % SCALE).checked_mul(*g);
                high.and_then(|v| whole.checked_add(v))
                    .zip(low.and_then(|v| fraction.checked_add(v)))
                    .ok_or(SampleError::ArithmeticOverflow)
            })?;
    let floor = whole
        .checked_add(fraction.div_euclid(SCALE))
        .and_then(|delta| base.checked_add(delta))
        .ok_or(SampleError::ArithmeticOverflow)?;
    let remainder = fraction.rem_euclid(SCALE);
    let increment = remainder > SCALE / 2 || (remainder == SCALE / 2 && floor >= 0);
    let result = floor
        .checked_add(i128::from(increment))
        .ok_or(SampleError::ArithmeticOverflow)?;
    checked_history(result)
}

fn checked_history(value: i128) -> Result<i128, SampleError> {
    if value.unsigned_abs() > STATE_LIMIT.unsigned_abs() {
        return Err(SampleError::ArithmeticOverflow);
    }
    Ok(value)
}

macro_rules! integer {
    ($($ty:ty),+ $(,)?) => {$(
        impl StatefulSample for $ty {
            type History = i128;
            const ZERO: i128 = 0;
            fn checked_history(value: i128) -> Result<i128, SampleError> {
                checked_history(value)
            }
            fn coefficient(value: f64) -> Result<i128, StatefulError> {
                integer_coefficient(value)
            }
            fn coefficient_value(value: i128) -> f64 {
                value.to_f64().expect("bounded coefficient") / 72_057_594_037_927_936.0
            }
            fn complement(value: i128) -> i128 {
                (1_i128 << COEFFICIENT_BITS).wrapping_sub(value)
            }
            fn stable_poles(negative_a1: i128, negative_a2: i128) -> bool {
                let unity = 1_i128 << COEFFICIENT_BITS;
                negative_a2.unsigned_abs() < unity.unsigned_abs()
                    && negative_a1.unsigned_abs() < unity.wrapping_sub(negative_a2).unsigned_abs()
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
                integer_dot(a, &[difference], &[gain])
            }
            fn weighted_from(base: i128, values: &[i128], gains: &[i128]) -> Result<i128, SampleError> {
                let mut differences = [0_i128; 4];
                let deltas = differences.get_mut(..values.len()).ok_or(SampleError::ArithmeticOverflow)?;
                for (slot, &value) in deltas.iter_mut().zip(values) {
                    *slot = value.checked_sub(base).ok_or(SampleError::ArithmeticOverflow)?;
                }
                integer_dot(base, deltas, gains)
            }
            fn weighted(values: &[i128], gains: &[i128]) -> Result<i128, SampleError> {
                integer_dot(0, values, gains)
            }
            fn dot(values: &[i128], gains: &[i128]) -> Result<i128, SampleError> {
                integer_dot(0, values, gains)
            }
        }
    )+};
}

integer!(i8, u8, i16, u16, I24, U24, i32, u32, i64, u64);
