use wasm_bindgen::JsValue;

use super::marshal::{discriminant, get_f64, get_str, get_u64};
use crate::types::{
    FfiAudioCodecKind, FfiCancelReason, FfiContainerKind, FfiDecodeErrorClass, FfiDecodeErrorKind,
    FfiDecoderBackend, FfiDecoderChangeCause, FfiFrameDomain, FfiItemStatus, FfiKeyFailureStage,
    FfiKeySource, FfiPlaybackResamplerKind, FfiResamplerKind, FfiTotalBytesSource,
    FfiTrackFailureKind,
};

pub(crate) struct ItemDecode;

impl ItemDecode {
    pub(crate) fn decode_audio_codec_kind(value: Option<String>) -> FfiAudioCodecKind {
        match value.as_deref() {
            Some("AacLc") => FfiAudioCodecKind::AacLc,
            Some("AacHe") => FfiAudioCodecKind::AacHe,
            Some("AacHeV2") => FfiAudioCodecKind::AacHeV2,
            Some("Mp3") => FfiAudioCodecKind::Mp3,
            Some("Flac") => FfiAudioCodecKind::Flac,
            Some("Vorbis") => FfiAudioCodecKind::Vorbis,
            Some("Opus") => FfiAudioCodecKind::Opus,
            Some("Alac") => FfiAudioCodecKind::Alac,
            Some("Pcm") => FfiAudioCodecKind::Pcm,
            Some("Adpcm") => FfiAudioCodecKind::Adpcm,
            Some("Ape") => FfiAudioCodecKind::Ape,
            _ => FfiAudioCodecKind::Unknown,
        }
    }

    pub(crate) fn decode_cancel_reason(value: Option<String>) -> Option<FfiCancelReason> {
        match value.as_deref() {
            Some("EpochCancel") => Some(FfiCancelReason::EpochCancel),
            Some("PeerCancel") => Some(FfiCancelReason::PeerCancel),
            Some("DownloaderShutdown") => Some(FfiCancelReason::DownloaderShutdown),
            Some("BeforeStart") => Some(FfiCancelReason::BeforeStart),
            _ => None,
        }
    }

    pub(crate) fn decode_container_kind(value: Option<String>) -> FfiContainerKind {
        match value.as_deref() {
            Some("Mp4") => FfiContainerKind::Mp4,
            Some("Fmp4") => FfiContainerKind::Fmp4,
            Some("MpegTs") => FfiContainerKind::MpegTs,
            Some("MpegAudio") => FfiContainerKind::MpegAudio,
            Some("Adts") => FfiContainerKind::Adts,
            Some("Flac") => FfiContainerKind::Flac,
            Some("Wav") => FfiContainerKind::Wav,
            Some("Ogg") => FfiContainerKind::Ogg,
            Some("Caf") => FfiContainerKind::Caf,
            Some("Mkv") => FfiContainerKind::Mkv,
            Some("Aiff") => FfiContainerKind::Aiff,
            Some("Ape") => FfiContainerKind::Ape,
            _ => FfiContainerKind::Unknown,
        }
    }

    pub(crate) fn decode_decode_error_class(value: Option<String>) -> FfiDecodeErrorClass {
        match value.as_deref() {
            Some("Interrupted") => FfiDecodeErrorClass::Interrupted,
            Some("VariantChange") => FfiDecodeErrorClass::VariantChange,
            Some("Other") => FfiDecodeErrorClass::Other,
            _ => FfiDecodeErrorClass::Unknown,
        }
    }

    pub(crate) fn decode_decode_error_kind(data: &JsValue) -> Option<FfiDecodeErrorKind> {
        let value = get_str(data, "decode_kind");
        Some(match value.as_deref() {
            Some("Io") => FfiDecodeErrorKind::Io,
            Some("UnsupportedCodec") => FfiDecodeErrorKind::UnsupportedCodec,
            Some("UnsupportedContainer") => FfiDecodeErrorKind::UnsupportedContainer,
            Some("InvalidData") => FfiDecodeErrorKind::InvalidData,
            Some("SeekFailed") => FfiDecodeErrorKind::SeekFailed,
            Some("SeekOutOfRange") => FfiDecodeErrorKind::SeekOutOfRange,
            Some("Parse") => FfiDecodeErrorKind::Parse,
            Some("ProbeFailed") => FfiDecodeErrorKind::ProbeFailed,
            Some("BackendUnavailable") => FfiDecodeErrorKind::BackendUnavailable,
            Some("InvalidSampleRate") => FfiDecodeErrorKind::InvalidSampleRate,
            Some("BackendStatus") => FfiDecodeErrorKind::BackendStatus,
            Some("Interrupted") => FfiDecodeErrorKind::Interrupted,
            Some("Backend") => FfiDecodeErrorKind::Backend,
            Some("Refused") => FfiDecodeErrorKind::Refused {
                status: Self::number_u16(data, "decode_status")?,
                retry_after_secs: get_u64(data, "decode_retry_after_secs"),
            },
            _ => FfiDecodeErrorKind::Unknown,
        })
    }

