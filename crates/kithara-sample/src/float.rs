//! Floating-point PCM sanitation, range policies, and checked/saturating arithmetic.

use ordered_float::NotNan;

use crate::{
    error::SampleError,
    policy::{BoundSpec, Finite, RatioBound, SamplePolicy},
    repr::SampleRepr,
    sample::{Sample, SampleMath},
};

/// Floating-point PCM representation (`f32` or `f64`).
pub trait FloatSample: SampleRepr<Raw = Self, Storage = NotNan<Self>> {
    /// Losslessly promote `self` to `f64` for range comparisons.
    #[must_use]
    fn to_f64(self) -> f64;

    /// Clamp a finite `self` into `[-limit, +limit]`.
    #[must_use]
    fn clamp_sym(self, limit: Self) -> Self;

    /// Map signed `±inf` to `±Self::MAX`; returns `Err(NonFinite)` on `NaN`.
    /// # Errors
    /// Returns [`SampleError::NonFinite`] if `self` is `NaN`.
    fn saturate_to_finite(self) -> Result<Self, SampleError>;

    /// Evaluate `self * gain` in raw `Self`, preserving IEEE 754 signed zero.
    #[must_use]
    fn mul_raw(self, gain: Self) -> Self;

    /// Evaluate `self.mul_add(gain, addend)` in raw `Self`.
    #[must_use]
    fn mul_add_raw(self, gain: Self, addend: Self) -> Self;

    /// Evaluate `self / divisor` in raw `Self`.
    /// # Errors
    /// Returns [`SampleError::NonFinite`] or [`SampleError::DivideByZero`].
    fn raw_div(self, divisor: Self) -> Result<Self, SampleError>;

    /// Construct `num / den` (or `NaN` when `den == 0`).
    #[must_use]
    fn from_ratio(num: u16, den: u16) -> Self;
}

macro_rules! fmath {
    ($fn:ident, $chk:literal, $op:tt) => {
        #[inline]
        fn $fn<P: SamplePolicy<Self>>(l: NotNan<Self>, r: NotNan<Self>) -> Result<NotNan<Self>, SampleError> {
            finish_float::<Self, P, $chk>(l.into_inner() $op r.into_inner())
        }
    };
    ($fn:ident, $chk:literal) => {
        #[inline]
        fn $fn<P: SamplePolicy<Self>>(s: NotNan<Self>) -> Result<NotNan<Self>, SampleError> {
            finish_float::<Self, P, $chk>(-s.into_inner())
        }
    };
}

macro_rules! impl_float_sample {
    ($ty:ty) => {
        impl FloatSample for $ty {
            #[inline]
            fn to_f64(self) -> f64 {
                f64::from(self)
            }
            #[inline]
            fn clamp_sym(self, lim: Self) -> Self {
                self.clamp(-lim, lim)
            }
            #[inline]
            fn saturate_to_finite(self) -> Result<Self, SampleError> {
                if self.is_nan() {
                    return Err(SampleError::NonFinite);
                }
                Ok(self.clamp(-Self::MAX, Self::MAX))
            }
            #[inline]
            fn mul_raw(self, g: Self) -> Self {
                self * g
            }
            #[inline]
            fn mul_add_raw(self, g: Self, a: Self) -> Self {
                self.mul_add(g, a)
            }
            #[inline]
            fn raw_div(self, d: Self) -> Result<Self, SampleError> {
                if !d.is_finite() {
                    Err(SampleError::NonFinite)
                } else if d == 0.0 {
                    Err(SampleError::DivideByZero)
                } else {
                    Ok(self / d)
                }
            }
            #[inline]
            fn from_ratio(num: u16, den: u16) -> Self {
                if den == 0 {
                    Self::NAN
                } else {
                    Self::from(num) / Self::from(den)
                }
            }
        }
        impl SampleMath for $ty {
            fmath!(checked_add_storage, true, +);
            fmath!(checked_sub_storage, true, -);
            fmath!(saturating_add_storage, false, +);
            fmath!(saturating_sub_storage, false, -);
            fmath!(checked_neg_storage, true);
            fmath!(saturating_neg_storage, false);
        }
    };
}

impl_float_sample!(f32);
impl_float_sample!(f64);

impl<T: FloatSample, const NUM: u16, const DEN: u16> BoundSpec<T> for RatioBound<NUM, DEN> {
    #[inline]
    fn validate() -> Result<(), SampleError> {
        validate_float_bound(T::from_ratio(NUM, DEN))
    }

    #[inline]
    fn check(s: NotNan<T>) -> Result<(), SampleError> {
        check_float_bound(s, T::from_ratio(NUM, DEN))
    }

    #[inline]
    fn clip(s: NotNan<T>) -> Result<NotNan<T>, SampleError> {
        clip_float_bound(s, T::from_ratio(NUM, DEN))
    }
}

impl<T: FloatSample> SamplePolicy<T> for Finite {
    const IS_FULL_SCALE_COMPATIBLE: bool = false;

    #[inline]
    fn validate() -> Result<(), SampleError> {
        Ok(())
    }

    #[inline]
    fn check(storage: NotNan<T>) -> Result<(), SampleError> {
        T::try_from_raw(storage.into_inner()).map(|_| ())
    }

    #[inline]
    fn clip(storage: NotNan<T>) -> Result<NotNan<T>, SampleError> {
        <Self as SamplePolicy<T>>::check(storage)?;
        Ok(storage)
    }
}

#[inline]
fn validate_float_bound<T: FloatSample>(limit: T) -> Result<(), SampleError> {
    let lim = limit.to_f64();
    if lim.is_finite() && lim > 0.0 {
        Ok(())
    } else {
        Err(SampleError::InvalidPolicy)
    }
}

