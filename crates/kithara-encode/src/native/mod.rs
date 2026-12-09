#[cfg(feature = "monkeys-audio")]
mod ape;
#[cfg(feature = "fdk-aac")]
mod fdk;
#[cfg(feature = "ffmpeg")]
mod ffmpeg;
mod offline;
#[cfg(any(feature = "ffmpeg", feature = "fdk-aac"))]
mod stream;

#[cfg(feature = "ffmpeg")]
pub use ffmpeg::flac::normalize_flac_codec_config;
pub(crate) use offline::OfflineEncoder;
#[cfg(any(feature = "ffmpeg", feature = "fdk-aac"))]
pub use stream::{StreamBackend, StreamEncoder};
