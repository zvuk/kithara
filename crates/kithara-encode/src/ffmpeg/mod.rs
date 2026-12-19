//! FFmpeg-backed audio encoders.

pub(crate) mod aac;
pub(crate) mod bytes;
mod core;
pub(crate) mod flac;
pub(crate) mod mp3;
pub(crate) mod pcm;
pub(crate) mod stream;

pub(crate) use self::core::{
    PacketCodec, RebaseRates, build_direct_filter, collect_encoded_packets,
    ensure_ffmpeg_initialized, find_encoder,
};
