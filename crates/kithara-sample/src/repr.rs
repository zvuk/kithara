//! Open scalar PCM representation trait and built-in implementations.

use ordered_float::NotNan;

use crate::{
    error::SampleError,
    policy::{Finite, FullScale, SamplePolicy},
};

pub(crate) mod sealed {
    pub trait Sealed {}
}

/// Numeric domain of a [`SampleRepr`].
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub enum SampleDomain {
    /// IEEE floating-point PCM centered at `+0.0`.
    Float,
    /// Two's-complement signed linear integer PCM centered at `0`.
    SignedInt,
    /// Offset-binary unsigned linear integer PCM centered at `1 << (BIT_DEPTH - 1)`.
    UnsignedInt,
}

/// Open trait describing a scalar PCM representation.
///
/// External crates can implement `SampleRepr` safely without `unsafe` to plug
/// custom formats (such as `I20`, `f16`, or packed `[u8; 3]`) into [`crate::Sample`]
/// and [`crate::SampleSlice`].
pub trait SampleRepr: Sized + Copy + 'static {
    /// External / wire representation type.
    type Raw: Copy + core::fmt::Debug;
    /// Internal invariant-enforced storage carrier.
    type Storage: Copy;
    /// Default range policy for `Sample<Self>`.
    type DefaultPolicy: SamplePolicy<Self>;
    /// Numeric domain of the representation.
    const DOMAIN: SampleDomain;
    /// Nominal bit depth (`8`, `16`, `24`, `32`, `64`, or custom).
    const BIT_DEPTH: u16;
    /// Physical silence value (midpoint for unsigned PCM, zero for signed/float).
    const EQUILIBRIUM: Self::Storage;
    /// `true` iff every bit pattern of `Raw` satisfies `DefaultPolicy`.
    const ALL_RAW_VALID: bool;

    /// Validate `raw` and convert it into the representation's storage carrier.
    ///
    /// # Errors
    ///
    /// Returns [`SampleError::NonFinite`] for non-finite floats or
    /// [`SampleError::InvalidRawCarrier`] for invalid raw carriers.
    fn try_from_raw(raw: Self::Raw) -> Result<Self::Storage, SampleError>;

    /// Extract the raw value from a validated storage carrier.
    fn to_raw(storage: Self::Storage) -> Self::Raw;

    /// Sanitize an arbitrary raw value into a valid storage carrier without failing.
    fn sanitize_raw(raw: Self::Raw) -> Self::Storage;
}

/// Sanitize a raw sample value for representation `T`.
#[must_use]
#[inline]
pub fn sanitize<T: SampleRepr>(raw: T::Raw) -> T::Raw {
    T::to_raw(T::sanitize_raw(raw))
}

/// Sealed marker proving `Self::Storage` has identical layout and bit validity to `Self::Raw`.
///
/// # Safety
///
/// Implementors must guarantee `size_of::<Self::Storage>() == size_of::<Self::Raw>()`,
/// `align_of::<Self::Storage>() == align_of::<Self::Raw>()`, and that every validated
/// `Self::Raw` bit pattern is a valid `Self::Storage` bit pattern (and vice versa).
pub unsafe trait RawLayoutRepr: SampleRepr + sealed::Sealed {}

macro_rules! impl_float_repr {
    ($ty:ty, $bits:expr) => {
        impl sealed::Sealed for $ty {}
        impl SampleRepr for $ty {
            type Raw = $ty;
            type Storage = NotNan<$ty>;
            type DefaultPolicy = Finite;
            const DOMAIN: SampleDomain = SampleDomain::Float;
            const BIT_DEPTH: u16 = $bits;
            // SAFETY: `+0.0` is finite and never `NaN`.
            const EQUILIBRIUM: NotNan<$ty> = unsafe { NotNan::new_unchecked(0.0) };
            const ALL_RAW_VALID: bool = false;
            #[inline]
            fn try_from_raw(raw: $ty) -> Result<NotNan<$ty>, SampleError> {
                if raw.is_finite() {
                    NotNan::new(raw).map_err(|_| SampleError::NonFinite)
                } else {
                    Err(SampleError::NonFinite)
                }
            }
            #[inline]
            fn to_raw(storage: NotNan<$ty>) -> $ty {
                storage.into_inner()
            }
            #[inline]
            fn sanitize_raw(raw: $ty) -> NotNan<$ty> {
                let clean = if raw.is_normal() { raw } else { 0.0 };
                NotNan::new(clean).unwrap_or(Self::EQUILIBRIUM)
            }
        }
        // SAFETY: `NotNan<T>` is `#[repr(transparent)]` over `T`, and `try_from_raw` rejects `NaN`.
        unsafe impl RawLayoutRepr for $ty {}
    };
}

impl_float_repr!(f32, 32);
impl_float_repr!(f64, 64);

macro_rules! impl_native_int_repr {
    ($ty:ty, $domain:expr, $bits:expr, $eq:expr) => {
        impl sealed::Sealed for $ty {}
        impl SampleRepr for $ty {
            type Raw = $ty;
            type Storage = $ty;
            type DefaultPolicy = FullScale;
            const DOMAIN: SampleDomain = $domain;
            const BIT_DEPTH: u16 = $bits;
            const EQUILIBRIUM: $ty = $eq;
            const ALL_RAW_VALID: bool = true;
            #[inline]
            fn try_from_raw(raw: $ty) -> Result<$ty, SampleError> {
                Ok(raw)
            }
            #[inline]
            fn to_raw(storage: $ty) -> $ty {
                storage
            }
            #[inline]
            fn sanitize_raw(raw: $ty) -> $ty {
                raw
            }
        }
        // SAFETY: `Self::Storage` is `Self::Raw` (`Self`).
        unsafe impl RawLayoutRepr for $ty {}
    };
}

impl_native_int_repr!(i8, SampleDomain::SignedInt, 8, 0);
impl_native_int_repr!(i16, SampleDomain::SignedInt, 16, 0);
impl_native_int_repr!(i32, SampleDomain::SignedInt, 32, 0);
impl_native_int_repr!(i64, SampleDomain::SignedInt, 64, 0);

impl_native_int_repr!(u8, SampleDomain::UnsignedInt, 8, 1_u8 << 7);
impl_native_int_repr!(u16, SampleDomain::UnsignedInt, 16, 1_u16 << 15);
impl_native_int_repr!(u32, SampleDomain::UnsignedInt, 32, 1_u32 << 31);
impl_native_int_repr!(u64, SampleDomain::UnsignedInt, 64, 1_u64 << 63);
