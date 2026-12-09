use std::{cmp::Ordering, num::NonZeroU128};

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
            .mul(Ratio::new(u128::from(elapsed), NonZeroU128::MIN)?)?;
        let transient = self.curve.transient_advance(elapsed.to_f64()?)?;
        let correction = Ratio::try_from(transient.abs()).ok()?;
        if transient < 0.0 {
            linear.sub(correction)?.nearest_q32()
        } else {
            linear.add(correction)?.nearest_q32()
        }
    }

    pub(super) fn ratio_at(self, frame: u64) -> Option<Ratio> {
        let elapsed = self.elapsed.checked_add(frame)?;
        self.affine
            .apply(self.origin.add(self.advance_at(elapsed)?)?)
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
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Dyadic {
    pub(super) num: u128,
    pub(super) bits: u32,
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

#[derive(Clone, Copy)]
enum TransientSign {
    Add,
    Subtract,
}

#[cold]
#[inline(never)]
fn wide_u128_to_f64(value: u128) -> Option<f64> {
    value.to_f64()
}

#[inline(always)]
pub(super) fn u128_to_f64(value: u128) -> Option<f64> {
    let Ok(small) = u64::try_from(value) else {
        return wide_u128_to_f64(value);
    };
    small.to_f64()
}

pub(super) fn pow2_neg_f64(shift: u32) -> f64 {
    f64::from_bits(u64::from(consts::F64_EXP_BIAS - shift) << consts::F64_MANTISSA_BITS)
}

/// Decodes a strictly positive normal `f64` directly into reduced dyadic form
/// `(numerator, den_bits)` representing `numerator / 2^den_bits`.
pub(super) fn decode_positive_dyadic(value: f64) -> Option<(u128, u32)> {
    const EXP_MASK: u32 = 0x7ff;
    const SIGN_SHIFT: u32 = u64::BITS - 1;
    const MANTISSA_BITS: u32 = consts::F64_MANTISSA_BITS;
    const IMPLICIT_BIT: u64 = 1u64 << MANTISSA_BITS;
    const MANTISSA_MASK: u64 = IMPLICIT_BIT - 1;
    const DECODE_BIAS: u32 = consts::F64_EXP_BIAS + MANTISSA_BITS;
    const MAX_POS_EXP: u32 = u128::BITS - 1 - MANTISSA_BITS;

    let bits = value.to_bits();
    if (bits >> SIGN_SHIFT) != 0 {
        return None;
    }
    let raw_exp = u32::try_from((bits >> MANTISSA_BITS) & u64::from(EXP_MASK)).ok()?;
    if raw_exp == 0 || raw_exp == EXP_MASK {
        return None;
    }
    let mantissa = IMPLICIT_BIT | (bits & MANTISSA_MASK);
    if raw_exp < DECODE_BIAS {
        let neg_exp = DECODE_BIAS - raw_exp;
        let reduction = mantissa.trailing_zeros().min(neg_exp);
        let den_bits = neg_exp - reduction;
        if den_bits >= u128::BITS {
            return None;
        }
        Some((u128::from(mantissa >> reduction), den_bits))
    } else {
        let pos_exp = raw_exp - DECODE_BIAS;
        if pos_exp > MAX_POS_EXP {
            return None;
        }
        Some((u128::from(mantissa) << pos_exp, 0))
    }
}

/// Rounds dyadic `numerator / 2^den_bits` to the nearest Q32 lattice point,
/// breaking exact midpoints upward.
pub(super) fn nearest_q32_dyadic(numerator: u128, den_bits: u32) -> Option<u128> {
    if den_bits <= consts::Q32_SHIFT {
        let shift = consts::Q32_SHIFT - den_bits;
        if numerator.leading_zeros() < shift {
            return None;
        }
        Some(numerator << shift)
    } else {
        let shift = den_bits - consts::Q32_SHIFT;
        let half_bit = (numerator >> (shift - 1)) & 1;
        Some((numerator >> shift) + half_bit)
    }
}

fn apply_sign(first: u128, second: u128, sign: TransientSign) -> Option<u128> {
    match sign {
        TransientSign::Add => first.checked_add(second),
        TransientSign::Subtract => first.checked_sub(second),
    }
}

fn combine_dyadic(linear: Dyadic, correction: Dyadic, sign: TransientSign) -> Option<Dyadic> {
    match linear.bits.cmp(&correction.bits) {
        Ordering::Equal => Some(Dyadic {
            num: apply_sign(linear.num, correction.num, sign)?,
            bits: linear.bits,
        }),
        Ordering::Greater => {
            let shift = linear.bits - correction.bits;
            if correction.num.leading_zeros() < shift {
                return None;
            }
            Some(Dyadic {
                num: apply_sign(linear.num, correction.num << shift, sign)?,
                bits: linear.bits,
            })
        }
        Ordering::Less => {
            let shift = correction.bits - linear.bits;
            if linear.num.leading_zeros() < shift {
                return None;
            }
            Some(Dyadic {
                num: apply_sign(linear.num << shift, correction.num, sign)?,
                bits: correction.bits,
            })
        }
    }
}

/// Combines linear dyadic advance `linear.num / 2^linear.bits` with signed
/// finite `transient` and rounds ties-upward to Q32 units.
#[inline(always)]
pub(super) fn advance_q32(linear: Dyadic, transient: f64) -> Option<u128> {
    if transient == 0.0 {
        return nearest_q32_dyadic(linear.num, linear.bits);
    }
    let (c_num, c_bits) = decode_positive_dyadic(transient.abs())?;
    let cancel = linear.num.trailing_zeros().min(linear.bits);
    let reduced_linear = Dyadic {
        num: linear.num >> cancel,
        bits: linear.bits - cancel,
    };
    let correction = Dyadic {
        num: c_num,
        bits: c_bits,
    };
    let sign = if transient < 0.0 {
        TransientSign::Subtract
    } else {
        TransientSign::Add
    };
    let combined = combine_dyadic(reduced_linear, correction, sign)?;
    nearest_q32_dyadic(combined.num, combined.bits)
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
    let common = divisor(num, denom.odd);
    if common == 1 {
        Some(u128_to_f64(num)? / denom.scale)
    } else {
        Some(u128_to_f64(num / common)? / u128_to_f64(denom.den / common)?)
    }
}
