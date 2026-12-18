//! Linear integer PCM policies and equilibrium-centered checked/saturating arithmetic.

use crate::{
    error::SampleError,
    pcm24::{I24, U24},
    policy::{BoundSpec, FullScale, IntOffset, SamplePolicy},
    repr::SampleRepr,
    sample::{Sample, SampleMath},
};

/// Linear integer PCM representation supporting widened equilibrium-centered arithmetic.
pub trait IntSample: SampleRepr {
    /// Minimum representable value as `i128`.
    const MIN_I128: i128;
    /// Maximum representable value as `i128`.
    const MAX_I128: i128;
    /// Physical silence value as `i128` (`0` for signed, midpoint for unsigned).
    const EQUILIBRIUM_I128: i128;
    /// Maximum symmetric offset around `EQUILIBRIUM_I128` fitting inside `[MIN_I128, MAX_I128]`.
    const MAX_SYM_OFFSET: u64;

    /// Convert a validated storage value to `i128`.
    fn to_i128(storage: Self::Storage) -> i128;

    /// Convert an `i128` back into `Self::Storage` if within `[MIN_I128, MAX_I128]`.
    /// # Errors
    /// Returns [`SampleError::ArithmeticOverflow`] if `value` lies outside `[MIN_I128, MAX_I128]`.
    fn from_i128_checked(value: i128) -> Result<Self::Storage, SampleError>;
}

macro_rules! impl_int_sample_math {
    ($ty:ty) => {
        impl SampleMath for $ty {
            #[inline]
            fn checked_add_storage<P: SamplePolicy<Self>>(
                l: Self::Storage,
                r: Self::Storage,
            ) -> Result<Self::Storage, SampleError> {
                int_binop::<Self, P>(l, r, 1, true)
            }
            #[inline]
            fn checked_sub_storage<P: SamplePolicy<Self>>(
                l: Self::Storage,
                r: Self::Storage,
            ) -> Result<Self::Storage, SampleError> {
                int_binop::<Self, P>(l, r, -1, true)
            }
            #[inline]
            fn saturating_add_storage<P: SamplePolicy<Self>>(
                l: Self::Storage,
                r: Self::Storage,
            ) -> Result<Self::Storage, SampleError> {
                int_binop::<Self, P>(l, r, 1, false)
            }
            #[inline]
            fn saturating_sub_storage<P: SamplePolicy<Self>>(
                l: Self::Storage,
                r: Self::Storage,
            ) -> Result<Self::Storage, SampleError> {
                int_binop::<Self, P>(l, r, -1, false)
            }
        }
    };
}

macro_rules! impl_native_int_sample {
    ($ty:ty, $eq:expr, $max_sym:expr) => {
        impl IntSample for $ty {
            const MIN_I128: i128 = <$ty>::MIN as i128;
            const MAX_I128: i128 = <$ty>::MAX as i128;
            const EQUILIBRIUM_I128: i128 = $eq;
            const MAX_SYM_OFFSET: u64 = $max_sym;
            #[inline]
            fn to_i128(s: $ty) -> i128 {
                i128::from(s)
            }
            #[inline]
            fn from_i128_checked(v: i128) -> Result<$ty, SampleError> {
                <$ty>::try_from(v).map_err(|_| SampleError::ArithmeticOverflow)
            }
        }
        impl_int_sample_math!($ty);
    };
}

macro_rules! impl_pcm24_int_sample {
    ($ty:ty, $raw:ty, $eq:expr) => {
        impl IntSample for $ty {
            const MIN_I128: i128 = Self::MIN as i128;
            const MAX_I128: i128 = Self::MAX as i128;
            const EQUILIBRIUM_I128: i128 = $eq;
            const MAX_SYM_OFFSET: u64 = (1 << 23) - 1;
            #[inline]
            fn to_i128(s: Self) -> i128 {
                i128::from(s.get())
            }
            #[inline]
            fn from_i128_checked(v: i128) -> Result<Self, SampleError> {
                let raw = <$raw>::try_from(v).map_err(|_| SampleError::ArithmeticOverflow)?;
                Self::try_new(raw).map_err(|_| SampleError::ArithmeticOverflow)
            }
        }
        impl_int_sample_math!($ty);
    };
}