    pub(crate) fn decode_decoder_backend(value: Option<String>) -> FfiDecoderBackend {
        match value.as_deref() {
            Some("Symphonia") => FfiDecoderBackend::Symphonia,
            Some("Apple") => FfiDecoderBackend::Apple,
            Some("Android") => FfiDecoderBackend::Android,
            _ => FfiDecoderBackend::Unknown,
        }
    }

    pub(crate) fn decode_decoder_change_cause(value: Option<String>) -> FfiDecoderChangeCause {
        match value.as_deref() {
            Some("Initial") => FfiDecoderChangeCause::Initial,
            Some("VariantSwitch") => FfiDecoderChangeCause::VariantSwitch,
            Some("FormatBoundary") => FfiDecoderChangeCause::FormatBoundary,
            Some("HostRateChange") => FfiDecoderChangeCause::HostRateChange,
            _ => FfiDecoderChangeCause::Unknown,
        }
    }

    pub(crate) fn decode_frame_domain(value: Option<String>) -> FfiFrameDomain {
        match value.as_deref() {
            Some("Source") => FfiFrameDomain::Source,
            Some("Output") => FfiFrameDomain::Output,
            _ => FfiFrameDomain::Unknown,
        }
    }

    pub(crate) fn decode_item_status(code: f64) -> FfiItemStatus {
        const READY_TO_PLAY: u32 = 1;
        const FAILED: u32 = 2;
        match discriminant(code) {
            READY_TO_PLAY => FfiItemStatus::ReadyToPlay,
            FAILED => FfiItemStatus::Failed,
            _ => FfiItemStatus::Unknown,
        }
    }

    pub(crate) fn decode_key_failure_stage(value: Option<String>) -> FfiKeyFailureStage {
        match value.as_deref() {
            Some("Network") => FfiKeyFailureStage::Network,
            Some("BodyCollect") => FfiKeyFailureStage::BodyCollect,
            Some("Processor") => FfiKeyFailureStage::Processor,
            Some("Missing") => FfiKeyFailureStage::Missing,
            _ => FfiKeyFailureStage::Unknown,
        }
    }

    pub(crate) fn decode_key_source(value: Option<String>) -> FfiKeySource {
        match value.as_deref() {
            Some("Network") => FfiKeySource::Network,
            Some("DiskCache") => FfiKeySource::DiskCache,
            Some("MemCache") => FfiKeySource::MemCache,
            _ => FfiKeySource::Unknown,
        }
    }

    pub(crate) fn decode_playback_resampler_kind(
        value: Option<String>,
    ) -> FfiPlaybackResamplerKind {
        match value.as_deref() {
            Some("Rubato") => FfiPlaybackResamplerKind::Rubato,
            Some("Glide") => FfiPlaybackResamplerKind::Glide,
            Some("None") => FfiPlaybackResamplerKind::None,
            _ => FfiPlaybackResamplerKind::Unknown,
        }
    }

    pub(crate) fn decode_resampler_kind(value: Option<String>) -> FfiResamplerKind {
        match value.as_deref() {
            Some("Rubato") => FfiResamplerKind::Rubato,
            Some("Apple") => FfiResamplerKind::Apple,
            Some("Glide") => FfiResamplerKind::Glide,
            Some("None") => FfiResamplerKind::None,
            _ => FfiResamplerKind::Unknown,
        }
    }

    pub(crate) fn decode_total_bytes_source(value: Option<String>) -> FfiTotalBytesSource {
        match value.as_deref() {
            Some("CommittedLen") => FfiTotalBytesSource::CommittedLen,
            Some("ContentLength") => FfiTotalBytesSource::ContentLength,
            _ => FfiTotalBytesSource::Unknown,
        }
    }

    pub(crate) fn decode_track_failure_kind(data: &JsValue) -> Option<FfiTrackFailureKind> {
        let value = get_str(data, "reason");
        Some(match value.as_deref() {
            Some("Decode") => FfiTrackFailureKind::Decode {
                kind: Self::decode_decode_error_kind(data)?,
            },
            Some("RecreateFailed") => FfiTrackFailureKind::RecreateFailed {
                offset: Self::number_u64(data, "offset")?,
            },
            Some("SourceCancelled") => FfiTrackFailureKind::SourceCancelled,
            Some("ChannelClosed") => FfiTrackFailureKind::ChannelClosed,
            Some("Render") => FfiTrackFailureKind::Render,
            Some("Unknown") | None => FfiTrackFailureKind::Unknown,
            Some(_) => FfiTrackFailureKind::Unknown,
        })
    }

    #[inline(never)]
    pub(crate) fn number_u16(data: &JsValue, key: &str) -> Option<u16> {
        get_f64(data, key).map(|value| num_traits::cast(value).unwrap_or(0))
    }

    #[inline(never)]
    pub(crate) fn number_u32(data: &JsValue, key: &str) -> Option<u32> {
        get_f64(data, key).map(|value| num_traits::cast(value).unwrap_or(0))
    }

    #[inline(never)]
    pub(crate) fn number_u64(data: &JsValue, key: &str) -> Option<u64> {
        get_f64(data, key).map(|value| num_traits::cast(value.max(0.0)).unwrap_or(0))
    }
}
