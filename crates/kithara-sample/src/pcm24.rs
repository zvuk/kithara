//! 24-bit linear PCM integer carriers aligned in 4-byte storage with 3-byte wire packing.

use crate::{
    error::SampleError,
    policy::FullScale,
    repr::{RawLayoutRepr, SampleDomain, SampleRepr, sealed},
};

macro_rules! impl_pcm24_core {
    ($ty:ident, $raw:ty, $domain:expr, $eq:expr) => {
        impl $ty {
            /// Return the underlying 32-bit carrier value.
            #[must_use]
            #[inline]
            pub const fn get(self) -> $raw {
                self.raw
            }
            /// Pack this sample into 3 little-endian bytes.
            #[must_use]
            #[inline]
            pub const fn to_le_bytes(self) -> [u8; 3] {
                let [b0, b1, b2, _] = self.raw.to_le_bytes();
                [b0, b1, b2]
            }
            /// Pack this sample into 3 big-endian bytes.
            #[must_use]
            #[inline]
            pub const fn to_be_bytes(self) -> [u8; 3] {
                let [_, b1, b2, b3] = self.raw.to_be_bytes();
                [b1, b2, b3]
            }
        }
        impl sealed::Sealed for $ty {}
        impl SampleRepr for $ty {
            type Raw = $raw;
            type Storage = Self;
            type DefaultPolicy = FullScale;
            const DOMAIN: SampleDomain = $domain;
            const BIT_DEPTH: u16 = 24;
            const EQUILIBRIUM: Self = $eq;
            const ALL_RAW_VALID: bool = false;
            #[inline]
            fn try_from_raw(raw: $raw) -> Result<Self, SampleError> {
                Self::try_new(raw)
            }
            #[inline]
            fn to_raw(storage: Self) -> $raw {
                storage.raw
            }
            #[inline]
            fn sanitize_raw(raw: $raw) -> Self {
                Self {
                    raw: raw.clamp(Self::MIN, Self::MAX),
                }
            }
        }
        // SAFETY: `$ty` is `#[repr(transparent)]` over `$raw` (`Self::Raw`).
        unsafe impl RawLayoutRepr for $ty {}
    };
}

/// Signed 24-bit PCM sample stored right-aligned in a 4-byte `i32` (`[-2^23, 2^23 - 1]`).
#[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(transparent)]
pub struct I24 {
    raw: i32,
}

impl I24 {
    /// Minimum representable signed 24-bit sample (`-2^23`).
    pub const MIN: i32 = -(1 << 23);
    /// Maximum representable signed 24-bit sample (`2^23 - 1`).
    pub const MAX: i32 = (1 << 23) - 1;
    /// Physical silence (`0`).
    pub const ZERO: Self = Self { raw: 0 };

    /// Construct a validated `I24` from a sign-extended `i32`.
    /// # Errors
    /// Returns [`SampleError::InvalidRawCarrier`] if `raw` lies outside `[Self::MIN, Self::MAX]`.
    #[inline]
    pub const fn try_new(raw: i32) -> Result<Self, SampleError> {
        if raw < Self::MIN || raw > Self::MAX {
            return Err(SampleError::InvalidRawCarrier);
        }
        Ok(Self { raw })
    }

    /// Unpack a 3-byte little-endian signed 24-bit sample with sign extension.
    #[must_use]
    #[inline]
    pub const fn from_le_bytes(b: [u8; 3]) -> Self {
        let s = if b[2] & 0x80 != 0 { 0xff } else { 0 };
        Self {
            raw: i32::from_le_bytes([b[0], b[1], b[2], s]),
        }
    }

    /// Unpack a 3-byte big-endian signed 24-bit sample with sign extension.
    #[must_use]
    #[inline]
    pub const fn from_be_bytes(b: [u8; 3]) -> Self {
        let s = if b[0] & 0x80 != 0 { 0xff } else { 0 };
        Self {
            raw: i32::from_be_bytes([s, b[0], b[1], b[2]]),
        }
    }
}

impl_pcm24_core!(I24, i32, SampleDomain::SignedInt, Self::ZERO);

/// Unsigned 24-bit PCM sample stored right-aligned in a 4-byte `u32` (`[0, 2^24 - 1]`).
#[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(transparent)]
pub struct U24 {
    raw: u32,
}

impl U24 {
    /// Minimum representable unsigned 24-bit sample (`0`).
    pub const MIN: u32 = 0;
    /// Maximum representable unsigned 24-bit sample (`2^24 - 1`).
    pub const MAX: u32 = (1 << 24) - 1;
    /// Physical silence midpoint (`2^23`).
    pub const MIDPOINT: Self = Self { raw: 1 << 23 };

    /// Construct a validated `U24` from a zero-extended `u32`.
    /// # Errors
    /// Returns [`SampleError::InvalidRawCarrier`] if any upper 8 bits are set.
    #[inline]
    pub const fn try_new(raw: u32) -> Result<Self, SampleError> {
        if raw > Self::MAX {
            return Err(SampleError::InvalidRawCarrier);
        }
        Ok(Self { raw })
    }

    /// Unpack a 3-byte little-endian unsigned 24-bit sample.
    #[must_use]
    #[inline]
    pub const fn from_le_bytes(b: [u8; 3]) -> Self {
        Self {
            raw: u32::from_le_bytes([b[0], b[1], b[2], 0]),
        }
    }

    /// Unpack a 3-byte big-endian unsigned 24-bit sample.
    #[must_use]
    #[inline]
    pub const fn from_be_bytes(b: [u8; 3]) -> Self {
        Self {
            raw: u32::from_be_bytes([0, b[0], b[1], b[2]]),
        }
    }
}

impl_pcm24_core!(U24, u32, SampleDomain::UnsignedInt, Self::MIDPOINT);
