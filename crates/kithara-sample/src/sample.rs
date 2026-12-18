//! Transparent scalar [`Sample`] wrapper enforcing representation and policy invariants.

use core::{fmt, marker::PhantomData};

use crate::{error::SampleError, policy::SamplePolicy, repr::SampleRepr};

/// Validated scalar PCM sample parameterized by representation `T` and range policy `P`.
///
/// Layout is transparent over `T::Storage`. `Default` is intentionally omitted;
/// construct physical silence with [`Sample::silence`].
#[derive(Copy, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(transparent)]
pub struct Sample<T: SampleRepr, P = <T as SampleRepr>::DefaultPolicy> {
    value: T::Storage,
    _policy: PhantomData<P>,
}

impl<T: SampleRepr, P> fmt::Debug for Sample<T, P> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("Sample")
            .field(&T::to_raw(self.value))
            .finish()
    }
}

impl<T: SampleRepr, P: SamplePolicy<T>> Sample<T, P> {
    /// Strictly admit `raw` under `T` and `P`, preserving valid input bits.
    /// # Errors
    /// Returns [`SampleError`] on invalid policy, raw carrier, non-finite float, or out-of-range.
    #[inline]
    pub fn new(raw: T::Raw) -> Result<Self, SampleError> {
        P::validate()?;
        let storage = T::try_from_raw(raw)?;
        P::check(storage)?;
        Ok(Self::from_validated(storage))
    }

    /// Construct physical silence (`T::EQUILIBRIUM`) validated against `P`.
    /// # Errors
    /// Returns [`SampleError::InvalidPolicy`] if `P` is invalid or rejects `T::EQUILIBRIUM`.
    #[inline]
    pub fn silence() -> Result<Self, SampleError> {
        P::validate()?;
        P::check(T::EQUILIBRIUM)?;
        Ok(Self::from_validated(T::EQUILIBRIUM))
    }

    /// Sanitize `raw` via `T::sanitize_raw` and clip into policy `P`.
    /// # Errors
    /// Returns [`SampleError::InvalidPolicy`] if `P` is invalid.
    #[inline]
    pub fn sanitize(raw: T::Raw) -> Result<Self, SampleError> {
        P::validate()?;
        P::clip(T::sanitize_raw(raw)).map(Self::from_validated)
    }

    /// Return the external raw value.
    #[must_use]
    #[inline]
    pub fn get(self) -> T::Raw {
        T::to_raw(self.value)
    }

    /// Return the underlying validated storage carrier.
    #[must_use]
    #[inline]
    pub const fn into_storage(self) -> T::Storage {
        self.value
    }

    /// Strictly convert this sample to policy `Q` without clipping.
    /// # Errors
    /// Returns [`SampleError::InvalidPolicy`] or [`SampleError::OutOfRange`].
    #[inline]
    pub fn try_into_policy<Q: SamplePolicy<T>>(self) -> Result<Sample<T, Q>, SampleError> {
        Q::validate()?;
        Q::check(self.value)?;
        Ok(Sample::from_validated(self.value))
    }

    /// Convert this sample to policy `Q`, clamping into `Q`'s valid range.
    /// # Errors
    /// Returns [`SampleError::InvalidPolicy`] if `Q` is invalid.
    #[inline]
    pub fn clip_into_policy<Q: SamplePolicy<T>>(self) -> Result<Sample<T, Q>, SampleError> {
        Q::validate()?;
        Q::clip(self.value).map(Sample::from_validated)
    }

    #[inline]
    pub(crate) const fn from_validated(value: T::Storage) -> Self {
        Self {
            value,
            _policy: PhantomData,
        }
    }
}

/// Domain-dispatched addition and subtraction for [`Sample`] and [`crate::SampleSliceMut`].
pub trait SampleMath: SampleRepr {
    /// Checked domain addition.
    /// # Errors
    /// Returns [`SampleError`] on invalid policy, overflow, or out-of-range.
    fn checked_add_storage<P: SamplePolicy<Self>>(
        lhs: Self::Storage,
        rhs: Self::Storage,
    ) -> Result<Self::Storage, SampleError>;

