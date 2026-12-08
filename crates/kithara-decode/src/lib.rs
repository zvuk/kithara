#![deny(unsafe_code)]
#![cfg_attr(all(test, rtsan, not(rtsan_standalone)), feature(sanitize))]

//! Audio decoding through Symphonia, Apple `AudioToolbox` or Android `MediaCodec`.
//! Use [`DecoderFactory`] to select a backend from media information.
//!
//! ```ignore
//! use kithara_decode::{DecoderFactory, DecoderConfig};
//!
//! let decoder = DecoderFactory::create_from_media_info(source, &media_info, config)?;
//! ```

#[cfg(feature = "ape")]
mod ape;
#[cfg(symphonia_demuxer)]
mod channel_layout;
mod codec;
mod composed;
pub mod delay;
mod demuxer;
mod error;
mod factory;
mod fmp4;
mod gapless;
mod mp4;
#[cfg(any(android_backend, all(test, feature = "android", feature = "symphonia")))]
mod pcm;
mod resampled;
#[cfg(symphonia_demuxer)]
mod symphonia;
#[cfg(test)]
pub(crate) use kithara_test_utils::bufpool as test_pools;
mod traits;
mod types;
#[cfg(all(target_arch = "wasm32", feature = "webcodecs"))]
mod webcodecs;

#[cfg(any(test, feature = "mock"))]
pub mod mock;

#[cfg(android_backend)]
mod android;
#[cfg(all(test, feature = "android", not(android_backend)))]
#[path = "android/layout.rs"]
mod android_contract;
#[cfg(apple_backend)]
mod apple;

pub use codec::CodecPriming;
pub use error::{DecodeError, DecodeResult, ErrorClass};
pub use factory::{DecoderBackend, DecoderConfig, DecoderFactory, DecoderResamplerConfig};
pub use gapless::{
    GaplessInfo, GaplessMode, GaplessOutput, GaplessTailCompensation, GaplessTrimmer,
};
pub use traits::{
    Decoder, DecoderChunkOutcome, DecoderInput, DecoderSeekOutcome, InputReadOutcome, InputState,
    LandingClock, PrepareWait,
};
pub use types::{DecoderDuration, DecoderTrackInfo, GaplessProfile, PcmOrigin, TrackMetadata};
#[cfg(all(target_arch = "wasm32", feature = "webcodecs"))]
pub use webcodecs::probe::spawn_webcodecs_probe;
mod consts;

#[cfg(doctest)]
#[doc = include_str!("../README.md")]
mod readme {}
