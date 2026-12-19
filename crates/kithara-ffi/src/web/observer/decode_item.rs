use js_sys::Reflect;
use wasm_bindgen::JsValue;

use super::{
    decode_item_values::ItemDecode,
    marshal::{consts::FAILURE, get_bool, get_f64, get_failure, get_str, narrow_f32},
};
use crate::types::FfiItemEvent;

mod payload;

pub(crate) fn decode_item_event(data: &JsValue) -> Option<FfiItemEvent> {
    let kind = get_str(data, "kind")?;
    match kind.as_str() {
        "TrackMetadataChanged" => payload::track_metadata_changed(data),
        "DurationChanged" => duration_changed(data),
        "LoadedRangesChanged" => loaded_ranges_changed(data),
        "StatusChanged" => status_changed(data),
        "SeekComplete" => seek_complete(data),
        "SeekRejected" => seek_rejected(data),
        "HlsCacheComplete" => Some(FfiItemEvent::HlsCacheComplete {
            total_bytes: get_f64(data, "total_bytes").map(ItemDecode::narrow_u64),
        }),
        "DidReachEnd" => Some(FfiItemEvent::DidReachEnd),
        "DidFail" => Some(FfiItemEvent::DidFail),
        "DidStall" => Some(FfiItemEvent::DidStall),
        "Error" => error(data),
        "TrackFailed" => track_failed(data),
        "VariantsDiscovered" => variants_discovered(data),
        "VariantSelected" => variant_selected(data),
        "VariantApplied" => variant_applied(data),
        "DecoderChanged" => decoder_changed(data),
        "DecodeError" => decode_error(data),
        "GaplessResolved" => gapless_resolved(data),
        "DecoderReady" => decoder_ready(data),
        "AudioFormatDetected" => audio_format_detected(data),
        "AudioFormatChanged" => audio_format_changed(data),
        "ResamplerConfigured" => resampler_configured(data),
        "PlaybackResamplerConfigured" => playback_resampler_configured(data),
        "UnderrunStarted" => underrun_started(data),
        "UnderrunEnded" => underrun_ended(data),
        "BufferHealth" => buffer_health(data),
        "EngineLoad" => engine_load(data),
        "DownloadStarted" => download_started(data),
        "DownloadSlow" => download_slow(data),
        "DownloadFirstByte" => download_first_byte(data),
        "DownloadCompleted" => download_completed(data),
        "DownloadBodyStalled" => download_body_stalled(data),
        "DownloadBodyResumed" => download_body_resumed(data),
        "DownloadRetrying" => download_retrying(data),
        "DownloadRetryExhausted" => download_retry_exhausted(data),
        "DownloadCancelled" => download_cancelled(data),
        "FileOpened" => file_opened(data),
        "FileTotalBytesResolved" => file_total_bytes_resolved(data),
        "FileCacheComplete" => file_cache_complete(data),
        "DrmKeyFetchFailed" => Some(FfiItemEvent::DrmKeyFetchFailed {
            key_host: get_str(data, "key_host"),
            stage: ItemDecode::decode_key_failure_stage(get_str(data, "stage")),
            detail: get_str(data, "detail").unwrap_or_default(),
        }),
        "DrmKeyAcquired" => drm_key_acquired(data),
        "DrmSegmentDecryptFailed" => drm_segment_decrypt_failed(data),
        _ => None,
    }
}

fn duration_changed(data: &JsValue) -> Option<FfiItemEvent> {
    Some(FfiItemEvent::DurationChanged {
        seconds: get_f64(data, "seconds")?,
    })
}

fn loaded_ranges_changed(data: &JsValue) -> Option<FfiItemEvent> {
    Some(FfiItemEvent::LoadedRangesChanged {
        ranges: payload::decode_time_ranges(data, "ranges")?,
    })
}

fn status_changed(data: &JsValue) -> Option<FfiItemEvent> {
    Some(FfiItemEvent::StatusChanged {
        status: ItemDecode::decode_item_status(get_f64(data, "status")?),
    })
}

fn seek_complete(data: &JsValue) -> Option<FfiItemEvent> {
    Some(FfiItemEvent::SeekComplete {
        position_seconds: get_f64(data, "position_seconds")?,
    })
}

fn seek_rejected(data: &JsValue) -> Option<FfiItemEvent> {
    Some(FfiItemEvent::SeekRejected {
        target_seconds: get_f64(data, "target_seconds")?,
    })
}

