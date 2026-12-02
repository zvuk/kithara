use std::num::NonZeroU128;

use num_traits::ToPrimitive;

use super::{
    approach::{Approach, advance_q32, exact_ratio_f64, pow2_neg_f64, u128_to_f64},
    mapping::{Mapping, Rational},
    ratio::Ratio,
};
use crate::{ExponentialApproach, consts};

/// One output frame's exact source coordinate: the decoded-source frame it
/// falls in, the fraction past that frame, and the source advance to the next
/// output frame.
#[derive(Clone, Copy, Debug, PartialEq)]
#[non_exhaustive]
pub struct SourceStep {
    pub frame: u64,
    pub fraction: f64,
    pub advance: f64,
}

/// The source coordinate of each output frame of a span, in output order.
#[derive(Clone, Copy, Debug)]
pub struct SourceSteps(State);

#[derive(Clone, Copy, Debug)]
enum State {
    Rational(RationalSteps),
    Approach(ApproachSteps),
}

/// The numerator over a fixed denominator advances by addition alone, so a
/// frame costs no division while the step holds.
#[derive(Clone, Copy, Debug)]
struct RationalSteps {
    whole: u128,
    rest: u128,
    denominator: u128,
    den_is_pow2: bool,
    scale: f64,
    step: u128,
    step_whole: u128,
    step_rest: u128,
    advance: f64,
    change: i128,
    change_whole: u128,
    change_rest: u128,
}

/// Prepared exponential-approach cursor stepping `(whole, rest)` over a fixed
/// common denominator `D = lcm(pos(0).denominator, S.denominator)`.
#[derive(Clone, Copy, Debug)]
struct ApproachSteps {
    curve: ExponentialApproach,
    elapsed_base: u64,
    frame: u64,
    t_num: u128,
    t_bits: u32,
    has_transient: bool,
    q_shift: u32,
    linear_num: u128,
    current_q: u128,
    whole: u128,
    rest: u128,
    denominator: u128,
    den_odd: u128,
    den_scale: f64,
    step_num: u128,
    step_den_odd: u128,
    step_shift: u32,
    step_scale: f64,
    d_scale: u128,
}

impl SourceSteps {
    pub(super) fn new(mapping: Mapping) -> Option<Self> {
        Some(Self(match mapping {
            Mapping::Rational(rational) => State::Rational(RationalSteps::new(rational)?),
            Mapping::Approach(mapping) => State::Approach(ApproachSteps::new(mapping)?),
        }))
    }

    /// The next output frame's coordinate, or `None` when it is not
    /// representable.
    pub fn next_step(&mut self) -> Option<SourceStep> {
        match &mut self.0 {
            State::Rational(steps) => steps.next_step(),
            State::Approach(steps) => steps.next_step(),
        }
    }
}

fn div_rem_by_denominator(value: u128, denominator: u128, den_is_pow2: bool) -> (u128, u128) {
    if value == 0 {
        (0, 0)
    } else if den_is_pow2 {
        (
            value >> denominator.trailing_zeros(),
            value & (denominator - 1),
        )
    } else {
        (value / denominator, value % denominator)
    }
}

fn headroom_add(rest: u128, add: u128, denominator: u128) -> (u128, u128) {
    let headroom = denominator - rest;
    if add >= headroom {
        (add - headroom, 1)
    } else {
        (rest + add, 0)
    }
}

fn div_rem_shifted_odd(adv_num: u128, den_odd: u128, shift: u32) -> (u128, u128) {
    let low_mask = (1u128 << shift) - 1;
    if den_odd == 1 {
        return (adv_num >> shift, adv_num & low_mask);
    }
    let shifted = adv_num >> shift;
    let low = adv_num & low_mask;
    if let (Ok(shifted_u64), Ok(den_odd_u64)) = (u64::try_from(shifted), u64::try_from(den_odd)) {
        let whole = u128::from(shifted_u64 / den_odd_u64);
        let rem = (u128::from(shifted_u64 % den_odd_u64) << shift) | low;
        return (whole, rem);
    }
    let whole = shifted / den_odd;
    let rem = ((shifted % den_odd) << shift) | low;
    (whole, rem)
}

