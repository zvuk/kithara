//! Scalar PCM representations, range policies, and borrowed sample slices.
//!
//! [`Sample::new`] preserves valid bits (`-0.0`, subnormals); [`Sample::sanitize`] maps
//! non-finite, subnormal, and `-0.0` floats to `+0.0`.
//!
//! ```compile_fail
//! use kithara_sample::{Finite, SampleSliceMut};
//! let mut buf = [0.0_f32; 4];
//! let mut v = SampleSliceMut::<f32, Finite>::try_from_raw_mut(&mut buf).unwrap();
//! let _: &mut [f32] = v.as_raw_mut();
//! ```
//! ```compile_fail
//! use kithara_sample::{Finite, SampleSlice};
//! let mut buf = [0.0_f32; 4];
//! let v = SampleSlice::<f32, Finite>::try_from_raw(&buf).unwrap();
//! buf[0] = f32::NAN;
//! assert_eq!(v.len(), 4);
//! ```
//! ```compile_fail
//! use kithara_sample::{FullScale, SampleSliceMut};
//! let mut buf = [128_u8; 4];
//! let v = SampleSliceMut::<u8, FullScale>::try_from_raw_mut(&mut buf).unwrap();
//! assert_eq!(buf[0] + v.len() as u8, 132);
//! ```
//! ```compile_fail
//! use kithara_sample::{FullScale, Sample};
//! let _: Sample<u8, FullScale> = Default::default();
//! ```

#[cfg(doctest)]
#[doc = include_str!("../README.md")]
mod readme {}

mod conversion;
mod dither;
mod error;
mod float;
mod int;
mod pcm24;
mod policy;
mod repr;
mod sample;
mod slice;

pub use conversion::{
    ConvertFrom, RoundNearest, Truncate, pcm16_to_f32, quantize_pcm16, round_pcm16_scaled,
};
pub use dither::TpdfDither;
pub use error::{SampleError, SliceError};
pub use float::FloatSample;
pub use int::IntSample;
pub use pcm24::{I24, U24};
pub use policy::{BoundSpec, Bounded, Finite, FullScale, IntOffset, RatioBound, SamplePolicy};
pub use repr::{RawLayoutRepr, SampleDomain, SampleRepr, sanitize};
pub use sample::{Sample, SampleMath};
pub use slice::{SampleSlice, SampleSliceMut, SplitMut};
