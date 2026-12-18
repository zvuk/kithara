use std::{cmp::Ordering, num::NonZeroU128};

use num_traits::{ToPrimitive, float::FloatCore};

/// A nonnegative fraction with coprime numerator and denominator.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Ratio {
    pub(super) numerator: u128,
    pub(super) denominator: NonZeroU128,
}

/// Greatest common divisor by Stein's binary algorithm: `u128` has no hardware
/// division, so shifts and subtractions replace Euclid's remainder loop.
pub(super) fn divisor(first: u128, second: u128) -> u128 {
    if first == 0 {
        return second;
    }
    if second == 0 {
        return first;
    }
    if first.is_power_of_two() || second.is_power_of_two() {
        return 1u128 << first.trailing_zeros().min(second.trailing_zeros());
    }
    let shift = first.trailing_zeros().min(second.trailing_zeros());
    let mut odd = first >> first.trailing_zeros();
    let mut rest = second;
    loop {
        rest >>= rest.trailing_zeros();
        if odd > rest {
            (odd, rest) = (rest, odd);
        }
        rest -= odd;
        if rest == 0 {
            return odd << shift;
        }
    }
}

fn quotient(numerator: u128, denominator: NonZeroU128) -> u128 {
    if denominator.is_power_of_two() {
        numerator >> denominator.trailing_zeros()
    } else {
        numerator / denominator
    }
}

impl Ratio {
    /// Unit ratio `1/1`.
    pub const ONE: Self = Self {
        numerator: 1,
        denominator: NonZeroU128::MIN,
    };

    /// Builds a reduced nonnegative ratio.
    #[must_use]
    pub fn new(numerator: u128, denominator: NonZeroU128) -> Option<Self> {
        let common = NonZeroU128::new(divisor(numerator, denominator.get()))?;
        Some(Self {
            numerator: quotient(numerator, common),
            denominator: NonZeroU128::new(quotient(denominator.get(), common))?,
        })
    }

    /// Converts both parts to `f64` when they fit.
    #[must_use]
    pub fn as_f64(self) -> Option<f64> {
        Some(self.numerator.to_f64()? / self.denominator.get().to_f64()?)
    }

    /// Scales this ratio onto `denominator` when it divides evenly.
    #[must_use]
    pub fn at(self, denominator: NonZeroU128) -> Option<u128> {
        if !denominator.get().is_multiple_of(self.denominator.get()) {
            return None;
        }
        self.numerator
            .checked_mul(quotient(denominator.get(), self.denominator))
    }

    /// Adds two ratios over a shared reduced denominator.
    #[must_use]
    pub fn checked_add(self, other: Self) -> Option<Self> {
        if other.numerator == 0 {
            return Some(self);
        }
        if self.numerator == 0 {
            return Some(other);
        }
        self.combine(other, u128::checked_add)
    }

    /// Multiplies two ratios with exact cancellation before widening.
    #[must_use]
    pub fn checked_mul(self, other: Self) -> Option<Self> {
        if self.numerator == 0 || other.numerator == 0 {
            return Self::new(0, NonZeroU128::MIN);
        }
        if self.numerator == self.denominator.get() {
            return Some(other);
        }
        if other.numerator == other.denominator.get() {
            return Some(self);
        }
        let first_den = self.denominator.get();
        let other_den = other.denominator.get();
        if first_den.is_power_of_two() && other_den.is_power_of_two() {
            let first_bits = first_den.trailing_zeros();
            let other_bits = other_den.trailing_zeros();
            let cancel_first = self.numerator.trailing_zeros().min(other_bits);
            let cancel_other = other.numerator.trailing_zeros().min(first_bits);
            let exp = (first_bits - cancel_other) + (other_bits - cancel_first);
            if exp >= u128::BITS {
                return None;
            }
            return Some(Self {
                numerator: (self.numerator >> cancel_first)
                    .checked_mul(other.numerator >> cancel_other)?,
                denominator: NonZeroU128::new(1u128 << exp)?,
            });
        }
        let first = NonZeroU128::new(divisor(self.numerator, other_den))?;
        let second = NonZeroU128::new(divisor(other.numerator, first_den))?;
        Some(Self {
            numerator: quotient(self.numerator, first)
                .checked_mul(quotient(other.numerator, second))?,
            denominator: NonZeroU128::new(
                quotient(first_den, second).checked_mul(quotient(other_den, first))?,
            )?,
        })
    }

    /// Subtracts two ratios over a shared reduced denominator.
    #[must_use]
    pub fn checked_sub(self, other: Self) -> Option<Self> {
        if other.numerator == 0 {
            return Some(self);
        }
        self.combine(other, u128::checked_sub)
    }