fn prepare_denominator(den: NonZeroU128) -> Option<(u128, u128, u32, f64)> {
    let value = den.get();
    let shift = value.trailing_zeros();
    let odd = value >> shift;
    let scale = if odd == 1 {
        pow2_neg_f64(shift)
    } else {
        u128_to_f64(value)?
    };
    Some((value, odd, shift, scale))
}

fn prepare_step_ratio(scale: Ratio, q_shift: u32) -> Option<Ratio> {
    let q_unit = NonZeroU128::new(1u128 << q_shift)?;
    scale.mul(Ratio::new(1, q_unit)?)
}

fn initial_advance_q(
    curve: ExponentialApproach,
    elapsed: u64,
    linear_num: u128,
    t_bits: u32,
) -> Option<(bool, u32, u128)> {
    let has_transient = curve.time_constant() != 0.0 && curve.initial() != curve.target();
    let q_shift = if has_transient {
        consts::Q32_SHIFT
    } else {
        t_bits.min(consts::Q32_SHIFT)
    };
    let transient = if has_transient {
        curve.transient_advance(elapsed.to_f64()?)?
    } else {
        0.0
    };
    let q32 = advance_q32(linear_num, t_bits, transient)?;
    Some((has_transient, q_shift, q32 >> (consts::Q32_SHIFT - q_shift)))
}

impl RationalSteps {
    fn new(
        Rational {
            numerator,
            denominator,
            step,
            step_change,
        }: Rational,
    ) -> Option<Self> {
        let denominator = denominator.get();
        let den_is_pow2 = denominator.is_power_of_two();
        let scale = if den_is_pow2 {
            pow2_neg_f64(denominator.trailing_zeros())
        } else {
            u128_to_f64(denominator)?
        };
        let (whole, rest) = div_rem_by_denominator(numerator, denominator, den_is_pow2);
        let (step_whole, step_rest) = div_rem_by_denominator(step, denominator, den_is_pow2);
        let (change_whole, change_rest) =
            div_rem_by_denominator(step_change.unsigned_abs(), denominator, den_is_pow2);
        let mut cursor = Self {
            whole,
            rest,
            denominator,
            den_is_pow2,
            scale,
            step,
            step_whole,
            step_rest,
            advance: 0.0,
            change: step_change,
            change_whole,
            change_rest,
        };
        cursor.advance = cursor.fraction_of(step)?;
        Some(cursor)
    }

    fn fraction_of(&self, value: u128) -> Option<f64> {
        let value = u128_to_f64(value)?;
        Some(if self.den_is_pow2 {
            value * self.scale
        } else {
            value / self.scale
        })
    }

    fn next_step(&mut self) -> Option<SourceStep> {
        let fraction = if self.rest == 0 {
            0.0
        } else {
            self.fraction_of(self.rest)?
        };
        let item = SourceStep {
            frame: u64::try_from(self.whole).ok()?,
            fraction,
            advance: self.advance,
        };
        self.whole = self.whole.checked_add(self.step_whole)?;
        let (next_rest, carry) = headroom_add(self.rest, self.step_rest, self.denominator);
        self.rest = next_rest;
        if carry != 0 {
            self.whole = self.whole.checked_add(1)?;
        }
        if self.change != 0 {
            self.accelerate()?;
        }
        Some(item)
    }

