//! Allocation-free, panic-free vector DSP over planar `f32`, without implicit
//! sanitization. Layout kernels match `fast_interleave`; strided channel-major
//! operations need no plane-reference slices. Apple uses Accelerate; other targets
//! select `fearless_simd` by CPU capability. `filter` supplies denormal-safe biquads,
//! `interp` supplies fractional sampling and rate ramps, and feature-gated
//! `spectrum` supplies Hann-windowed real FFT, complex spectral difference
//! and autocorrelation. `delay` holds planar frame history in storage taken
//! from the caller's buffer region. `sum_squares` reduces energy; `downmix`
//! averages channels.
//! Element-wise kernels (`ramp`, `div`, `affine`, `sub`, `scale_add`,
//! `mul_add`, `add`) and `fade::gains` compose vector fades.
#![forbid(unsafe_code)]
#![deny(
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::panic
)]

mod backend;
mod buffer;
mod consts;
/// Clock-free parameter progression in f64.
pub mod curve;
/// Prepared planar frame history read before each write.
pub mod delay;
/// Ordered target-gain recursion, windowed target minimum and stateless interval
/// peak linking.
pub mod envelope;
/// Fade curves: one lexicon for firewheel's `MixDSP` and every crossfade gain.
pub mod fade;
/// Biquad and state-variable filters, LR4 crossovers over channel planes and
/// their designs.
pub mod filter;
/// Window interpolation at fractional positions and the rate ramps that
/// place them.
pub mod interp;
mod layout;
/// Parameter smoothing and A/B mixing owned by firewheel, re-exported as the
/// one import path the workspace uses; a re-export can later become a local
/// type of the same name without touching consumers.
pub mod param;
/// Real FFT lengths every backend runs; with the `spectrum` feature, the real
/// FFT over a Hann window, the complex spectral difference of its bins, and
/// the autocorrelation of a frame.
pub mod spectrum;
mod vector;

#[cfg(feature = "routes")]
pub use backend::route::table::measured as routes;
pub use backend::sanitize;
pub use buffer::{append_interleaved, deinterleave_channels_into_at, interleave_into};
pub use layout::{deinterleave_channel_major, deinterleave_variable, downmix};
pub use vector::{
    add, affine, crossfade_linear, div, last_loud, mul_add, multiply_in_place,
    multiply_squared_in_place, narrow_f64, ramp, ratio_ramp, scale_add, scale_in_place, sine_f64,
    sub, sum_squares,
};

#[cfg(doctest)]
#[doc = include_str!("../README.md")]
mod readme {}

#[cfg(doctest)]
#[doc = include_str!("../../../docs/guides/performance/dsp-layout.md")]
mod guide_perf_dsp_layout {}
