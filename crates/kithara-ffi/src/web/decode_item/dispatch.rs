use wasm_bindgen::JsValue;

use super::{
    super::{
        decode_item_values::ItemDecode,
        marshal::{get_f64, get_str},
    },
    download, payload, playback,
};
use crate::types::FfiItemEvent;

pub(crate) fn decode_item_event(data: &JsValue) -> Option<FfiItemEvent> {
    let kind = get_str(data, "kind")?;
    match kind.as_str() {
        "TrackMetadataChanged" => payload::track_metadata_changed(data),
        "DurationChanged" => playback::duration_changed(data),
        "LoadedRangesChanged" => playback::loaded_ranges_changed(data),
        "StatusChanged" => playback::status_changed(data),
        "SeekComplete" => playback::seek_complete(data),
        "SeekRejected" => playback::seek_rejected(data),
        "HlsCacheComplete" => Some(FfiItemEvent::HlsCacheComplete {
            total_bytes: get_f64(data, "total_bytes").map(ItemDecode::narrow_u64),
        }),
        "DidReachEnd" => Some(FfiItemEvent::DidReachEnd),
        "DidFail" => Some(FfiItemEvent::DidFail),
        "DidStall" => Some(FfiItemEvent::DidStall),
        "Error" => playback::error(data),
        "TrackFailed" => playback::track_failed(data),
        "VariantsDiscovered" => playback::variants_discovered(data),
        "VariantSelected" => playback::variant_selected(data),
        "VariantApplied" => playback::variant_applied(data),
        "DecoderChanged" => playback::decoder_changed(data),
        "DecodeError" => playback::decode_error(data),
        "GaplessResolved" => playback::gapless_resolved(data),
        "DecoderReady" => playback::decoder_ready(data),
        "AudioFormatDetected" => playback::audio_format_detected(data),
        "AudioFormatChanged" => playback::audio_format_changed(data),
        "ResamplerConfigured" => playback::resampler_configured(data),
        "PlaybackResamplerConfigured" => playback::playback_resampler_configured(data),
        "UnderrunStarted" => playback::underrun_started(data),
        "UnderrunEnded" => playback::underrun_ended(data),
        "BufferHealth" => playback::buffer_health(data),
        "EngineLoad" => playback::engine_load(data),
        "DownloadStarted" => download::download_started(data),
        "DownloadSlow" => download::download_slow(data),
        "DownloadFirstByte" => download::download_first_byte(data),
        "DownloadCompleted" => download::download_completed(data),
        "DownloadBodyStalled" => download::download_body_stalled(data),
        "DownloadBodyResumed" => download::download_body_resumed(data),
        "DownloadRetrying" => download::download_backoff_scheduled(data),
        "DownloadRetryExhausted" => download::download_budget_exhausted(data),
        "DownloadCancelled" => download::download_cancelled(data),
        "FileOpened" => download::file_opened(data),
        "FileTotalBytesResolved" => download::file_total_bytes_resolved(data),
        "FileCacheComplete" => download::file_cache_complete(data),
        "DrmKeyFetchFailed" => Some(FfiItemEvent::DrmKeyFetchFailed {
            key_host: get_str(data, "key_host"),
            stage: ItemDecode::decode_key_failure_stage(get_str(data, "stage")),
            detail: get_str(data, "detail").unwrap_or_default(),
        }),
        "DrmKeyAcquired" => download::drm_key_acquired(data),
        "DrmSegmentDecryptFailed" => download::drm_segment_decrypt_failed(data),
        _ => None,
    }
}