fn error(data: &JsValue) -> Option<FfiItemEvent> {
    Some(FfiItemEvent::Error {
        failure: get_failure(data, FAILURE)?,
    })
}

fn track_failed(data: &JsValue) -> Option<FfiItemEvent> {
    Some(FfiItemEvent::TrackFailed {
        reason: ItemDecode::decode_track_failure_kind(data)?,
    })
}

fn variants_discovered(data: &JsValue) -> Option<FfiItemEvent> {
    Some(FfiItemEvent::VariantsDiscovered {
        variants: payload::decode_variants(data, "variants")?,
    })
}

fn variant_selected(data: &JsValue) -> Option<FfiItemEvent> {
    Some(FfiItemEvent::VariantSelected {
        variant: payload::decode_variant(&Reflect::get(data, &JsValue::from_str("variant")).ok()?)?,
    })
}

fn variant_applied(data: &JsValue) -> Option<FfiItemEvent> {
    Some(FfiItemEvent::VariantApplied {
        variant: payload::decode_variant(&Reflect::get(data, &JsValue::from_str("variant")).ok()?)?,
    })
}

fn decoder_changed(data: &JsValue) -> Option<FfiItemEvent> {
    Some(FfiItemEvent::DecoderChanged {
        backend: ItemDecode::decode_decoder_backend(get_str(data, "backend")),
        codec: get_str(data, "codec").map(|value| ItemDecode::decode_audio_codec_kind(Some(value))),
        container: get_str(data, "container")
            .map(|value| ItemDecode::decode_container_kind(Some(value))),
        sample_rate: ItemDecode::narrow_u32(get_f64(data, "sample_rate")?),
        channels: ItemDecode::narrow_u16(get_f64(data, "channels")?),
        bit_depth: get_f64(data, "bit_depth").map(ItemDecode::narrow_u16),
        bitrate: get_f64(data, "bitrate").map(ItemDecode::narrow_u32),
        cause: ItemDecode::decode_decoder_change_cause(get_str(data, "cause")),
        variant: get_f64(data, "variant").map(ItemDecode::narrow_u32),
        base_offset: ItemDecode::narrow_u64(get_f64(data, "base_offset")?),
        duration_seconds: get_f64(data, "duration_seconds"),
        gapless_leading: ItemDecode::narrow_u64(get_f64(data, "gapless_leading")?),
        gapless_trailing: ItemDecode::narrow_u64(get_f64(data, "gapless_trailing")?),
        has_gapless: get_bool(data, "has_gapless")?,
    })
}

fn decode_error(data: &JsValue) -> Option<FfiItemEvent> {
    Some(FfiItemEvent::DecodeError {
        class: ItemDecode::decode_decode_error_class(get_str(data, "class")),
        kind: ItemDecode::decode_decode_error_kind(data)?,
        codec: get_str(data, "codec").map(|value| ItemDecode::decode_audio_codec_kind(Some(value))),
        detail: get_str(data, "detail").unwrap_or_default(),
    })
}

fn gapless_resolved(data: &JsValue) -> Option<FfiItemEvent> {
    Some(FfiItemEvent::GaplessResolved {
        leading_frames: ItemDecode::narrow_u64(get_f64(data, "leading_frames")?),
        trailing_frames: ItemDecode::narrow_u64(get_f64(data, "trailing_frames")?),
        domain: ItemDecode::decode_frame_domain(get_str(data, "domain")),
        codec: get_str(data, "codec").map(|value| ItemDecode::decode_audio_codec_kind(Some(value))),
        sample_rate: ItemDecode::narrow_u32(get_f64(data, "sample_rate")?),
    })
}

fn decoder_ready(data: &JsValue) -> Option<FfiItemEvent> {
    Some(FfiItemEvent::DecoderReady {
        base_offset: ItemDecode::narrow_u64(get_f64(data, "base_offset")?),
        variant: get_f64(data, "variant").map(ItemDecode::narrow_u32),
    })
}

fn audio_format_detected(data: &JsValue) -> Option<FfiItemEvent> {
    Some(FfiItemEvent::AudioFormatDetected {
        channels: ItemDecode::narrow_u16(get_f64(data, "channels")?),
        sample_rate: ItemDecode::narrow_u32(get_f64(data, "sample_rate")?),
    })
}

