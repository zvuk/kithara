//! Floating-point PCM sanitation, range policies, and checked/saturating arithmetic.

use ordered_float::NotNan;

use crate::{
    error::SampleError,
    policy::{BoundSpec, Finite, RatioBound, SamplePolicy},
    repr::SampleRepr,
    sample::{Sample, SampleMath},
};

/// Sanitize a raw `f32` sample by replacing non-finite, subnormal, and `-0.0` with `+0.0`.
#[must_use]
#[inline]
pub fn sanitize_f32(sample: f32) -> f32 {
    if !sample.is_finite() || sample.abs() < f32::MIN_POSITIVE {
        return 0.0;
    }
    sample
}

/// Sanitize a raw `f64` sample by replacing non-finite, subnormal, and `-0.0` with `+0.0`.
#[must_use]
#[inline]
pub fn sanitize_f64(sample: f64) -> f64 {
    if !sample.is_finite() || sample.abs() < f64::MIN_POSITIVE {
        return 0.0;
    }
    sample
}

/// Floating-point PCM representation (`f32` or `f64`).
pub trait FloatSample: SampleRepr<Raw = Self, Storage = NotNan<Self>> {
    /// Sanitize non-finite, subnormal, and `-0.0` values to `+0.0`.
    #[must_use]
    fn sanitize_raw(self) -> Self;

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
    /// # Errors
    /// Returns [`SampleError::NonFinite`] if `gain` is non-finite.
    fn raw_mul(self, gain: Self) -> Result<Self, SampleError>;

    /// Evaluate `self.mul_add(gain, addend)` in raw `Self`.
    /// # Errors
    /// Returns [`SampleError::NonFinite`] if `gain` is non-finite.
    fn raw_mul_add(self, gain: Self, addend: Self) -> Result<Self, SampleError>;

    /// Evaluate `self / divisor` in raw `Self`.
    /// # Errors
    /// Returns [`SampleError::NonFinite`] or [`SampleError::DivideByZero`].
    fn raw_div(self, divisor: Self) -> Result<Self, SampleError>;

    /// Construct `num / den` (or `NaN` when `den == 0`).
    #[must_use]
    fn from_ratio(num: u16, den: u16) -> Self;
}

