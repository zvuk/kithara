#[cfg(any(
    apple_backend,
    android_backend,
    feature = "symphonia",
    all(test, feature = "android", feature = "symphonia")
))]
mod adts;
mod backend;
mod build;
mod config;
mod inner;
#[cfg(any(android_backend, apple_backend, feature = "symphonia"))]
mod mpeg;
mod origin;
#[cfg(any(
    apple_backend,
    android_backend,
    feature = "symphonia",
    all(test, feature = "android", feature = "symphonia")
))]
mod reader;
mod segment;
#[cfg(feature = "symphonia")]
pub(crate) mod software;
#[cfg(any(apple_backend, feature = "symphonia"))]
mod transport;
#[cfg(any(android_backend, all(test, feature = "android", feature = "symphonia")))]
mod wave;
pub use config::{DecoderConfig, DecoderResamplerConfig};
pub use inner::{DecoderBackend, DecoderFactory};
