#[cfg(test)]
use std::num::NonZeroU32;

#[cfg(test)]
pub(crate) const INTERLEAVED_RATE: NonZeroU32 =
    NonZeroU32::new(48_000).expect("48 kHz is non-zero");

#[cfg(test)]
pub(crate) const FRAME_RATE: NonZeroU32 = NonZeroU32::new(44_100).expect("44.1 kHz is non-zero");

#[cfg(test)]
pub(crate) const BLOCK_FRAMES: usize = 480;

pub(crate) const NANOS_PER_SECOND: u128 = 1_000_000_000;

pub(crate) const F64_EXP_BIAS: u32 = 1023;
pub(crate) const F64_MANTISSA_BITS: u32 = 52;
pub(crate) const Q32_SHIFT: u32 = 32;

/// Output frames whose transient advances one approach-cursor refill
/// evaluates together, so their independent `exp_m1` calls overlap instead of
/// each serializing behind its frame's carry.
pub(crate) const TRANSIENT_BLOCK: usize = 8;