fn audio_format_changed(data: &JsValue) -> Option<FfiItemEvent> {
    Some(FfiItemEvent::AudioFormatChanged {
        old_channels: ItemDecode::narrow_u16(get_f64(data, "old_channels")?),
        old_sample_rate: ItemDecode::narrow_u32(get_f64(data, "old_sample_rate")?),
        new_channels: ItemDecode::narrow_u16(get_f64(data, "new_channels")?),
        new_sample_rate: ItemDecode::narrow_u32(get_f64(data, "new_sample_rate")?),
    })
}

fn resampler_configured(data: &JsValue) -> Option<FfiItemEvent> {
    Some(FfiItemEvent::ResamplerConfigured {
        backend: ItemDecode::decode_resampler_kind(get_str(data, "backend")),
        input_rate: ItemDecode::narrow_u32(get_f64(data, "input_rate")?),
        output_rate: ItemDecode::narrow_u32(get_f64(data, "output_rate")?),
        channels: ItemDecode::narrow_u16(get_f64(data, "channels")?),
        bypassed: get_bool(data, "bypassed")?,
    })
}

fn playback_resampler_configured(data: &JsValue) -> Option<FfiItemEvent> {
    Some(FfiItemEvent::PlaybackResamplerConfigured {
        backend: ItemDecode::decode_playback_resampler_kind(get_str(data, "backend")),
        host_sample_rate: ItemDecode::narrow_u32(get_f64(data, "host_sample_rate")?),
        source_sample_rate: ItemDecode::narrow_u32(get_f64(data, "source_sample_rate")?),
        active: get_bool(data, "active")?,
    })
}

fn underrun_started(data: &JsValue) -> Option<FfiItemEvent> {
    Some(FfiItemEvent::UnderrunStarted {
        position_ms: ItemDecode::narrow_u64(get_f64(data, "position_ms")?),
    })
}

fn underrun_ended(data: &JsValue) -> Option<FfiItemEvent> {
    Some(FfiItemEvent::UnderrunEnded {
        position_ms: ItemDecode::narrow_u64(get_f64(data, "position_ms")?),
    })
}

fn buffer_health(data: &JsValue) -> Option<FfiItemEvent> {
    Some(FfiItemEvent::BufferHealth {
        buffered_ms: ItemDecode::narrow_u64(get_f64(data, "buffered_ms")?),
        decoded_frontier_ms: ItemDecode::narrow_u64(get_f64(data, "decoded_frontier_ms")?),
    })
}

fn engine_load(data: &JsValue) -> Option<FfiItemEvent> {
    Some(FfiItemEvent::EngineLoad {
        load: narrow_f32(get_f64(data, "load")?),
        ms_per_chunk: narrow_f32(get_f64(data, "ms_per_chunk")?),
        realtime_factor: narrow_f32(get_f64(data, "realtime_factor")?),
    })
}

fn download_started(data: &JsValue) -> Option<FfiItemEvent> {
    Some(FfiItemEvent::DownloadStarted {
        request_id: ItemDecode::narrow_u64(get_f64(data, "request_id")?),
        wait_in_queue_seconds: get_f64(data, "wait_in_queue_seconds")?,
    })
}

fn download_slow(data: &JsValue) -> Option<FfiItemEvent> {
    Some(FfiItemEvent::DownloadSlow {
        request_id: ItemDecode::narrow_u64(get_f64(data, "request_id")?),
        elapsed_seconds: get_f64(data, "elapsed_seconds")?,
    })
}

fn download_first_byte(data: &JsValue) -> Option<FfiItemEvent> {
    Some(FfiItemEvent::DownloadFirstByte {
        request_id: ItemDecode::narrow_u64(get_f64(data, "request_id")?),
        ttfb_seconds: get_f64(data, "ttfb_seconds")?,
        status: ItemDecode::narrow_u16(get_f64(data, "status")?),
        partial: get_bool(data, "partial")?,
    })
}

fn download_completed(data: &JsValue) -> Option<FfiItemEvent> {
    Some(FfiItemEvent::DownloadCompleted {
        request_id: ItemDecode::narrow_u64(get_f64(data, "request_id")?),
        bytes_transferred: ItemDecode::narrow_u64(get_f64(data, "bytes_transferred")?),
        duration_seconds: get_f64(data, "duration_seconds")?,
        bandwidth_bps: ItemDecode::narrow_u64(get_f64(data, "bandwidth_bps")?),
    })
}

