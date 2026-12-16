use crate::types::{
    FfiActionAtItemEnd, FfiAdvanceReason, FfiAudioCodecKind, FfiContainerKind, FfiCrossfadeCurve,
    FfiDecodeErrorClass, FfiDecodeErrorKind, FfiDecoderBackend, FfiDecoderChangeCause,
    FfiEvictReason, FfiFrameDomain, FfiKeyFailureStage, FfiKeySource, FfiPlaybackOrder,
    FfiPlaybackResamplerKind, FfiRepeatMode, FfiResamplerKind, FfiRouteChangeReason,
    FfiStretchBackendKind, FfiSyncStatus, FfiTotalBytesSource,
};

macro_rules! str_enum {
    (
        $ty:ty,
        decode $decode:ident,
        encode $encode:ident,
        fallback $fallback:ident => $fallback_lit:literal,
        { $($lit:literal => $variant:ident),+ $(,)? }
    ) => {
        pub(super) fn $decode(value: Option<String>) -> $ty {
            match value.as_deref() {
                $(Some($lit) => <$ty>::$variant,)+
                _ => <$ty>::$fallback,
            }
        }

        pub(super) fn $encode(value: $ty) -> &'static str {
            match value {
                $(<$ty>::$variant => $lit,)+
                <$ty>::$fallback => $fallback_lit,
            }
        }
    };
}

str_enum!(FfiActionAtItemEnd, decode decode_action_at_item_end, encode action_at_item_end_str, fallback Unknown => "Unknown", {
    "Advance" => Advance,
    "Pause" => Pause,
    "None" => None,
});

str_enum!(FfiAdvanceReason, decode decode_advance_reason, encode advance_reason_str, fallback Unknown => "Unknown", {
    "InitialLoad" => InitialLoad,
    "NaturalEof" => NaturalEof,
    "CrossfadePreArm" => CrossfadePreArm,
    "UserSelect" => UserSelect,
    "UserNext" => UserNext,
    "UserPrev" => UserPrev,
    "TrackFailed" => TrackFailed,
    "RemovedCurrent" => RemovedCurrent,
    "Repeat" => Repeat,
    "Cancelled" => Cancelled,
});

str_enum!(FfiAudioCodecKind, decode decode_audio_codec_kind, encode audio_codec_kind_str, fallback Unknown => "Unknown", {
    "AacLc" => AacLc,
    "AacHe" => AacHe,
    "AacHeV2" => AacHeV2,
    "Mp3" => Mp3,
    "Flac" => Flac,
    "Vorbis" => Vorbis,
    "Opus" => Opus,
    "Alac" => Alac,
    "Pcm" => Pcm,
    "Adpcm" => Adpcm,
    "Ape" => Ape,
});

str_enum!(FfiContainerKind, decode decode_container_kind, encode container_kind_str, fallback Unknown => "Unknown", {
    "Mp4" => Mp4,
    "Fmp4" => Fmp4,
    "MpegTs" => MpegTs,
    "MpegAudio" => MpegAudio,
    "Adts" => Adts,
    "Flac" => Flac,
    "Wav" => Wav,
    "Ogg" => Ogg,
    "Caf" => Caf,
    "Mkv" => Mkv,
    "Aiff" => Aiff,
    "Ape" => Ape,
});

str_enum!(FfiCrossfadeCurve, decode decode_crossfade_curve, encode crossfade_curve_str, fallback Unknown => "Unknown", {
    "Linear" => Linear,
    "EqualPower" => EqualPower,
});

str_enum!(FfiDecodeErrorClass, decode decode_decode_error_class, encode decode_error_class_str, fallback Unknown => "Unknown", {
    "Interrupted" => Interrupted,
    "VariantChange" => VariantChange,
    "Other" => Other,
});

str_enum!(FfiDecodeErrorKind, decode decode_decode_error_kind, encode decode_error_kind_str, fallback Unknown => "Unknown", {
    "Io" => Io,
    "UnsupportedCodec" => UnsupportedCodec,
    "UnsupportedContainer" => UnsupportedContainer,
    "InvalidData" => InvalidData,
    "SeekFailed" => SeekFailed,
    "SeekOutOfRange" => SeekOutOfRange,
    "Parse" => Parse,
    "ProbeFailed" => ProbeFailed,
    "BackendUnavailable" => BackendUnavailable,
    "InvalidSampleRate" => InvalidSampleRate,
    "BackendStatus" => BackendStatus,
    "Interrupted" => Interrupted,
    "Backend" => Backend,
});

