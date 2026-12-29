mod config;
mod core;
#[cfg(all(not(target_arch = "wasm32"), feature = "fdk-aac"))]
mod fdk;
#[cfg(feature = "opus")]
mod opus;
mod registry;
mod timing;
mod typed;

pub(crate) use core::SymphoniaCodec;

pub(crate) use config::SymphoniaConfig;
pub(super) use registry::{get_probe, get_probe_without_wave};
pub(crate) use typed::TypedDecoder;
#[cfg(any(test, feature = "mock"))]
pub(crate) use typed::reversed_stereo;
pub use typed::{Admission, PcmFormat};