    /// Combines coprime fractions over their least common denominator. Only the
    /// shared factor of the denominators can divide the combined numerator, so
    /// the result is reduced by a divisor of that factor instead of the whole
    /// common denominator.
    fn combine(self, other: Self, numerator: fn(u128, u128) -> Option<u128>) -> Option<Self> {
        let first_den = self.denominator.get();
        let other_den = other.denominator.get();
        if first_den.is_power_of_two() && other_den.is_power_of_two() {
            return self.combine_dyadic(other, numerator);
        }
        if first_den == other_den {
            return self.combine_same_den(other, numerator);
        }
        let shared = NonZeroU128::new(divisor(first_den, other_den))?;
        let combined = numerator(
            self.numerator.checked_mul(quotient(other_den, shared))?,
            other.numerator.checked_mul(quotient(first_den, shared))?,
        )?;
        if combined == 0 {
            return Self::new(0, NonZeroU128::MIN);
        }
        let reduction = NonZeroU128::new(divisor(combined, shared.get()))?;
        Some(Self {
            numerator: quotient(combined, reduction),
            denominator: NonZeroU128::new(
                quotient(first_den, shared).checked_mul(quotient(other_den, reduction))?,
            )?,
        })
    }

    fn combine_dyadic(
        self,
        other: Self,
        numerator: fn(u128, u128) -> Option<u128>,
    ) -> Option<Self> {
        let first_bits = self.denominator.trailing_zeros();
        let other_bits = other.denominator.trailing_zeros();
        match first_bits.cmp(&other_bits) {
            Ordering::Equal => {
                let combined = numerator(self.numerator, other.numerator)?;
                if combined == 0 {
                    return Self::new(0, NonZeroU128::MIN);
                }
                let reduction = combined.trailing_zeros().min(first_bits);
                Some(Self {
                    numerator: combined >> reduction,
                    denominator: NonZeroU128::new(1u128 << (first_bits - reduction))?,
                })
            }
            Ordering::Greater => {
                let scaled = other
                    .numerator
                    .checked_mul(1u128 << (first_bits - other_bits))?;
                Some(Self {
                    numerator: numerator(self.numerator, scaled)?,
                    denominator: self.denominator,
                })
            }
            Ordering::Less => {
                let scaled = self
                    .numerator
                    .checked_mul(1u128 << (other_bits - first_bits))?;
                Some(Self {
                    numerator: numerator(scaled, other.numerator)?,
                    denominator: other.denominator,
                })
            }
        }
    }

    fn combine_same_den(
        self,
        other: Self,
        numerator: fn(u128, u128) -> Option<u128>,
    ) -> Option<Self> {
        let den = self.denominator.get();
        let combined = numerator(self.numerator, other.numerator)?;
        if combined == 0 {
            return Self::new(0, NonZeroU128::MIN);
        }
        let reduction = NonZeroU128::new(divisor(combined, den))?;
        Some(Self {
            numerator: quotient(combined, reduction),
            denominator: NonZeroU128::new(quotient(den, reduction))?,
        })
    }

    /// Least common multiple of two positive denominators.
    #[must_use]
    pub fn common(first: NonZeroU128, second: NonZeroU128) -> Option<NonZeroU128> {
        let common = NonZeroU128::new(divisor(first.get(), second.get()))?;
        NonZeroU128::new(quotient(first.get(), common).checked_mul(second.get())?)
    }

    /// Exact order by continued-fraction terms: no cross product can overflow.
    #[must_use]
    pub fn compare(self, other: Self) -> Ordering {
        let mut first = (self.numerator, self.denominator.get());
        let mut second = (other.numerator, other.denominator.get());
        let mut reversed = false;
        loop {
            let order = (first.0 / first.1).cmp(&(second.0 / second.1));
            let rests = (first.0 % first.1, second.0 % second.1);
            let order = match (order, rests) {
                (Ordering::Equal, (0, 0)) => Ordering::Equal,
                (Ordering::Equal, (0, _)) => Ordering::Less,
                (Ordering::Equal, (_, 0)) => Ordering::Greater,
                (Ordering::Equal, (rest, other_rest)) => {
                    first = (first.1, rest);
                    second = (second.1, other_rest);
                    reversed = !reversed;
                    continue;
                }
                (order, _) => order,
            };
            return if reversed { order.reverse() } else { order };
        }
    }

    /// Returns the reduced denominator.
    #[must_use]
    pub const fn denominator(self) -> NonZeroU128 {
        self.denominator
    }

