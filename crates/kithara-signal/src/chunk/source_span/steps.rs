use std::num::NonZeroU128;

use num_traits::ToPrimitive;

use super::{
    approach::{
        Approach, Dyadic, PreparedDenominator, advance_q32, exact_ratio_f64, pow2_neg_f64,
        u128_to_f64,
    },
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
pub struct SourceSteps {
    state: State,
    transients: Transients,
}

#[derive(Clone, Copy, Debug)]
enum State {
    Rational(RationalSteps),
    Approach(ApproachSteps),
}

/// The numerator over a fixed denominator advances by addition alone, so a
/// frame costs no division while the step holds.
#[derive(Clone, Copy, Debug)]
struct RationalSteps {
    den_is_pow2: bool,
    advance: f64,
    scale: f64,
    change: i128,
    change_rest: u128,
    change_whole: u128,
    denominator: u128,
    rest: u128,
    step: u128,
    step_rest: u128,
    step_whole: u128,
    whole: u128,
}

/// Transient advances an approach cursor evaluated ahead of its frames, the
/// next one at `advances[next]`.
#[derive(Clone, Copy, Debug)]
struct Transients {
    advances: [Option<f64>; consts::TRANSIENT_BLOCK],
    next: usize,
}

/// Prepared exponential-approach cursor stepping `(whole, rest)` over a fixed
/// common denominator `D = lcm(pos(0).denominator, S.denominator)`.
#[derive(Clone, Copy, Debug)]
struct ApproachSteps {
    curve: ExponentialApproach,
    position_den: PreparedDenominator,
    step_den: PreparedDenominator,
    has_transient: bool,
    current_q: u128,
    d_scale: u128,
    linear_num: u128,
    rest: u128,
    step_num: u128,
    t_num: u128,
    whole: u128,
    q_shift: u32,
    t_bits: u32,
    elapsed_base: u64,
    frame: u64,
}

impl SourceSteps {
    pub(super) fn new(mapping: Mapping) -> Option<Self> {
        let mut transients = Transients {
            advances: [None; consts::TRANSIENT_BLOCK],
            next: consts::TRANSIENT_BLOCK,
        };
        let state = match mapping {
            Mapping::Rational(rational) => State::Rational(RationalSteps::new(rational)?),
            Mapping::Approach(mapping) => {
                let steps = ApproachSteps::new(mapping)?;
                if steps.has_transient {
                    steps.fill_transients(&mut transients, 1);
                }
                State::Approach(steps)
            }
        };
        Some(Self { state, transients })
    }

    /// The next output frame's coordinate, or `None` when it is not
    /// representable.
    #[inline(always)]
    pub fn next_step(&mut self) -> Option<SourceStep> {
        match &mut self.state {
            State::Rational(steps) => steps.next_step(),
            State::Approach(steps) => steps.next_step(&mut self.transients),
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

#[inline(always)]
fn headroom_add(rest: u128, add: u128, denominator: u128) -> (u128, u128) {
    let (sum, wrapped) = rest.overflowing_add(add);
    if wrapped || sum >= denominator {
        (sum.wrapping_sub(denominator), 1)
    } else {
        (sum, 0)
    }
}

fn div_rem_shifted_odd(adv_num: u128, denom: PreparedDenominator) -> (u128, u128) {
    if denom.odd == 1 {
        return (adv_num >> denom.shift, adv_num & denom.low_mask);
    }
    let shifted = adv_num >> denom.shift;
    let low = adv_num & denom.low_mask;
    if let (Ok(shifted_u64), Ok(den_odd_u64)) = (u64::try_from(shifted), u64::try_from(denom.odd)) {
        let whole = u128::from(shifted_u64 / den_odd_u64);
        let rem = (u128::from(shifted_u64 % den_odd_u64) << denom.shift) | low;
        return (whole, rem);
    }
    let whole = shifted / denom.odd;
    let rem = ((shifted % denom.odd) << denom.shift) | low;
    (whole, rem)
}

fn prepare_step_ratio(scale: Ratio, q_shift: u32) -> Option<Ratio> {
    let q_unit = NonZeroU128::new(1u128 << q_shift)?;
    scale.mul(Ratio::new(1, q_unit)?)
}

fn initial_advance_q(
    curve: ExponentialApproach,
    elapsed: u64,
    linear: Dyadic,
) -> Option<(bool, u32, u128)> {
    let has_transient = curve.time_constant() != 0.0 && curve.initial() != curve.target();
    let q_shift = if has_transient {
        consts::Q32_SHIFT
    } else {
        linear.bits.min(consts::Q32_SHIFT)
    };
    let transient = if has_transient {
        curve.transient_advance(elapsed.to_f64()?)?
    } else {
        0.0
    };
    let q32 = advance_q32(linear, transient)?;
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
            den_is_pow2,
            scale,
            change_rest,
            change_whole,
            denominator,
            rest,
            step,
            step_rest,
            step_whole,
            whole,
            advance: 0.0,
            change: step_change,
        };
        cursor.advance = cursor.fraction_of(step)?;
        Some(cursor)
    }

    /// A ramp changes the step by a constant every frame.
    #[inline(always)]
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

    #[inline(always)]
    fn fraction_of(&self, value: u128) -> Option<f64> {
        let value = u128_to_f64(value)?;
        Some(if self.den_is_pow2 {
            value * self.scale
        } else {
            value / self.scale
        })
    }

    #[inline(always)]
    fn next_step(&mut self) -> Option<SourceStep> {
        let fraction = if self.rest == 0 {
            0.0
        } else {
            self.fraction_of(self.rest)?
        };
        let frame = u64::try_from(self.whole).ok()?;
        let advance = self.advance;
        let (next_rest, carry) = headroom_add(self.rest, self.step_rest, self.denominator);
        // The validated frame and carry sum fits in 65 bits.
        let next_whole = (u128::from(frame) + carry).checked_add(self.step_whole)?;
        self.whole = next_whole;
        self.rest = next_rest;
        if self.change != 0 {
            self.accelerate()?;
        }
        Some(SourceStep {
            frame,
            fraction,
            advance,
        })
    }
}

impl ApproachSteps {
    fn new(mapping: Approach) -> Option<Self> {
        let t_ratio = Ratio::try_from(mapping.curve.target()).ok()?;
        let t_num = t_ratio.numerator;
        let t_bits = t_ratio.denominator.trailing_zeros();
        let linear_num = t_num.checked_mul(u128::from(mapping.elapsed))?;
        let pos_0 = mapping.ratio_at(0)?;
        let (has_transient, q_shift, current_q) = initial_advance_q(
            mapping.curve,
            mapping.elapsed,
            Dyadic {
                num: linear_num,
                bits: t_bits,
            },
        )?;

        let step_ratio = prepare_step_ratio(mapping.affine.scale, q_shift)?;
        let step_den = PreparedDenominator::new(step_ratio.denominator)?;
        let denominator_nz = Ratio::common(pos_0.denominator, step_ratio.denominator)?;
        let position_den = PreparedDenominator::new(denominator_nz)?;

        let pos_den = pos_0.denominator.get();
        let (whole, pos_rem) =
            div_rem_by_denominator(pos_0.numerator, pos_den, pos_den.is_power_of_two());
        let rest = pos_rem * (position_den.den / pos_den);
        let d_scale = position_den.den / step_den.den;

        Some(Self {
            position_den,
            step_den,
            has_transient,
            current_q,
            d_scale,
            linear_num,
            rest,
            t_num,
            whole,
            q_shift,
            t_bits,
            curve: mapping.curve,
            step_num: step_ratio.numerator,
            elapsed_base: mapping.elapsed,
            frame: 0,
        })
    }

    /// Evaluates the transient advances of output frames
    /// `start..start + TRANSIENT_BLOCK`.
    #[inline(never)]
    fn fill_transients(&self, transients: &mut Transients, start: u64) {
        let mut advances = [None; consts::TRANSIENT_BLOCK];
        for (offset, advance) in (0_u64..).zip(&mut advances) {
            *advance = start
                .checked_add(offset)
                .and_then(|frame| self.elapsed_base.checked_add(frame))
                .and_then(|elapsed| self.curve.transient_advance(elapsed.to_f64()?));
        }
        *transients = Transients { advances, next: 0 };
    }

    #[inline(always)]
    fn next_transient(&self, transients: &mut Transients) -> Option<f64> {
        if !self.has_transient {
            return Some(0.0);
        }
        if transients.next >= consts::TRANSIENT_BLOCK {
            self.fill_transients(transients, self.frame);
        }
        let advance = transients.advances[transients.next];
        transients.next += 1;
        advance
    }

    #[inline(always)]
    fn next_q(&mut self, transients: &mut Transients) -> Option<u128> {
        self.frame = self.frame.checked_add(1)?;
        // Consumed before any failure so the block stays aligned with `frame`.
        let transient = self.next_transient(transients);
        // The frame's elapsed time stays representable, as in `ratio_at`.
        self.elapsed_base.checked_add(self.frame)?;
        self.linear_num = self.linear_num.checked_add(self.t_num)?;
        let transient = transient?;
        let q32 = advance_q32(
            Dyadic {
                num: self.linear_num,
                bits: self.t_bits,
            },
            transient,
        )?;
        Some(q32 >> (consts::Q32_SHIFT - self.q_shift))
    }

    // Keep the kernel in the signal crate's speed-optimized codegen unit.
    #[inline(never)]
    fn next_step(&mut self, transients: &mut Transients) -> Option<SourceStep> {
        let next_q = self.next_q(transients)?;
        let delta_q = next_q.checked_sub(self.current_q)?;
        let adv_num = if self.step_num == 1 {
            delta_q
        } else {
            delta_q.checked_mul(self.step_num)?
        };
        let (adv_whole, adv_rem) = div_rem_shifted_odd(adv_num, self.step_den);
        let add_rest = if self.d_scale == 1 {
            adv_rem
        } else {
            adv_rem * self.d_scale
        };
        let (next_rest, carry) = headroom_add(self.rest, add_rest, self.position_den.den);
        let next_whole = self.whole.checked_add(adv_whole)?.checked_add(carry)?;

        let frame = u64::try_from(self.whole).ok()?;
        let fraction = exact_ratio_f64(self.rest, self.position_den)?;
        let advance = exact_ratio_f64(adv_num, self.step_den)?;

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