fn download_body_stalled(data: &JsValue) -> Option<FfiItemEvent> {
    Some(FfiItemEvent::DownloadBodyStalled {
        request_id: ItemDecode::narrow_u64(get_f64(data, "request_id")?),
        consumed: ItemDecode::narrow_u64(get_f64(data, "consumed")?),
        expected: get_f64(data, "expected").map(ItemDecode::narrow_u64),
        stall_seconds: get_f64(data, "stall_seconds")?,
    })
}

fn download_body_resumed(data: &JsValue) -> Option<FfiItemEvent> {
    Some(FfiItemEvent::DownloadBodyResumed {
        request_id: ItemDecode::narrow_u64(get_f64(data, "request_id")?),
        resume_number: ItemDecode::narrow_u32(get_f64(data, "resume_number")?),
        from_offset: ItemDecode::narrow_u64(get_f64(data, "from_offset")?),
        honoured_range: get_bool(data, "honoured_range")?,
    })
}

fn download_retrying(data: &JsValue) -> Option<FfiItemEvent> {
    Some(FfiItemEvent::DownloadRetrying {
        request_id: ItemDecode::narrow_u64(get_f64(data, "request_id")?),
        attempt: ItemDecode::narrow_u32(get_f64(data, "attempt")?),
        max_retries: ItemDecode::narrow_u32(get_f64(data, "max_retries")?),
        error: get_str(data, "error").unwrap_or_default(),
        backoff_seconds: get_f64(data, "backoff_seconds")?,
    })
}

fn download_retry_exhausted(data: &JsValue) -> Option<FfiItemEvent> {
    Some(FfiItemEvent::DownloadRetryExhausted {
        request_id: ItemDecode::narrow_u64(get_f64(data, "request_id")?),
        max_retries: ItemDecode::narrow_u32(get_f64(data, "max_retries")?),
        consumed: ItemDecode::narrow_u64(get_f64(data, "consumed")?),
        error: get_str(data, "error").unwrap_or_default(),
    })
}

fn download_cancelled(data: &JsValue) -> Option<FfiItemEvent> {
    Some(FfiItemEvent::DownloadCancelled {
        request_id: ItemDecode::narrow_u64(get_f64(data, "request_id")?),
        reason: ItemDecode::decode_cancel_reason(get_str(data, "reason"))?,
        bytes_transferred: ItemDecode::narrow_u64(get_f64(data, "bytes_transferred")?),
    })
}

fn file_opened(data: &JsValue) -> Option<FfiItemEvent> {
    Some(FfiItemEvent::FileOpened {
        codec: get_str(data, "codec").map(|value| ItemDecode::decode_audio_codec_kind(Some(value))),
        container: get_str(data, "container")
            .map(|value| ItemDecode::decode_container_kind(Some(value))),
        total_bytes: get_f64(data, "total_bytes").map(ItemDecode::narrow_u64),
        cached: get_bool(data, "cached")?,
    })
}

fn file_total_bytes_resolved(data: &JsValue) -> Option<FfiItemEvent> {
    Some(FfiItemEvent::FileTotalBytesResolved {
        total_bytes: ItemDecode::narrow_u64(get_f64(data, "total_bytes")?),
        source: ItemDecode::decode_total_bytes_source(get_str(data, "source")),
    })
}

fn file_cache_complete(data: &JsValue) -> Option<FfiItemEvent> {
    Some(FfiItemEvent::FileCacheComplete {
        total_bytes: ItemDecode::narrow_u64(get_f64(data, "total_bytes")?),
    })
}

fn drm_key_acquired(data: &JsValue) -> Option<FfiItemEvent> {
    Some(FfiItemEvent::DrmKeyAcquired {
        key_host: get_str(data, "key_host"),
        source: ItemDecode::decode_key_source(get_str(data, "source")),
        bytes: ItemDecode::narrow_u64(get_f64(data, "bytes")?),
        latency_ms: get_f64(data, "latency_ms").map(ItemDecode::narrow_u64),
    })
}

fn drm_segment_decrypt_failed(data: &JsValue) -> Option<FfiItemEvent> {
    Some(FfiItemEvent::DrmSegmentDecryptFailed {
        variant: ItemDecode::narrow_u32(get_f64(data, "variant")?),
        segment_index: ItemDecode::narrow_u32(get_f64(data, "segment_index")?),
        detail: get_str(data, "detail").unwrap_or_default(),
    })
}
