//! Portable PCM/WAV sessions and optional native audio encoders.
//! Use [`EncodeConfig`], [`EncoderSession`] and [`ContainerSession`] for continuous
//! output, or [`EncoderFactory`] for finite native encoding:
//! ```ignore
//! use kithara_encode::{BytesEncodeRequest, BytesEncodeTarget, EncoderFactory};
//! let encoded = EncoderFactory::encode_bytes(&BytesEncodeRequest {
//!     pcm: &pcm_source,
//!     target: BytesEncodeTarget::Mp3,
//!     bit_rate: None,
//! })?;
//! ```

mod config;
mod error;
mod factory;
#[cfg(not(target_arch = "wasm32"))]
mod native;
mod session;
#[cfg(test)]
mod test_pcm;
#[cfg(test)]
pub(crate) use kithara_test_utils::bufpool as test_pools;
mod types;
#[cfg(target_arch = "wasm32")]
mod wasm;

pub use config::EncodeConfig;
pub use error::{EncodeError, EncodeResult};
pub use factory::EncoderFactory;
#[cfg(not(target_arch = "wasm32"))]
use native::OfflineEncoder;
#[cfg(all(not(target_arch = "wasm32"), feature = "ffmpeg"))]
pub use native::normalize_flac_codec_config;
#[cfg(all(
    not(target_arch = "wasm32"),
    any(feature = "ffmpeg", feature = "fdk-aac")
))]
pub use native::{StreamBackend, StreamEncoder};
pub use session::{ContainerFinish, ContainerSession, ContainerWrite, EncoderSession};
pub use types::{
    BytesEncodeRequest, BytesEncodeTarget, EncodedAccessUnit, EncodedBytes, EncodedTrack,
    PackagedEncodeRequest, PcmSource,
};
#[cfg(target_arch = "wasm32")]
use wasm::OfflineEncoder;
mod consts;

#[cfg(doctest)]
#[doc = include_str!("../README.md")]
mod readme {}
