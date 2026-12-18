use std::num::NonZeroU128;

use num_traits::ToPrimitive;

use super::{
    affine::Affine,
    ratio::{Ratio, divisor},
};
use crate::{ExponentialApproach, consts};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct Approach {
    pub(super) curve: ExponentialApproach,
    pub(super) elapsed: u64,
    pub(super) origin: Ratio,
    pub(super) affine: Affine,
}

impl Approach {
    pub(super) fn advance_at(self, elapsed: u64) -> Option<Ratio> {
        let linear = Ratio::try_from(self.curve.target())
            .ok()?
            .checked_mul(Ratio::new(u128::from(elapsed), NonZeroU128::MIN)?)?;
        let transient = self.curve.transient_advance(elapsed.to_f64()?)?;
        let correction = Ratio::try_from(transient.abs()).ok()?;
        if transient < 0.0 {
            linear.checked_sub(correction)?.nearest_q32()
        } else {
            linear.checked_add(correction)?.nearest_q32()
        }
    }

    pub(super) fn followed_by(self, next: Self, frames: u64) -> Option<Self> {
        if self.curve != next.curve
            || self.origin != next.origin
            || self.affine != next.affine
            || self.elapsed.checked_add(frames)? != next.elapsed
        {
            return None;
        }
        Some(self)
    }

    pub(super) fn ratio_at(self, frame: u64) -> Option<Ratio> {
        let elapsed = self.elapsed.checked_add(frame)?;
        self.affine
            .apply(self.origin.checked_add(self.advance_at(elapsed)?)?)
    }

    pub(super) fn sliced(self, start: u64) -> Option<Self> {
        Some(Self {
            elapsed: self.elapsed.checked_add(start)?,
            ..self
        })
    }

    pub(super) fn transformed(self, affine: Affine) -> Option<Self> {
        Some(Self {
            affine: self.affine.then(affine)?,
            ..self
        })
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) struct PreparedDenominator {
    pub(super) scale: f64,
    pub(super) den: u128,
    /// `2^shift - 1`, selecting the remainder below the power-of-two factor.
    pub(super) low_mask: u128,
    pub(super) odd: u128,
    pub(super) shift: u32,
}

impl PreparedDenominator {
    #[inline(always)]
    pub(super) fn new(den: NonZeroU128) -> Option<Self> {
        let den = den.get();
        let shift = den.trailing_zeros();
        let odd = den >> shift;
        let scale = if odd == 1 {
            pow2_neg_f64(shift)
        } else {
            u128_to_f64(den)?
        };
        Some(Self {
            scale,
            den,
            low_mask: (1u128 << shift) - 1,
            odd,
            shift,
        })
    }
}

#[cold]
#[inline(never)]
fn wide_u128_to_f64(value: u128) -> Option<f64> {
    value.to_f64()
}

#[inline(always)]
pub(super) fn u128_to_f64(value: u128) -> Option<f64> {
    let Ok(small) = i64::try_from(value) else {
        return wide_u128_to_f64(value);
    };
    small.to_f64()
}

pub(super) fn pow2_neg_f64(shift: u32) -> f64 {
    f64::from_bits(u64::from(consts::F64_EXP_BIAS - shift) << consts::F64_MANTISSA_BITS)
}

/// Converts `num / denom.den` (`den = odd * 2^shift`) to the exact `f64` bit
/// pattern of the reduced coprime quotient `(num / g).to_f64() / (den / g).to_f64()`.
#[inline(always)]
pub(super) fn exact_ratio_f64(num: u128, denom: PreparedDenominator) -> Option<f64> {
    const EXACT_INT_LIMIT: u128 = 1u128 << f64::MANTISSA_DIGITS;
    if denom.odd == 1 {
        return Some(u128_to_f64(num)? * denom.scale);
    }
    if num == 0 {
        return Some(0.0);
    }
    if denom.odd < EXACT_INT_LIMIT && (num >> num.trailing_zeros()) < EXACT_INT_LIMIT {
        return Some(u128_to_f64(num)? / denom.scale);
    }
    reduced_ratio_f64(num, denom)
}

#[cold]
#[inline(never)]
fn reduced_ratio_f64(num: u128, denom: PreparedDenominator) -> Option<f64> {
    let common = divisor(num, denom.odd);
    if common == 1 {
        Some(u128_to_f64(num)? / denom.scale)
    } else {
        Some(u128_to_f64(num / common)? / u128_to_f64(denom.den / common)?)
    }
}