    /// Rounds to the nearest Q32 fixed-point ratio.
    #[must_use]
    pub fn nearest_q32(self) -> Option<Self> {
        let denominator = self.denominator.get();
        let units = 1u128 << 32;
        let numerator = if denominator.is_power_of_two() {
            let bits = denominator.trailing_zeros();
            if bits <= 32 {
                self.numerator.checked_mul(1u128 << (32 - bits))?
            } else {
                let bits = bits - 32;
                let rounded = (self.numerator & ((1u128 << bits) - 1)) >= (1u128 << (bits - 1));
                (self.numerator >> bits).checked_add(u128::from(rounded))?
            }
        } else {
            let whole = (self.numerator / denominator).checked_mul(units)?;
            let mut remainder = self.numerator % denominator;
            let mut fractional = 0;
            for _ in 0..32 {
                fractional *= 2;
                let complement = denominator - remainder;
                if remainder >= complement {
                    remainder -= complement;
                    fractional += 1;
                } else {
                    remainder *= 2;
                }
            }
            whole
                .checked_add(fractional)?
                .checked_add(u128::from(remainder >= denominator - remainder))?
        };
        Self::new(numerator, NonZeroU128::new(units)?)
    }

    /// Returns the reduced numerator.
    #[must_use]
    pub const fn numerator(self) -> u128 {
        self.numerator
    }

    /// Truncated whole source frames when the quotient fits in `u64`.
    #[must_use]
    pub fn source_frame(self) -> Option<u64> {
        u64::try_from(quotient(self.numerator, self.denominator)).ok()
    }
}

impl TryFrom<f64> for Ratio {
    type Error = ();

    fn try_from(value: f64) -> Result<Self, Self::Error> {
        if !value.is_finite() || value < 0.0 {
            return Err(());
        }
        if value == 0.0 {
            return Self::new(0, NonZeroU128::MIN).ok_or(());
        }
        let (mantissa, exponent, _) = value.integer_decode();
        let mut numerator = u128::from(mantissa);
        let mut exponent = i32::from(exponent);
        if exponent < 0 {
            let reduction = numerator.trailing_zeros().min(exponent.unsigned_abs());
            numerator >>= reduction;
            exponent += i32::try_from(reduction).map_err(|_| ())?;
        }
        let power = 1u128.checked_shl(exponent.unsigned_abs()).ok_or(())?;
        let denominator = if exponent >= 0 {
            numerator = numerator.checked_mul(power).ok_or(())?;
            NonZeroU128::MIN
        } else {
            NonZeroU128::new(power).ok_or(())?
        };
        Ok(Self {
            numerator,
            denominator,
        })
    }
}

#[cfg(test)]
mod tests {
    use kithara_test_utils::kithara;

    use super::*;

    #[kithara::test]
    fn source_quotients_match_full_width_integer_division() {
        let numerators = [0, 1, 3, u128::from(u64::MAX), 1 << 64, 1 << 127, u128::MAX];
        for bits in 0..u128::BITS {
            let denominator = NonZeroU128::new(1 << bits).expect("positive dyadic divisor");
            for numerator in numerators.into_iter().chain([
                denominator.get() - 1,
                denominator.get(),
                denominator.get() + 1,
            ]) {
                assert_eq!(
                    quotient(numerator, denominator),
                    numerator / denominator,
                    "numerator={numerator}, denominator={denominator}",
                );
            }
        }
        for denominator in [3, 5, 44100, u128::from(u64::MAX), u128::MAX] {
            let denominator = NonZeroU128::new(denominator).expect("positive general divisor");
            for numerator in numerators {
                assert_eq!(quotient(numerator, denominator), numerator / denominator);
            }
        }
    }

    #[kithara::test]
    fn compare_matches_cross_products_without_overflowing_them() {
        let ratio = |numerator, denominator| {
            Ratio::new(
                numerator,
                NonZeroU128::new(denominator).expect("denominator"),
            )
            .expect("ratio")
        };
        for (first, second) in (0..12).flat_map(|numerator| {
            (1..12).flat_map(move |denominator| {
                (0..12).flat_map(move |other| {
                    (1..12).map(move |other_denominator| {
                        ((numerator, denominator), (other, other_denominator))
                    })
                })
            })
        }) {
            assert_eq!(
                ratio(first.0, first.1).compare(ratio(second.0, second.1)),
                (first.0 * second.1).cmp(&(second.0 * first.1)),
                "{first:?} against {second:?}"
            );
        }
        let wide = ratio(u128::MAX, u128::MAX - 1);
        let wider = ratio(u128::MAX - 1, u128::MAX - 2);
        assert_eq!(wide.compare(wider), Ordering::Less);
        assert_eq!(wider.compare(wide), Ordering::Greater);
        assert_eq!(wide.compare(wide), Ordering::Equal);
    }

