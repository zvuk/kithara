#![deny(unsafe_code)]
#![cfg_attr(all(test, rtsan, not(rtsan_standalone)), feature(sanitize))]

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
#[cfg(any(symphonia_demuxer, test))]
mod metadata;
mod mp4;
#[cfg(any(android_backend, all(test, feature = "android", feature = "symphonia")))]
mod pcm;
mod probe;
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
#[cfg(all(test, symphonia_demuxer, not(android_backend)))]
#[path = "android/layout.rs"]
mod android_contract;
#[cfg(apple_backend)]
mod apple;

#[cfg(android_backend)]
pub use android::codec::AndroidPcm16Decoder;
pub use codec::CodecPriming;
#[cfg(feature = "symphonia")]
pub use composed::TypedStream;
pub use error::{DecodeError, DecodeResult, ErrorClass};
pub use factory::{DecoderBackend, DecoderConfig, DecoderFactory, DecoderResamplerConfig};
pub use gapless::{
    GaplessInfo, GaplessMode, GaplessOutput, GaplessTailCompensation, GaplessTrimmer,
};
#[cfg(all(feature = "symphonia", any(test, feature = "mock")))]
pub use symphonia::reversed_stereo;
#[cfg(feature = "symphonia")]
pub use symphonia::{Admission, PcmFormat};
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