str_enum!(FfiDecoderBackend, decode decode_decoder_backend, encode decoder_backend_str, fallback Unknown => "Unknown", {
    "Symphonia" => Symphonia,
    "Apple" => Apple,
    "Android" => Android,
});

str_enum!(FfiDecoderChangeCause, decode decode_decoder_change_cause, encode decoder_change_cause_str, fallback Unknown => "Unknown", {
    "Initial" => Initial,
    "VariantSwitch" => VariantSwitch,
    "FormatBoundary" => FormatBoundary,
    "HostRateChange" => HostRateChange,
});

str_enum!(FfiEvictReason, decode decode_evict_reason, encode evict_reason_str, fallback Unknown => "Unknown", {
    "QuotaBytes" => QuotaBytes,
    "QuotaAssets" => QuotaAssets,
    "Displaced" => Displaced,
});

str_enum!(FfiFrameDomain, decode decode_frame_domain, encode frame_domain_str, fallback Unknown => "Unknown", {
    "Source" => Source,
    "Output" => Output,
});

str_enum!(FfiKeyFailureStage, decode decode_key_failure_stage, encode key_failure_stage_str, fallback Unknown => "Unknown", {
    "Network" => Network,
    "BodyCollect" => BodyCollect,
    "Processor" => Processor,
    "Missing" => Missing,
});

str_enum!(FfiKeySource, decode decode_key_source, encode key_source_str, fallback Unknown => "Unknown", {
    "Network" => Network,
    "DiskCache" => DiskCache,
    "MemCache" => MemCache,
});

str_enum!(FfiPlaybackOrder, decode decode_playback_order, encode playback_order_str, fallback Unknown => "Unknown", {
    "Sequential" => Sequential,
    "Shuffle" => Shuffle,
});

str_enum!(FfiPlaybackResamplerKind, decode decode_playback_resampler_kind, encode playback_resampler_kind_str, fallback Unknown => "Unknown", {
    "Rubato" => Rubato,
    "Glide" => Glide,
    "None" => None,
});

str_enum!(FfiRepeatMode, decode decode_repeat_mode, encode repeat_mode_str, fallback Unknown => "Unknown", {
    "Off" => Off,
    "One" => One,
    "All" => All,
});

str_enum!(FfiResamplerKind, decode decode_resampler_kind, encode resampler_kind_str, fallback Unknown => "Unknown", {
    "Rubato" => Rubato,
    "Apple" => Apple,
    "Glide" => Glide,
    "None" => None,
});

str_enum!(FfiRouteChangeReason, decode decode_route_change_reason, encode route_change_reason_str, fallback Unknown => "Unknown", {
    "NewDeviceAvailable" => NewDeviceAvailable,
    "OldDeviceUnavailable" => OldDeviceUnavailable,
    "CategoryChange" => CategoryChange,
    "Override" => Override,
    "WakeFromSleep" => WakeFromSleep,
    "NoSuitableRouteForCategory" => NoSuitableRouteForCategory,
    "RouteConfigurationChange" => RouteConfigurationChange,
});

str_enum!(FfiStretchBackendKind, decode decode_stretch_backend_kind, encode stretch_backend_kind_str, fallback Unknown => "Unknown", {
    "Signalsmith" => Signalsmith,
    "Bungee" => Bungee,
});

str_enum!(FfiSyncStatus, decode decode_sync_status, encode sync_status_str, fallback Off => "Off", {
    "On" => On,
    "WaitingForGrid" => WaitingForGrid,
    "Unsyncable" => Unsyncable,
    "Correcting" => Correcting,
});

str_enum!(FfiTotalBytesSource, decode decode_total_bytes_source, encode total_bytes_source_str, fallback Unknown => "Unknown", {
    "CommittedLen" => CommittedLen,
    "ContentLength" => ContentLength,
});