    #[kithara::test]
    fn binary_divisor_matches_euclid_across_full_width() {
        fn euclid(mut first: u128, mut second: u128) -> u128 {
            while second != 0 {
                (first, second) = (second, first % second);
            }
            first
        }
        let mut values = vec![
            0,
            1,
            2,
            3,
            44_100,
            48_000,
            96_000,
            u128::from(u32::MAX),
            u128::from(u64::MAX),
            1 << 64,
            (1 << 64) + 1,
            1 << 127,
            u128::MAX - 1,
            u128::MAX,
        ];
        let mut state = 0x9e37_79b9_7f4a_7c15_f39c_c060_5ced_c834_u128;
        for _ in 0..64 {
            state = state
                .wrapping_mul(0x2360_ed05_1fc6_5da4_4385_df64_9fcc_f645)
                .wrapping_add(0x5851_f42d_4c95_7f2d_1405_7b7e_f767_814f);
            values.push(state >> (state % 127));
            values.push((state >> 96) * 44_100 * 48_000);
        }
        for &first in &values {
            for &second in &values {
                assert_eq!(
                    divisor(first, second),
                    euclid(first, second),
                    "first={first}, second={second}",
                );
            }
        }
    }

    #[kithara::test]
    fn shared_factor_sums_match_full_common_denominator_reduction() {
        let reference = |first: Ratio, second: Ratio, add: bool| {
            let denominator = Ratio::common(first.denominator, second.denominator)?;
            let (first, second) = (first.at(denominator)?, second.at(denominator)?);
            let numerator = if add {
                first.checked_add(second)?
            } else {
                first.checked_sub(second)?
            };
            Ratio::new(numerator, denominator)
        };
        let mut components = vec![
            1,
            2,
            3,
            1 << 32,
            3 << 31,
            44_100,
            48_000,
            44_100 << 32,
            u128::from(u64::MAX),
            u128::MAX >> 1,
            u128::MAX,
        ];
        let mut state = 0x2545_f491_4f6c_dd1d_9e37_79b9_7f4a_7c15_u128;
        for _ in 0..24 {
            state = state
                .wrapping_mul(0x2360_ed05_1fc6_5da4_4385_df64_9fcc_f645)
                .wrapping_add(0x5851_f42d_4c95_7f2d_1405_7b7e_f767_814f);
            components.push((state >> (state % 125)).max(1));
        }
        let ratios: Vec<_> = components
            .iter()
            .flat_map(|&numerator| {
                components.iter().filter_map(move |&denominator| {
                    Ratio::new(numerator, NonZeroU128::new(denominator)?)
                })
            })
            .step_by(7)
            .collect();
        for &first in &ratios {
            for &second in &ratios {
                for add in [true, false] {
                    let combined = if add {
                        first.checked_add(second)
                    } else {
                        first.checked_sub(second)
                    };
                    if let Some(expected) = reference(first, second, add) {
                        assert_eq!(combined, Some(expected), "{first:?} {second:?} add={add}");
                    } else if let Some(value) = combined {
                        assert_eq!(divisor(value.numerator, value.denominator.get()), 1);
                    }
                }
            }
        }
    }

    #[kithara::test]
    fn reduced_products_preserve_exact_cancellation_and_overflow() {
        let ratio = |numerator, denominator| {
            Ratio::new(
                numerator,
                NonZeroU128::new(denominator).expect("positive divisor"),
            )
            .expect("representable ratio")
        };
        for first in [0, 1, 2, 3, 7, 31] {
            for first_denominator in [1, 2, 3, 7, 31] {
                for second in [0, 1, 2, 3, 7, 31] {
                    for second_denominator in [1, 2, 3, 7, 31] {
                        let expected =
                            ratio(first * second, first_denominator * second_denominator);
                        assert_eq!(
                            ratio(first, first_denominator)
                                .checked_mul(ratio(second, second_denominator)),
                            Some(expected),
                        );
                    }
                }
            }
        }
        let zero = ratio(0, 1);
        let full_width = ratio(u128::MAX, u128::MAX - 1);
        assert_eq!(zero.checked_mul(full_width), Some(zero));
        assert_eq!(full_width.checked_mul(zero), Some(zero));
        assert_eq!(
            full_width.checked_mul(ratio(u128::MAX - 1, u128::MAX)),
            Some(ratio(1, 1)),
        );
        assert_eq!(
            ratio(u128::MAX, 2).checked_mul(ratio(2, u128::MAX)),
            Some(ratio(1, 1)),
        );
        assert_eq!(ratio(u128::MAX, 1).checked_mul(ratio(2, 1)), None);
        assert_eq!(ratio(1, u128::MAX).checked_mul(ratio(1, 2)), None);
    }