    /// Checked domain subtraction.
    /// # Errors
    /// Returns [`SampleError`] on invalid policy, overflow, or out-of-range.
    fn checked_sub_storage<P: SamplePolicy<Self>>(
        lhs: Self::Storage,
        rhs: Self::Storage,
    ) -> Result<Self::Storage, SampleError>;

    /// Saturating domain addition clamped to `P`.
    /// # Errors
    /// Returns [`SampleError::InvalidPolicy`] or [`SampleError::NonFinite`].
    fn saturating_add_storage<P: SamplePolicy<Self>>(
        lhs: Self::Storage,
        rhs: Self::Storage,
    ) -> Result<Self::Storage, SampleError>;

    /// Saturating domain subtraction clamped to `P`.
    /// # Errors
    /// Returns [`SampleError::InvalidPolicy`] or [`SampleError::NonFinite`].
    fn saturating_sub_storage<P: SamplePolicy<Self>>(
        lhs: Self::Storage,
        rhs: Self::Storage,
    ) -> Result<Self::Storage, SampleError>;

    /// Checked domain negation.
    /// # Errors
    /// Returns [`SampleError`] on invalid policy, overflow, or out-of-range.
    fn checked_neg_storage<P: SamplePolicy<Self>>(
        value: Self::Storage,
    ) -> Result<Self::Storage, SampleError>;

    /// Saturating domain negation clamped to `P`.
    /// # Errors
    /// Returns [`SampleError::InvalidPolicy`] or [`SampleError::NonFinite`].
    fn saturating_neg_storage<P: SamplePolicy<Self>>(
        value: Self::Storage,
    ) -> Result<Self::Storage, SampleError>;
}

impl<T: SampleMath, P: SamplePolicy<T>> Sample<T, P> {
    /// Checked domain addition (`a + b` for floats; equilibrium-centered for integers).
    /// # Errors
    /// Returns [`SampleError`] on invalid policy, overflow, or out-of-range.
    #[inline]
    pub fn checked_add(self, rhs: Self) -> Result<Self, SampleError> {
        T::checked_add_storage::<P>(self.value, rhs.value).map(Self::from_validated)
    }

    /// Checked domain subtraction (`a - b` for floats; equilibrium-centered for integers).
    /// # Errors
    /// Returns [`SampleError`] on invalid policy, overflow, or out-of-range.
    #[inline]
    pub fn checked_sub(self, rhs: Self) -> Result<Self, SampleError> {
        T::checked_sub_storage::<P>(self.value, rhs.value).map(Self::from_validated)
    }

    /// Saturating domain addition clamped to policy `P`.
    /// # Errors
    /// Returns [`SampleError::InvalidPolicy`] or [`SampleError::NonFinite`].
    #[inline]
    pub fn saturating_add(self, rhs: Self) -> Result<Self, SampleError> {
        T::saturating_add_storage::<P>(self.value, rhs.value).map(Self::from_validated)
    }

    /// Saturating domain subtraction clamped to policy `P`.
    /// # Errors
    /// Returns [`SampleError::InvalidPolicy`] or [`SampleError::NonFinite`].
    #[inline]
    pub fn saturating_sub(self, rhs: Self) -> Result<Self, SampleError> {
        T::saturating_sub_storage::<P>(self.value, rhs.value).map(Self::from_validated)
    }

    /// Checked domain negation (`-self` for floats; equilibrium-centered for integers).
    /// # Errors
    /// Returns [`SampleError`] on invalid policy, overflow, or out-of-range.
    #[inline]
    pub fn checked_neg(self) -> Result<Self, SampleError> {
        T::checked_neg_storage::<P>(self.value).map(Self::from_validated)
    }

    /// Saturating domain negation clamped to policy `P`.
    /// # Errors
    /// Returns [`SampleError::InvalidPolicy`] or [`SampleError::NonFinite`].
    #[inline]
    pub fn saturating_neg(self) -> Result<Self, SampleError> {
        T::saturating_neg_storage::<P>(self.value).map(Self::from_validated)
    }
}
