use core::marker::PhantomData;

use crate::{error::SampleError, repr::SampleRepr};

pub trait SamplePolicy<T: SampleRepr>: Copy + 'static {
    /// `true` iff every storage value valid under `T::try_from_raw` is valid under this policy.
    const IS_FULL_SCALE_COMPATIBLE: bool;

    /// # Errors
    /// Returns [`SampleError::InvalidPolicy`] when a bound is invalid for `T`.
    fn validate() -> Result<(), SampleError>;

    /// # Errors
    /// Returns [`SampleError::InvalidPolicy`] or [`SampleError::OutOfRange`].
    fn check(storage: T::Storage) -> Result<(), SampleError>;

    /// # Errors
    /// Returns [`SampleError::InvalidPolicy`] if the policy is invalid.
    fn clip(storage: T::Storage) -> Result<T::Storage, SampleError>;
}

#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Finite;

#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct FullScale;

/// Symmetric positive bound `[-limit, +limit]` around `T::EQUILIBRIUM`.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Bounded<L>(PhantomData<L>);

pub trait BoundSpec<T: SampleRepr>: Copy + 'static {
    /// # Errors
    /// Returns [`SampleError::InvalidPolicy`] if the bound is invalid.
    fn validate() -> Result<(), SampleError>;

    /// # Errors
    /// Returns [`SampleError::InvalidPolicy`] or [`SampleError::OutOfRange`].
    fn check(storage: T::Storage) -> Result<(), SampleError>;

    /// # Errors
    /// Returns [`SampleError::InvalidPolicy`] if the bound is invalid.
    fn clip(storage: T::Storage) -> Result<T::Storage, SampleError>;
}

impl<T: SampleRepr, L: BoundSpec<T>> SamplePolicy<T> for Bounded<L> {
    const IS_FULL_SCALE_COMPATIBLE: bool = false;

    #[inline]
    fn validate() -> Result<(), SampleError> {
        L::validate()
    }

    #[inline]
    fn check(storage: T::Storage) -> Result<(), SampleError> {
        L::check(storage)
    }

    #[inline]
    fn clip(storage: T::Storage) -> Result<T::Storage, SampleError> {
        L::clip(storage)
    }
}

/// Rational float bound `NUM / DEN` (defaults to `DEN = 1`, for example `RatioBound<1>` = `1.0`).
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RatioBound<const NUM: u16, const DEN: u16 = 1>;

/// Symmetric integer offset bound `LIMIT` around `T::EQUILIBRIUM`.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct IntOffset<const LIMIT: u64>;
