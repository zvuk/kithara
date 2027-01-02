#![deny(unsafe_code)]

//! Sample-rate resampler contracts and backend adapters.

#[cfg(any(target_os = "macos", target_os = "ios"))]
pub mod apple;
mod backend;
mod capabilities;
mod config;
mod error;
mod factory;
#[cfg(feature = "resample-glide")]
pub mod glide;
mod mode;
mod mono;
#[cfg(feature = "resample-rubato")]
pub mod rubato;
#[cfg(test)]
pub(crate) use kithara_test_utils::bufpool as test_pools;
mod traits;

pub use backend::{NoResamplerBackend, ResamplerBackend, ResamplerSample};
pub use capabilities::{BackendDither, DitherRoute, ResamplerCapabilities};
pub use config::{
    RatioGlide, ResamplerConfig, ResamplerOptions, ResamplerQuality, ResamplerSettings,
};
pub use error::{ResamplerBuildError, ResamplerError};
pub use factory::create_resampler;
pub use mode::ResamplerMode;
pub use mono::{MonoStream, MonoStreamConfig};
pub use traits::{Resampler, ResamplerControl, ResamplerProcess, ResamplerProcessTag};

#[cfg(all(doctest, feature = "resample-glide"))]
#[doc = include_str!("../README.md")]
mod readme {}