    /// A ramp changes the step by a constant every frame.
    fn accelerate(&mut self) -> Option<()> {
        let change = self.change.unsigned_abs();
        if self.change < 0 {
            self.step = self.step.checked_sub(change)?;
            self.step_whole -= self.change_whole;
            if self.step_rest >= self.change_rest {
                self.step_rest -= self.change_rest;
            } else {
                self.step_whole -= 1;
                self.step_rest += self.denominator - self.change_rest;
            }
        } else {
            self.step = self.step.checked_add(change)?;
            self.step_whole += self.change_whole;
            let (next_rest, carry) =
                headroom_add(self.step_rest, self.change_rest, self.denominator);
            self.step_rest = next_rest;
            self.step_whole += carry;
        }
        self.advance = self.fraction_of(self.step)?;
        Some(())
    }
}

impl ApproachSteps {
    fn new(mapping: Approach) -> Option<Self> {
        let t_ratio = Ratio::try_from(mapping.curve.target()).ok()?;
        let t_num = t_ratio.numerator;
        let t_bits = t_ratio.denominator.trailing_zeros();
        let linear_num = t_num.checked_mul(u128::from(mapping.elapsed))?;
        let pos_0 = mapping.ratio_at(0)?;
        let (has_transient, q_shift, current_q) =
            initial_advance_q(mapping.curve, mapping.elapsed, linear_num, t_bits)?;

        let step_ratio = prepare_step_ratio(mapping.affine.scale, q_shift)?;
        let (step_den, step_den_odd, step_shift, step_scale) =
            prepare_denominator(step_ratio.denominator)?;

        let denominator_nz = Ratio::common(pos_0.denominator, step_ratio.denominator)?;
        let (denominator, den_odd, _, den_scale) = prepare_denominator(denominator_nz)?;

        let pos_den = pos_0.denominator.get();
        let (whole, pos_rem) =
            div_rem_by_denominator(pos_0.numerator, pos_den, pos_den.is_power_of_two());
        let rest = pos_rem * (denominator / pos_den);
        let d_scale = denominator / step_den;

        Some(Self {
            curve: mapping.curve,
            elapsed_base: mapping.elapsed,
            frame: 0,
            t_num,
            t_bits,
            has_transient,
            q_shift,
            linear_num,
            current_q,
            whole,
            rest,
            denominator,
            den_odd,
            den_scale,
            step_num: step_ratio.numerator,
            step_den_odd,
            step_shift,
            step_scale,
            d_scale,
        })
    }

    fn next_q(&mut self) -> Option<u128> {
        self.frame = self.frame.checked_add(1)?;
        let elapsed = self.elapsed_base.checked_add(self.frame)?;
        self.linear_num = self.linear_num.checked_add(self.t_num)?;
        let transient = if self.has_transient {
            self.curve.transient_advance(elapsed.to_f64()?)?
        } else {
            0.0
        };
        let q32 = advance_q32(self.linear_num, self.t_bits, transient)?;
        Some(q32 >> (consts::Q32_SHIFT - self.q_shift))
    }

    fn next_step(&mut self) -> Option<SourceStep> {
        let next_q = self.next_q()?;
        let delta_q = next_q.checked_sub(self.current_q)?;
        let adv_num = if self.step_num == 1 {
            delta_q
        } else {
            delta_q.checked_mul(self.step_num)?
        };
        let (adv_whole, adv_rem) = div_rem_shifted_odd(adv_num, self.step_den_odd, self.step_shift);
        let add_rest = if self.d_scale == 1 {
            adv_rem
        } else {
            adv_rem * self.d_scale
        };
        let (next_rest, carry) = headroom_add(self.rest, add_rest, self.denominator);
        let next_whole = self.whole.checked_add(adv_whole)?.checked_add(carry)?;

        let frame = u64::try_from(self.whole).ok()?;
        let fraction = exact_ratio_f64(self.rest, self.denominator, self.den_odd, self.den_scale)?;
        let step_den = self.step_den_odd << self.step_shift;
        let advance = exact_ratio_f64(adv_num, step_den, self.step_den_odd, self.step_scale)?;

        self.whole = next_whole;
        self.rest = next_rest;
        self.current_q = next_q;
        Some(SourceStep {
            frame,
            fraction,
            advance,
        })
    }
}
