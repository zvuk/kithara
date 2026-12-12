#![forbid(unsafe_code)]

mod consts;

/// The gapless request shape is portable; the muxer is native-only.
pub mod fmp4;
#[cfg(all(feature = "native", not(target_arch = "wasm32")))]
pub mod hls_manifest;
pub mod reconstruction;
pub mod reference;
pub mod signal;
#[cfg(all(feature = "native", not(target_arch = "wasm32")))]
pub mod store;
#[cfg(all(feature = "native", not(target_arch = "wasm32")))]
pub mod variant_input;

#[cfg(doctest)]
#[doc = include_str!("../README.md")]
mod readme {}
