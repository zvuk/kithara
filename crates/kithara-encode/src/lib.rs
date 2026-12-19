#[cfg(all(not(target_arch = "wasm32"), feature = "monkeys-audio"))]
mod ape;
mod config;
mod consts;
mod error;
mod factory;
#[cfg(not(target_arch = "wasm32"))]
mod offline;
mod session;
#[cfg(all(
    not(target_arch = "wasm32"),
    any(feature = "ffmpeg", feature = "fdk-aac")
))]
mod stream;
#[cfg(test)]
mod test_pcm;
#[cfg(test)]
pub(crate) use kithara_test_utils::bufpool as test_pools;
mod types;
pub mod wav;

#[cfg(all(not(target_arch = "wasm32"), feature = "fdk-aac"))]
mod fdk;
#[cfg(all(not(target_arch = "wasm32"), feature = "ffmpeg"))]
mod ffmpeg;

pub use config::{DEFAULT_MP3_BIT_RATE, EncodeConfig};
pub use error::{EncodeError, EncodeResult};
pub use factory::EncoderFactory;
#[cfg(all(not(target_arch = "wasm32"), feature = "ffmpeg"))]
pub use ffmpeg::flac::normalize_flac_codec_config;
pub use session::{
    CodecTiming, ContainerFinish, ContainerSession, ContainerWrite, EncoderFinish, EncoderSession,
    MixSidecarSpec, MixTrackEntry, SidecarFormat, project_mix_sidecar,
};
#[cfg(all(
    not(target_arch = "wasm32"),
    any(feature = "ffmpeg", feature = "fdk-aac")
))]
pub use stream::{StreamBackend, StreamEncoder};
pub use types::{
    BytesEncodeRequest, BytesEncodeTarget, EncodedAccessUnit, EncodedBytes, EncodedTrack,
    PackagedEncodeRequest, PcmSource,
};
pub use wav::{WAV_HEADER_BYTES, pcm_f32_wav_header};

#[cfg(doctest)]
#[doc = include_str!("../README.md")]
mod readme {}