#[inline]
fn check_float_bound<T: FloatSample>(storage: NotNan<T>, limit: T) -> Result<(), SampleError> {
    validate_float_bound(limit)?;
    let val = T::to_raw(T::try_from_raw(storage.into_inner())?).to_f64();
    let lim = limit.to_f64();
    if val >= -lim && val <= lim {
        Ok(())
    } else {
        Err(SampleError::OutOfRange)
    }
}

#[inline]
fn clip_float_bound<T: FloatSample>(
    storage: NotNan<T>,
    limit: T,
) -> Result<NotNan<T>, SampleError> {
    validate_float_bound(limit)?;
    let val = T::to_raw(T::try_from_raw(storage.into_inner())?);
    T::try_from_raw(val.clamp_sym(limit))
}

impl<T: FloatSample, P: SamplePolicy<T>> Sample<T, P> {
    /// Reject non-finite `raw` and clip finite values into policy `P`.
    /// # Errors
    /// Returns [`SampleError::InvalidPolicy`] or [`SampleError::NonFinite`].
    #[inline]
    pub fn clipped(raw: T) -> Result<Self, SampleError> {
        P::validate()?;
        P::clip(T::try_from_raw(raw)?).map(Self::from_validated)
    }

    /// Checked float scaling `self * gain` evaluated in raw `T`.
    /// # Errors
    /// Returns [`SampleError`] on invalid policy, non-finite gain, overflow, or out-of-range.
    #[inline]
    pub fn checked_scale(self, gain: T) -> Result<Self, SampleError> {
        let g = T::to_raw(T::try_from_raw(gain)?);
        finish_float::<T, P, true>(self.get().mul_raw(g)).map(Self::from_validated)
    }

    /// Checked float division `self / divisor` evaluated in raw `T`.
    /// # Errors
    /// Returns [`SampleError`] on invalid policy, zero/non-finite divisor, overflow, or out-of-range.
    #[inline]
    pub fn checked_div(self, divisor: T) -> Result<Self, SampleError> {
        finish_float::<T, P, true>(self.get().raw_div(divisor)?).map(Self::from_validated)
    }

    /// Checked fused multiply-add `self.mul_add(gain, addend)` with one final check.
    /// # Errors
    /// Returns [`SampleError`] on invalid policy, non-finite gain, overflow, or out-of-range.
    #[inline]
    pub fn checked_mul_add(self, gain: T, addend: Self) -> Result<Self, SampleError> {
        let g = T::to_raw(T::try_from_raw(gain)?);
        finish_float::<T, P, true>(self.get().mul_add_raw(g, addend.get()))
            .map(Self::from_validated)
    }

    /// Saturating float scaling `self * gain` mapping signed overflow to `P`'s bound.
    /// # Errors
    /// Returns [`SampleError::InvalidPolicy`] or [`SampleError::NonFinite`].
    #[inline]
    pub fn saturating_scale(self, gain: T) -> Result<Self, SampleError> {
        let g = T::to_raw(T::try_from_raw(gain)?);
        finish_float::<T, P, false>(self.get().mul_raw(g)).map(Self::from_validated)
    }

    /// Saturating fused multiply-add `self.mul_add(gain, addend)` with one final clip.
    /// # Errors
    /// Returns [`SampleError::InvalidPolicy`] or [`SampleError::NonFinite`].
    #[inline]
    pub fn saturating_mul_add(self, gain: T, addend: Self) -> Result<Self, SampleError> {
        let g = T::to_raw(T::try_from_raw(gain)?);
        finish_float::<T, P, false>(self.get().mul_add_raw(g, addend.get()))
            .map(Self::from_validated)
    }

    #[inline]
    pub(crate) fn saturating_scale_validated(self, gain: T) -> Result<Self, SampleError> {
        finish_saturating_validated::<T, P>(self.get().mul_raw(gain))
    }

    #[inline]
    pub(crate) fn saturating_mul_add_validated(
        self,
        gain: T,
        addend: Self,
    ) -> Result<Self, SampleError> {
        finish_saturating_validated::<T, P>(self.get().mul_add_raw(gain, addend.get()))
    }
}

#[inline]
fn finish_saturating_validated<T: FloatSample, P: SamplePolicy<T>>(
    raw: T,
) -> Result<Sample<T, P>, SampleError> {
    P::clip(T::try_from_raw(raw.saturate_to_finite()?)?).map(Sample::from_validated)
}

#[inline]
fn finish_float<T: FloatSample, P: SamplePolicy<T>, const CHECKED: bool>(
    raw: T,
) -> Result<NotNan<T>, SampleError> {
    P::validate()?;
    if CHECKED {
        let storage = T::try_from_raw(raw).map_err(|_| SampleError::ArithmeticOverflow)?;
        P::check(storage)?;
        Ok(storage)
    } else {
        P::clip(T::try_from_raw(raw.saturate_to_finite()?)?)
    }
}

#[cfg(test)]
mod tests {
    use kithara_test_utils::kithara;

    use super::*;

    #[kithara::test(native)]
    fn invalid_float_bounds_rejected() {
        let err = Err(SampleError::InvalidPolicy);
        assert_eq!(validate_float_bound(f32::NAN), err);
        assert_eq!(validate_float_bound(f64::INFINITY), err);
        assert_eq!(validate_float_bound(-1.0_f32), err);
        let ok = f32::try_from_raw(0.5).expect("finite");
        assert_eq!(check_float_bound(ok, -1.0_f32), err);
        assert_eq!(
            clip_float_bound(ok, f32::NAN),
            Err(SampleError::InvalidPolicy)
        );
    }
}
