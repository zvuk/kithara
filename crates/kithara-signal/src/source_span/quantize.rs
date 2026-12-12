use std::cmp::Ordering;

use crate::consts;

#[derive(Clone, Copy, Debug)]
pub(super) struct Dyadic {
    pub(super) num: u128,
    pub(super) bits: u32,
}

#[derive(Clone, Copy, Debug)]
enum TransientSign {
    Add,
    Subtract,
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
pub(super) const fn nearest_q32_dyadic(numerator: u128, den_bits: u32) -> Option<u128> {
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

const fn apply_sign(first: u128, second: u128, sign: TransientSign) -> Option<u128> {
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

/// A signed correction against integer linear advances, retaining the
/// combined-numerator bound before rounding to the Q32 lattice.
#[derive(Clone, Copy, Debug)]
pub(super) struct IntegerCorrection(Correction);

#[derive(Clone, Copy, Debug)]
enum Correction {
    Q32 {
        magnitude: u64,
        lower: u64,
        upper: u128,
        sign: TransientSign,
    },
    Split {
        offset: u128,
        lower: u128,
        upper: u128,
        fraction: u32,
        sign: TransientSign,
    },
}

impl IntegerCorrection {
    #[inline(always)]
    pub(super) fn new(transient: f64) -> Option<Self> {
        if transient == 0.0 {
            return Some(Self(Correction::Q32 {
                magnitude: 0,
                lower: 0,
                upper: u128::MAX >> consts::Q32_SHIFT,
                sign: TransientSign::Add,
            }));
        }
        let (num, bits) = decode_positive_dyadic(transient.abs())?;
        let sign = if transient < 0.0 {
            TransientSign::Subtract
        } else {
            TransientSign::Add
        };
        if bits >= consts::Q32_SHIFT {
            let small = u64::try_from(num).ok()?;
            let whole = small.checked_shr(bits).unwrap_or(0);
            let shift = bits - consts::Q32_SHIFT;
            let round = shift > 0
                && small.checked_shr(shift - 1).unwrap_or(0) & 1 != 0
                && (matches!(sign, TransientSign::Add) || small.trailing_zeros() < shift - 1);
            let magnitude = small.checked_shr(shift).unwrap_or(0) + u64::from(round);
            let (lower, upper) = match sign {
                TransientSign::Add => (0, (u128::MAX >> bits) - u128::from(whole)),
                TransientSign::Subtract => (
                    whole + u64::from(small.trailing_zeros() < bits),
                    u128::MAX >> bits,
                ),
            };
            return Some(Self(Correction::Q32 {
                magnitude,
                lower,
                upper,
                sign,
            }));
        }
        let whole = num >> bits;
        let rest = num & ((1_u128 << bits) - 1);
        let (offset, fraction, lower, upper) = match sign {
            TransientSign::Add => (whole, rest, 0, (u128::MAX - num) >> bits),
            TransientSign::Subtract => {
                let ceiling = whole + u128::from(rest != 0);
                let fraction = if rest == 0 {
                    0
                } else {
                    (1_u128 << bits) - rest
                };
                (ceiling, fraction, ceiling, u128::MAX >> bits)
            }
        };
        let fraction = u32::try_from(fraction << (consts::Q32_SHIFT - bits)).ok()?;
        Some(Self(Correction::Split {
            offset,
            lower,
            upper,
            fraction,
            sign,
        }))
    }

    #[inline(always)]
    pub(super) fn apply(&self, num: u128) -> Option<u128> {
        match &self.0 {
            Correction::Q32 {
                magnitude,
                lower,
                upper,
                sign,
            } => {
                if num < u128::from(*lower) || num > *upper {
                    return None;
                }
                let linear = num << consts::Q32_SHIFT;
                Some(match sign {
                    TransientSign::Add => linear + u128::from(*magnitude),
                    TransientSign::Subtract => linear - u128::from(*magnitude),
                })
            }
            Correction::Split {
                offset,
                lower,
                upper,
                fraction,
                sign,
            } => {
                if num < *lower || num > *upper {
                    return None;
                }
                let base = match sign {
                    TransientSign::Add => num + offset,
                    TransientSign::Subtract => num - offset,
                };
                if base > u128::MAX >> consts::Q32_SHIFT {
                    return None;
                }
                Some((base << consts::Q32_SHIFT) | u128::from(*fraction))
            }
        }
    }
}

/// Combines linear dyadic advance `linear.num / 2^linear.bits` with signed
/// finite `transient` and rounds ties-upward to Q32 units.
#[inline(always)]
pub(super) fn advance_q32(linear: Dyadic, transient: f64) -> Option<u128> {
    if linear.bits == 0 {
        return IntegerCorrection::new(transient)?.apply(linear.num);
    }
    if transient == 0.0 {
        return nearest_q32_dyadic(linear.num, linear.bits);
    }
    let (c_num, c_bits) = decode_positive_dyadic(transient.abs())?;
    let reduced_linear = if linear.bits > c_bits {
        let cancel = linear.num.trailing_zeros().min(linear.bits - c_bits);
        Dyadic {
            num: linear.num >> cancel,
            bits: linear.bits - cancel,
        }
    } else {
        linear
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
