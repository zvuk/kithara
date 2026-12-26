#![forbid(unsafe_code)]
#![deny(
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::panic
)]

mod backend;
mod buffer;
#[cfg(test)]
mod buffer_tests;
mod consts;
mod conversion;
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
/// Parameter smoothing and A/B mixing owned by firewheel, re-exported at one
/// workspace path. A re-export can become a local type later without caller
/// changes.
pub mod param;
/// Typed PCM gain, add, scale-add and downmix without float staging.
pub mod pcm;
/// Real FFT lengths supported by every backend. With `spectrum`, also adds
/// Hann-windowed real FFT, complex spectral difference, and frame
/// autocorrelation.
pub mod spectrum;
mod stateful;
mod vector;
/// Centred window sums and maxima over caller-owned slices.
pub mod window;

#[cfg(feature = "routes")]
pub use backend::route::table::measured as routes;
pub use backend::sanitize;
pub use buffer::{
    append_interleaved, append_interleaved_typed, deinterleave_channels_into_at,
    deinterleave_typed_into_at, interleave_into, interleave_typed_into, permute_typed_channels,
};
pub use conversion::{f32_to_pcm16, f32_to_pcm16_dithered, pcm16le_to_f32};
pub use layout::{deinterleave_channel_major, deinterleave_variable, downmix};
pub use stateful::{PreparedStorage, StatefulSample};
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
