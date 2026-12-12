pub(crate) mod codec;
pub(crate) mod consts;
pub(crate) mod converter;
pub(crate) mod demuxer;
pub(crate) mod file;
pub(crate) mod flac;

pub(crate) use codec::AppleCodec;
pub(crate) use converter::embedded_target_output_rate;
pub(crate) use demuxer::{AppleAudioFileDemuxer, SourceOpenMode};