macro_rules! impl_float_sample {
    ($ty:ty, $sanitize:ident) => {
        impl FloatSample for $ty {
            #[inline]
            fn sanitize_raw(self) -> Self {
                $sanitize(self)
            }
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
            fn raw_mul(self, g: Self) -> Result<Self, SampleError> {
                g.is_finite()
                    .then_some(self * g)
                    .ok_or(SampleError::NonFinite)
            }
            #[inline]
            fn raw_mul_add(self, g: Self, a: Self) -> Result<Self, SampleError> {
                g.is_finite()
                    .then(|| self.mul_add(g, a))
                    .ok_or(SampleError::NonFinite)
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
            #[inline]
            fn checked_add_storage<P: SamplePolicy<Self>>(
                l: NotNan<Self>,
                r: NotNan<Self>,
            ) -> Result<NotNan<Self>, SampleError> {
                finish_float::<Self, P>(l.into_inner() + r.into_inner(), true)
            }
            #[inline]
            fn checked_sub_storage<P: SamplePolicy<Self>>(
                l: NotNan<Self>,
                r: NotNan<Self>,
            ) -> Result<NotNan<Self>, SampleError> {
                finish_float::<Self, P>(l.into_inner() - r.into_inner(), true)
            }
            #[inline]
            fn saturating_add_storage<P: SamplePolicy<Self>>(
                l: NotNan<Self>,
                r: NotNan<Self>,
            ) -> Result<NotNan<Self>, SampleError> {
                finish_float::<Self, P>(l.into_inner() + r.into_inner(), false)
            }
            #[inline]
            fn saturating_sub_storage<P: SamplePolicy<Self>>(
                l: NotNan<Self>,
                r: NotNan<Self>,
            ) -> Result<NotNan<Self>, SampleError> {
                finish_float::<Self, P>(l.into_inner() - r.into_inner(), false)
            }
        }
    };
}

impl_float_sample!(f32, sanitize_f32);
impl_float_sample!(f64, sanitize_f64);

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

/// Validate a floating-point symmetric bound limit (`finite && > 0.0`).
/// # Errors
/// Returns [`SampleError::InvalidPolicy`] if `limit` is non-finite or `<= 0.0`.
#[inline]
pub fn validate_float_bound<T: FloatSample>(limit: T) -> Result<(), SampleError> {
    let lim = limit.to_f64();
    if lim.is_finite() && lim > 0.0 {
        Ok(())
    } else {
        Err(SampleError::InvalidPolicy)
    }
}

/// Check `storage` against symmetric float bound `[-limit, +limit]`.
/// # Errors
/// Returns [`SampleError::InvalidPolicy`], [`SampleError::NonFinite`], or [`SampleError::OutOfRange`].
#[inline]
pub fn check_float_bound<T: FloatSample>(storage: NotNan<T>, limit: T) -> Result<(), SampleError> {
    validate_float_bound(limit)?;
    let val = T::to_raw(T::try_from_raw(storage.into_inner())?).to_f64();
    let lim = limit.to_f64();
    if val >= -lim && val <= lim {
        Ok(())
    } else {
        Err(SampleError::OutOfRange)
    }
}

/// Clamp `storage` into symmetric float bound `[-limit, +limit]`.
/// # Errors
/// Returns [`SampleError::InvalidPolicy`] or [`SampleError::NonFinite`].
#[inline]
pub fn clip_float_bound<T: FloatSample>(
    storage: NotNan<T>,
    limit: T,
) -> Result<NotNan<T>, SampleError> {
    validate_float_bound(limit)?;
    let val = T::to_raw(T::try_from_raw(storage.into_inner())?);
    T::try_from_raw(val.clamp_sym(limit))
}

impl<T: FloatSample, P: SamplePolicy<T>> Sample<T, P> {
    /// Sanitize `raw` (non-finite, subnormal, `-0.0` -> `+0.0`) and clip into `P`.
    /// # Errors
    /// Returns [`SampleError::InvalidPolicy`] if `P` is invalid.
    #[inline]
    pub fn sanitize(raw: T) -> Result<Self, SampleError> {
        P::validate()?;
        P::clip(T::try_from_raw(raw.sanitize_raw())?).map(Self::from_validated)
    }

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
        finish_float::<T, P>(self.get().raw_mul(gain)?, true).map(Self::from_validated)
    }

    /// Checked float division `self / divisor` evaluated in raw `T`.
    /// # Errors
    /// Returns [`SampleError`] on invalid policy, zero/non-finite divisor, overflow, or out-of-range.
    #[inline]
    pub fn checked_div(self, divisor: T) -> Result<Self, SampleError> {
        finish_float::<T, P>(self.get().raw_div(divisor)?, true).map(Self::from_validated)
    }

    /// Checked fused multiply-add `self.mul_add(gain, addend)` with one final check.
    /// # Errors
    /// Returns [`SampleError`] on invalid policy, non-finite gain, overflow, or out-of-range.
    #[inline]
    pub fn checked_mul_add(self, gain: T, addend: Self) -> Result<Self, SampleError> {
        finish_float::<T, P>(self.get().raw_mul_add(gain, addend.get())?, true)
            .map(Self::from_validated)
    }

    /// Saturating float scaling `self * gain` mapping signed overflow to `P`'s bound.
    /// # Errors
    /// Returns [`SampleError::InvalidPolicy`] or [`SampleError::NonFinite`].
    #[inline]
    pub fn saturating_scale(self, gain: T) -> Result<Self, SampleError> {
        finish_float::<T, P>(self.get().raw_mul(gain)?, false).map(Self::from_validated)
    }

    /// Saturating fused multiply-add `self.mul_add(gain, addend)` with one final clip.
    /// # Errors
    /// Returns [`SampleError::InvalidPolicy`] or [`SampleError::NonFinite`].
    #[inline]
    pub fn saturating_mul_add(self, gain: T, addend: Self) -> Result<Self, SampleError> {
        finish_float::<T, P>(self.get().raw_mul_add(gain, addend.get())?, false)
            .map(Self::from_validated)
    }
}

#[inline]
fn finish_float<T: FloatSample, P: SamplePolicy<T>>(
    raw: T,
    checked: bool,
) -> Result<NotNan<T>, SampleError> {
    P::validate()?;
    if checked {
        let storage = T::try_from_raw(raw).map_err(|_| SampleError::ArithmeticOverflow)?;
        P::check(storage)?;
        Ok(storage)
    } else {
        P::clip(T::try_from_raw(raw.saturate_to_finite()?)?)
    }
}
