use std::num::{NonZeroU64, NonZeroU128};

use num_traits::ToPrimitive;

use super::{
    super::{
        approach::{Approach, PreparedDenominator, exact_ratio_f64},
        mapping::Mapping,
        quantize::{Dyadic, advance_q32},
        ratio::Ratio,
    },
    rational::RationalSteps,
    transients::Transients,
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
    pub(in super::super) fn new(mapping: Mapping) -> Option<Self> {
        let mut transients = Transients::default();
        let state = match mapping {
            Mapping::Rational(rational) => State::Rational(RationalSteps::new(rational)?),
            Mapping::Approach(mapping) => {
                let steps = ApproachSteps::new(mapping)?;
                if steps.has_transient {
                    transients.fill(steps.curve, steps.elapsed_base, NonZeroU64::MIN);
                }
                State::Approach(steps)
            }
        };
        Some(Self { state, transients })
    }

    /// Writes consecutive coordinates, returning the number written. Stops on
    /// the first unrepresentable step, consuming that failed call exactly as
    /// [`Self::next_step`] does; the unwritten suffix remains unchanged.
    #[inline(always)]
    pub fn fill(&mut self, output: &mut [SourceStep]) -> usize {
        match &mut self.state {
            State::Rational(steps) => fill_steps(output, || steps.next_step()),
            State::Approach(steps) => {
                let q32 = 1_u128 << consts::Q32_SHIFT;
                if steps.step_den.den == q32 && steps.position_den.den == q32 && steps.step_num == 1
                {
                    if steps.t_bits == 0 && steps.t_num == 1 && steps.has_transient {
                        fill_steps(output, || steps.advance::<true, true>(&mut self.transients))
                    } else {
                        fill_steps(output, || {
                            steps.advance::<false, true>(&mut self.transients)
                        })
                    }
                } else {
                    fill_steps(output, || {
                        steps.advance::<false, false>(&mut self.transients)
                    })
                }
            }
        }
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

#[inline(always)]
fn fill_steps(output: &mut [SourceStep], mut next: impl FnMut() -> Option<SourceStep>) -> usize {
    for (index, step) in output.iter_mut().enumerate() {
        let Some(value) = next() else {
            return index;
        };
        *step = value;
    }
    output.len()
}

pub(super) const fn div_rem_by_denominator(
    value: u128,
    denominator: u128,
    den_is_pow2: bool,
) -> (u128, u128) {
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
pub(super) const fn headroom_add(rest: u128, add: u128, denominator: u128) -> (u128, u128) {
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
    let (whole, rem) = div_rem_odd(shifted, denom.odd);
    (whole, (rem << denom.shift) | low)
}

#[cold]
#[inline(never)]
fn div_rem_odd(value: u128, denominator: u128) -> (u128, u128) {
    if let (Ok(value), Ok(denominator)) = (u64::try_from(value), u64::try_from(denominator)) {
        return (
            u128::from(value / denominator),
            u128::from(value % denominator),
        );
    }
    (value / denominator, value % denominator)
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

    #[inline(always)]
    fn advance<const UNIT_TARGET: bool, const Q32_LATTICE: bool>(
        &mut self,
        transients: &mut Transients,
    ) -> Option<SourceStep> {
        let next_q = self.next_q::<UNIT_TARGET>(transients)?;
        let delta_q = next_q.checked_sub(self.current_q)?;
        let (step_den, position_den, step_num, d_scale) = if Q32_LATTICE {
            let denominator =
                PreparedDenominator::new(NonZeroU128::new(1_u128 << consts::Q32_SHIFT)?)?;
            (denominator, denominator, 1, 1)
        } else {
            (
                self.step_den,
                self.position_den,
                self.step_num,
                self.d_scale,
            )
        };
        let rest = if Q32_LATTICE {
            self.rest & step_den.low_mask
        } else {
            self.rest
        };
        let adv_num = if step_num == 1 {
            delta_q
        } else {
            delta_q.checked_mul(step_num)?
        };
        let (adv_whole, adv_rem) = div_rem_shifted_odd(adv_num, step_den);
        let add_rest = if d_scale == 1 {
            adv_rem
        } else {
            adv_rem * d_scale
        };
        let (next_rest, carry) = headroom_add(rest, add_rest, position_den.den);
        let frame = u64::try_from(self.whole).ok()?;
        let next_whole = (u128::from(frame) + carry).checked_add(adv_whole)?;
        let fraction = exact_ratio_f64(rest, position_den)?;
        let advance = exact_ratio_f64(adv_num, step_den)?;

        self.whole = next_whole;
        self.rest = next_rest;
        self.current_q = next_q;
        Some(SourceStep {
            frame,
            fraction,
            advance,
        })
    }

    #[inline(always)]
    fn next_q<const UNIT_TARGET: bool>(&mut self, transients: &mut Transients) -> Option<u128> {
        self.frame = self.frame.checked_add(1)?;
        // Consumed before any failure so the block stays aligned with `frame`.
        let transient = if self.has_transient {
            transients.take(self.curve, self.elapsed_base, NonZeroU64::new(self.frame)?)
        } else {
            Some(0.0)
        };
        // The frame's elapsed time stays representable, as in `ratio_at`.
        let elapsed = self.elapsed_base.checked_add(self.frame)?;
        self.linear_num = if UNIT_TARGET {
            u128::from(elapsed)
        } else {
            self.linear_num.checked_add(self.t_num)?
        };
        let transient = transient?;
        let q32 = if UNIT_TARGET {
            transients.integer_advance(elapsed, transient)?
        } else {
            advance_q32(
                Dyadic {
                    num: self.linear_num,
                    bits: self.t_bits,
                },
                transient,
            )?
        };
        let q_shift = if UNIT_TARGET {
            consts::Q32_SHIFT
        } else {
            self.q_shift
        };
        Some(q32 >> (consts::Q32_SHIFT - q_shift))
    }

    #[inline(never)]
    fn next_step(&mut self, transients: &mut Transients) -> Option<SourceStep> {
        self.advance::<false, false>(transients)
    }
}