impl_native_int_sample!(i8, 0, 127);
impl_native_int_sample!(i16, 0, 32_767);
impl_native_int_sample!(i32, 0, 2_147_483_647);
impl_native_int_sample!(i64, 0, 9_223_372_036_854_775_807);
impl_native_int_sample!(u8, 1 << 7, (1 << 7) - 1);
impl_native_int_sample!(u16, 1 << 15, (1 << 15) - 1);
impl_native_int_sample!(u32, 1 << 31, (1 << 31) - 1);
impl_native_int_sample!(u64, 1 << 63, (1 << 63) - 1);
impl_pcm24_int_sample!(I24, i32, 0);
impl_pcm24_int_sample!(U24, u32, 1 << 23);

impl<T: IntSample> SamplePolicy<T> for FullScale {
    const IS_FULL_SCALE_COMPATIBLE: bool = true;

    #[inline]
    fn validate() -> Result<(), SampleError> {
        Ok(())
    }

    #[inline]
    fn check(_storage: T::Storage) -> Result<(), SampleError> {
        Ok(())
    }

    #[inline]
    fn clip(storage: T::Storage) -> Result<T::Storage, SampleError> {
        Ok(storage)
    }
}

impl<T: IntSample, const LIMIT: u64> BoundSpec<T> for IntOffset<LIMIT> {
    #[inline]
    fn validate() -> Result<(), SampleError> {
        if LIMIT == 0 || LIMIT > T::MAX_SYM_OFFSET {
            Err(SampleError::InvalidPolicy)
        } else {
            Ok(())
        }
    }

    #[inline]
    fn check(storage: T::Storage) -> Result<(), SampleError> {
        <Self as BoundSpec<T>>::validate()?;
        let limit = i128::from(LIMIT);
        let offset = T::to_i128(storage) - T::EQUILIBRIUM_I128;
        if offset < -limit || offset > limit {
            Err(SampleError::OutOfRange)
        } else {
            Ok(())
        }
    }

    #[inline]
    fn clip(storage: T::Storage) -> Result<T::Storage, SampleError> {
        <Self as BoundSpec<T>>::validate()?;
        let limit = i128::from(LIMIT);
        let offset = (T::to_i128(storage) - T::EQUILIBRIUM_I128).clamp(-limit, limit);
        T::from_i128_checked(T::EQUILIBRIUM_I128 + offset)
    }
}

impl<T: IntSample, P: SamplePolicy<T>> Sample<T, P> {
    /// Checked equilibrium-centered integer negation `eq - (self - eq)`.
    /// # Errors
    /// Returns [`SampleError`] on invalid policy, overflow, or out-of-range.
    #[inline]
    pub fn checked_neg(self) -> Result<Self, SampleError> {
        let eq = T::EQUILIBRIUM_I128;
        finish_int::<T, P>(eq - (T::to_i128(self.into_storage()) - eq), true)
            .map(Self::from_validated)
    }

    /// Saturating equilibrium-centered integer negation clamped to `P`.
    /// # Errors
    /// Returns [`SampleError::InvalidPolicy`] if `P` is invalid.
    #[inline]
    pub fn saturating_neg(self) -> Result<Self, SampleError> {
        let eq = T::EQUILIBRIUM_I128;
        finish_int::<T, P>(eq - (T::to_i128(self.into_storage()) - eq), false)
            .map(Self::from_validated)
    }
}

#[inline]
fn int_binop<T: IntSample, P: SamplePolicy<T>>(
    l: T::Storage,
    r: T::Storage,
    sign: i128,
    checked: bool,
) -> Result<T::Storage, SampleError> {
    let eq = T::EQUILIBRIUM_I128;
    let raw = eq + (T::to_i128(l) - eq) + sign * (T::to_i128(r) - eq);
    finish_int::<T, P>(raw, checked)
}

#[inline]
fn finish_int<T: IntSample, P: SamplePolicy<T>>(
    raw: i128,
    checked: bool,
) -> Result<T::Storage, SampleError> {
    P::validate()?;
    if checked {
        let storage = T::from_i128_checked(raw)?;
        P::check(storage)?;
        Ok(storage)
    } else {
        P::clip(T::from_i128_checked(raw.clamp(T::MIN_I128, T::MAX_I128))?)
    }
}
