use super::{
    super::{
        approach::{pow2_neg_f64, u128_to_f64},
        mapping::Rational,
    },
    SourceStep,
    cursor::{div_rem_by_denominator, headroom_add},
};

/// The numerator over a fixed denominator advances by addition alone, so a
/// frame costs no division while the step holds.
#[derive(Clone, Copy, Debug)]
pub(super) struct RationalSteps {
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

impl RationalSteps {
    pub(super) fn new(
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
    pub(super) fn next_step(&mut self) -> Option<SourceStep> {
        let fraction = if self.rest == 0 {
            0.0
        } else {
            self.fraction_of(self.rest)?
        };
        let frame = u64::try_from(self.whole).ok()?;
        let advance = self.advance;
        let (next_rest, carry) = headroom_add(self.rest, self.step_rest, self.denominator);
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