    #[kithara::test]
    fn finite_float_ratios_keep_coprime_components() {
        let one = Ratio::new(1, NonZeroU128::MIN).expect("unit ratio");
        for value in [
            0.0,
            -0.0,
            0.5,
            1.5,
            0.1,
            2.0_f64.powi(-127),
            2.0_f64.powi(127),
        ] {
            let ratio = Ratio::try_from(value).expect("representable float ratio");
            assert_eq!(divisor(ratio.numerator, ratio.denominator.get()), 1);
            assert_eq!(ratio.checked_mul(one), Some(ratio));
            assert_eq!(one.checked_mul(ratio), Some(ratio));
        }
        for value in [
            f64::NAN,
            f64::INFINITY,
            f64::NEG_INFINITY,
            -1.0,
            f64::MIN_POSITIVE,
            f64::MAX,
        ] {
            assert!(Ratio::try_from(value).is_err());
        }
    }

    #[kithara::test]
    fn rational_identities_preserve_full_width_values_and_failure_boundaries() {
        let ratio = |numerator, denominator| {
            Ratio::new(
                numerator,
                NonZeroU128::new(denominator).expect("positive divisor"),
            )
            .expect("representable ratio")
        };
        let zero = ratio(0, 1);
        let unit = ratio(1, 1);
        for value in [
            zero,
            unit,
            ratio(u128::MAX, u128::MAX - 1),
            ratio(u128::MAX, 1),
            ratio(1, u128::MAX),
            Ratio::try_from(0.1).expect("finite dyadic ratio"),
        ] {
            assert_eq!(zero.checked_add(value), Some(value));
            assert_eq!(value.checked_add(zero), Some(value));
            assert_eq!(value.checked_sub(zero), Some(value));
            assert_eq!(unit.checked_mul(value), Some(value));
            assert_eq!(value.checked_mul(unit), Some(value));
        }
        assert_eq!(zero.checked_sub(unit), None);
        assert_eq!(ratio(u128::MAX, 1).checked_add(unit), None);
        let first = ratio(1, u128::MAX);
        let second = ratio(1, u128::MAX - 1);
        assert_eq!(first.checked_add(second), None);
        assert_eq!(first.checked_sub(second), None);
        assert_eq!(second.checked_sub(first), None);
    }

    #[kithara::test]
    fn as_f64_matches_component_quotients_for_finite_parts() {
        let half = Ratio::new(1, NonZeroU128::new(2).expect("two")).expect("half");
        assert_eq!(half.as_f64(), Some(0.5));
        assert_eq!(half.at(NonZeroU128::new(3).expect("three")), None);
        assert_eq!(Ratio::ONE.as_f64(), Some(1.0));
        let wide = Ratio::new(3, NonZeroU128::new(4).expect("four")).expect("three quarters");
        assert_eq!(wide.as_f64(), Some(0.75));
        assert_eq!(half.numerator(), 1);
        assert_eq!(half.denominator().get(), 2);
    }

    #[kithara::test]
    fn nearest_q32_rounds_half_units_toward_the_next_frame() {
        let half = Ratio::new(1, NonZeroU128::new(1u128 << 33).expect("unit")).expect("half");
        let rounded = half.nearest_q32().expect("Q32");
        assert_eq!(rounded.numerator(), 1);
        assert_eq!(rounded.denominator().get(), 1u128 << 32);
        let exact = Ratio::new(3, NonZeroU128::new(1u128 << 32).expect("Q32")).expect("exact");
        assert_eq!(exact.nearest_q32(), Some(exact));
    }

    #[kithara::test]
    fn try_from_f32_speeds_keep_exact_dyadic_values() {
        for speed in [0.5_f32, 1.0, 1.25, 2.0, 4.0] {
            let ratio = Ratio::try_from(f64::from(speed)).expect("representable speed");
            assert_eq!(divisor(ratio.numerator, ratio.denominator.get()), 1);
            assert_eq!(ratio.as_f64(), Some(f64::from(speed)));
            let direct = Ratio::try_from(f64::from(speed)).expect("f64 path");
            assert_eq!(ratio, direct);
        }
    }
}
