use js_sys::{Array, Reflect, Uint8Array};
use wasm_bindgen::{JsCast, JsValue};

use self::values::ItemDecode;
use super::marshal::{
    consts::FAILURE, get_bool, get_f64, get_failure, get_str, get_u64, narrow_f32,
};
use crate::types::{FfiItemEvent, FfiTimeRange, FfiTrackMetadata, FfiVariant};

mod values;

pub(crate) fn decode_item_event(data: &JsValue) -> Option<FfiItemEvent> {
    let kind = get_str(data, "kind")?;
    match kind.as_str() {
        "TrackMetadataChanged" => decode_metadata_event(data),
        "DurationChanged"
        | "LoadedRangesChanged"
        | "StatusChanged"
        | "SeekComplete"
        | "SeekRejected"
        | "HlsCacheComplete" => decode_timeline_event(&kind, data),
        "DidReachEnd" | "DidFail" | "DidStall" | "Error" | "TrackFailed" => {
            decode_terminal_event(&kind, data)
        }
        "VariantsDiscovered" | "VariantSelected" | "VariantApplied" => {
            decode_variant_event(&kind, data)
        }
        "DecoderChanged" | "DecodeError" | "GaplessResolved" | "DecoderReady" => {
            decode_decoder_event(&kind, data)
        }
        "AudioFormatDetected" | "AudioFormatChanged" => decode_format_event(&kind, data),
        "ResamplerConfigured" | "PlaybackResamplerConfigured" => {
            decode_resampler_event(&kind, data)
        }
        "UnderrunStarted" | "UnderrunEnded" | "BufferHealth" | "EngineLoad" => {
            decode_health_event(&kind, data)
        }
        "DownloadStarted" | "DownloadSlow" | "DownloadFirstByte" | "DownloadCompleted" => {
            decode_download_progress(&kind, data)
        }
        "DownloadBodyStalled" | "DownloadBodyResumed" => decode_download_body(&kind, data),
        "DownloadRetrying" | "DownloadRetryExhausted" | "DownloadCancelled" => {
            decode_download_recovery(&kind, data)
        }
        "FileOpened" | "FileTotalBytesResolved" | "FileCacheComplete" => {
            decode_file_event(&kind, data)
        }
        "DrmKeyFetchFailed" | "DrmKeyAcquired" | "DrmSegmentDecryptFailed" => {
            decode_drm_event(&kind, data)
        }
        _ => None,
    }
}

fn decode_timeline_event(kind: &str, data: &JsValue) -> Option<FfiItemEvent> {
    Some(match kind {
        "DurationChanged" => FfiItemEvent::DurationChanged {
            seconds: get_f64(data, "seconds")?,
        },
        "LoadedRangesChanged" => FfiItemEvent::LoadedRangesChanged {
            ranges: decode_time_ranges(data, "ranges")?,
        },
        "StatusChanged" => FfiItemEvent::StatusChanged {
            status: ItemDecode::decode_item_status(get_f64(data, "status")?),
        },
        "SeekComplete" => FfiItemEvent::SeekComplete {
            position_seconds: get_f64(data, "position_seconds")?,
        },
        "SeekRejected" => FfiItemEvent::SeekRejected {
            target_seconds: get_f64(data, "target_seconds")?,
        },
        _ => FfiItemEvent::HlsCacheComplete {
            total_bytes: get_f64(data, "total_bytes").map(ItemDecode::narrow_u64),
        },
    })
}

fn decode_terminal_event(kind: &str, data: &JsValue) -> Option<FfiItemEvent> {
    match kind {
        "DidReachEnd" => Some(FfiItemEvent::DidReachEnd),
        "DidFail" => Some(FfiItemEvent::DidFail),
        "DidStall" => Some(FfiItemEvent::DidStall),
        "TrackFailed" => Some(FfiItemEvent::TrackFailed {
            reason: ItemDecode::decode_track_failure_kind(data)?,
        }),
        _ => decode_item_error(data),
    }
}

fn decode_variant_event(kind: &str, data: &JsValue) -> Option<FfiItemEvent> {
    Some(match kind {
        "VariantsDiscovered" => FfiItemEvent::VariantsDiscovered {
            variants: decode_variants(data, "variants")?,
        },
        "VariantSelected" => FfiItemEvent::VariantSelected {
            variant: decode_variant(&Reflect::get(data, &JsValue::from_str("variant")).ok()?)?,
        },
        _ => FfiItemEvent::VariantApplied {
            variant: decode_variant(&Reflect::get(data, &JsValue::from_str("variant")).ok()?)?,
        },
    })
}

fn decode_decoder_event(kind: &str, data: &JsValue) -> Option<FfiItemEvent> {
    Some(match kind {
        "DecoderChanged" => return decode_decoder_changed(data),
        "DecodeError" => FfiItemEvent::DecodeError {
            class: ItemDecode::decode_decode_error_class(get_str(data, "class")),
            kind: ItemDecode::decode_decode_error_kind(data)?,
            codec: get_str(data, "codec")
                .map(|value| ItemDecode::decode_audio_codec_kind(Some(value))),
            detail: get_str(data, "detail").unwrap_or_default(),
        },
        "GaplessResolved" => FfiItemEvent::GaplessResolved {
            leading_frames: ItemDecode::narrow_u64(get_f64(data, "leading_frames")?),
            trailing_frames: ItemDecode::narrow_u64(get_f64(data, "trailing_frames")?),
            domain: ItemDecode::decode_frame_domain(get_str(data, "domain")),
            codec: get_str(data, "codec")
                .map(|value| ItemDecode::decode_audio_codec_kind(Some(value))),
            sample_rate: ItemDecode::narrow_u32(get_f64(data, "sample_rate")?),
        },
        _ => FfiItemEvent::DecoderReady {
            base_offset: ItemDecode::narrow_u64(get_f64(data, "base_offset")?),
            variant: get_f64(data, "variant").map(ItemDecode::narrow_u32),
        },
    })
}

fn decode_decoder_changed(data: &JsValue) -> Option<FfiItemEvent> {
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

fn decode_format_event(kind: &str, data: &JsValue) -> Option<FfiItemEvent> {
    Some(match kind {
        "AudioFormatDetected" => FfiItemEvent::AudioFormatDetected {
            channels: ItemDecode::narrow_u16(get_f64(data, "channels")?),
            sample_rate: ItemDecode::narrow_u32(get_f64(data, "sample_rate")?),
        },
        _ => FfiItemEvent::AudioFormatChanged {
            old_channels: ItemDecode::narrow_u16(get_f64(data, "old_channels")?),
            old_sample_rate: ItemDecode::narrow_u32(get_f64(data, "old_sample_rate")?),
            new_channels: ItemDecode::narrow_u16(get_f64(data, "new_channels")?),
            new_sample_rate: ItemDecode::narrow_u32(get_f64(data, "new_sample_rate")?),
        },
    })
}

fn decode_resampler_event(kind: &str, data: &JsValue) -> Option<FfiItemEvent> {
    Some(match kind {
        "ResamplerConfigured" => FfiItemEvent::ResamplerConfigured {
            backend: ItemDecode::decode_resampler_kind(get_str(data, "backend")),
            input_rate: ItemDecode::narrow_u32(get_f64(data, "input_rate")?),
            output_rate: ItemDecode::narrow_u32(get_f64(data, "output_rate")?),
            channels: ItemDecode::narrow_u16(get_f64(data, "channels")?),
            bypassed: get_bool(data, "bypassed")?,
        },
        _ => FfiItemEvent::PlaybackResamplerConfigured {
            backend: ItemDecode::decode_playback_resampler_kind(get_str(data, "backend")),
            host_sample_rate: ItemDecode::narrow_u32(get_f64(data, "host_sample_rate")?),
            source_sample_rate: ItemDecode::narrow_u32(get_f64(data, "source_sample_rate")?),
            active: get_bool(data, "active")?,
        },
    })
}

fn decode_health_event(kind: &str, data: &JsValue) -> Option<FfiItemEvent> {
    Some(match kind {
        "UnderrunStarted" => FfiItemEvent::UnderrunStarted {
            position_ms: ItemDecode::narrow_u64(get_f64(data, "position_ms")?),
        },
        "UnderrunEnded" => FfiItemEvent::UnderrunEnded {
            position_ms: ItemDecode::narrow_u64(get_f64(data, "position_ms")?),
        },
        "BufferHealth" => FfiItemEvent::BufferHealth {
            buffered_ms: ItemDecode::narrow_u64(get_f64(data, "buffered_ms")?),
            decoded_frontier_ms: ItemDecode::narrow_u64(get_f64(data, "decoded_frontier_ms")?),
        },
        _ => FfiItemEvent::EngineLoad {
            load: narrow_f32(get_f64(data, "load")?),
            ms_per_chunk: narrow_f32(get_f64(data, "ms_per_chunk")?),
            realtime_factor: narrow_f32(get_f64(data, "realtime_factor")?),
        },
    })
}

fn decode_download_progress(kind: &str, data: &JsValue) -> Option<FfiItemEvent> {
    Some(match kind {
        "DownloadStarted" => FfiItemEvent::DownloadStarted {
            request_id: ItemDecode::narrow_u64(get_f64(data, "request_id")?),
            wait_in_queue_seconds: get_f64(data, "wait_in_queue_seconds")?,
        },
        "DownloadSlow" => FfiItemEvent::DownloadSlow {
            request_id: ItemDecode::narrow_u64(get_f64(data, "request_id")?),
            elapsed_seconds: get_f64(data, "elapsed_seconds")?,
        },
        "DownloadFirstByte" => FfiItemEvent::DownloadFirstByte {
            request_id: ItemDecode::narrow_u64(get_f64(data, "request_id")?),
            ttfb_seconds: get_f64(data, "ttfb_seconds")?,
            status: ItemDecode::narrow_u16(get_f64(data, "status")?),
            partial: get_bool(data, "partial")?,
        },
        _ => return decode_download_completed(data),
    })
}

fn decode_download_completed(data: &JsValue) -> Option<FfiItemEvent> {
    Some(FfiItemEvent::DownloadCompleted {
        request_id: ItemDecode::narrow_u64(get_f64(data, "request_id")?),
        bytes_transferred: ItemDecode::narrow_u64(get_f64(data, "bytes_transferred")?),
        duration_seconds: get_f64(data, "duration_seconds")?,
        bandwidth_bps: ItemDecode::narrow_u64(get_f64(data, "bandwidth_bps")?),
    })
}

fn decode_download_body(kind: &str, data: &JsValue) -> Option<FfiItemEvent> {
    Some(match kind {
        "DownloadBodyStalled" => FfiItemEvent::DownloadBodyStalled {
            request_id: ItemDecode::narrow_u64(get_f64(data, "request_id")?),
            consumed: ItemDecode::narrow_u64(get_f64(data, "consumed")?),
            expected: get_f64(data, "expected").map(ItemDecode::narrow_u64),
            stall_seconds: get_f64(data, "stall_seconds")?,
        },
        _ => FfiItemEvent::DownloadBodyResumed {
            request_id: ItemDecode::narrow_u64(get_f64(data, "request_id")?),
            resume_number: ItemDecode::narrow_u32(get_f64(data, "resume_number")?),
            from_offset: ItemDecode::narrow_u64(get_f64(data, "from_offset")?),
            honoured_range: get_bool(data, "honoured_range")?,
        },
    })
}

fn decode_download_recovery(kind: &str, data: &JsValue) -> Option<FfiItemEvent> {
    Some(match kind {
        "DownloadRetrying" => return decode_download_attempt(data),
        "DownloadRetryExhausted" => FfiItemEvent::DownloadRetryExhausted {
            request_id: ItemDecode::narrow_u64(get_f64(data, "request_id")?),
            max_retries: ItemDecode::narrow_u32(get_f64(data, "max_retries")?),
            consumed: ItemDecode::narrow_u64(get_f64(data, "consumed")?),
            error: get_str(data, "error").unwrap_or_default(),
        },
        _ => FfiItemEvent::DownloadCancelled {
            request_id: ItemDecode::narrow_u64(get_f64(data, "request_id")?),
            reason: ItemDecode::decode_cancel_reason(get_str(data, "reason"))?,
            bytes_transferred: ItemDecode::narrow_u64(get_f64(data, "bytes_transferred")?),
        },
    })
}

fn decode_download_attempt(data: &JsValue) -> Option<FfiItemEvent> {
    Some(FfiItemEvent::DownloadRetrying {
        request_id: ItemDecode::narrow_u64(get_f64(data, "request_id")?),
        attempt: ItemDecode::narrow_u32(get_f64(data, "attempt")?),
        max_retries: ItemDecode::narrow_u32(get_f64(data, "max_retries")?),
        error: get_str(data, "error").unwrap_or_default(),
        backoff_seconds: get_f64(data, "backoff_seconds")?,
    })
}

fn decode_file_event(kind: &str, data: &JsValue) -> Option<FfiItemEvent> {
    Some(match kind {
        "FileOpened" => FfiItemEvent::FileOpened {
            codec: get_str(data, "codec")
                .map(|value| ItemDecode::decode_audio_codec_kind(Some(value))),
            container: get_str(data, "container")
                .map(|value| ItemDecode::decode_container_kind(Some(value))),
            total_bytes: get_f64(data, "total_bytes").map(ItemDecode::narrow_u64),
            cached: get_bool(data, "cached")?,
        },
        "FileTotalBytesResolved" => FfiItemEvent::FileTotalBytesResolved {
            total_bytes: ItemDecode::narrow_u64(get_f64(data, "total_bytes")?),
            source: ItemDecode::decode_total_bytes_source(get_str(data, "source")),
        },
        _ => FfiItemEvent::FileCacheComplete {
            total_bytes: ItemDecode::narrow_u64(get_f64(data, "total_bytes")?),
        },
    })
}

fn decode_drm_event(kind: &str, data: &JsValue) -> Option<FfiItemEvent> {
    Some(match kind {
        "DrmKeyFetchFailed" => FfiItemEvent::DrmKeyFetchFailed {
            key_host: get_str(data, "key_host"),
            stage: ItemDecode::decode_key_failure_stage(get_str(data, "stage")),
            detail: get_str(data, "detail").unwrap_or_default(),
        },
        "DrmKeyAcquired" => FfiItemEvent::DrmKeyAcquired {
            key_host: get_str(data, "key_host"),
            source: ItemDecode::decode_key_source(get_str(data, "source")),
            bytes: ItemDecode::narrow_u64(get_f64(data, "bytes")?),
            latency_ms: get_f64(data, "latency_ms").map(ItemDecode::narrow_u64),
        },
        _ => FfiItemEvent::DrmSegmentDecryptFailed {
            variant: ItemDecode::narrow_u32(get_f64(data, "variant")?),
            segment_index: ItemDecode::narrow_u32(get_f64(data, "segment_index")?),
            detail: get_str(data, "detail").unwrap_or_default(),
        },
    })
}

fn decode_item_error(data: &JsValue) -> Option<FfiItemEvent> {
    Some(FfiItemEvent::Error {
        failure: get_failure(data, FAILURE)?,
    })
}

fn decode_variants(data: &JsValue, key: &str) -> Option<Vec<FfiVariant>> {
    let arr = Reflect::get(data, &JsValue::from_str(key))
        .ok()?
        .dyn_into::<Array>()
        .ok()?;
    let mut variants: Vec<FfiVariant> = Vec::with_capacity(arr.length() as usize);
    for value in arr.iter() {
        variants.push(decode_variant(&value)?);
    }
    Some(variants)
}

fn decode_variant(value: &JsValue) -> Option<FfiVariant> {
    Some(FfiVariant {
        name: get_str(value, "name"),
        index: ItemDecode::narrow_u32(get_f64(value, "index")?),
        bandwidth_bps: ItemDecode::narrow_u64(get_f64(value, "bandwidth_bps")?),
    })
}

fn decode_time_ranges(data: &JsValue, key: &str) -> Option<Vec<FfiTimeRange>> {
    let arr = Reflect::get(data, &JsValue::from_str(key))
        .ok()?
        .dyn_into::<Array>()
        .ok()?;
    let mut ranges: Vec<FfiTimeRange> = Vec::with_capacity(arr.length() as usize);
    for value in arr.iter() {
        ranges.push(decode_time_range(&value)?);
    }
    Some(ranges)
}

fn decode_time_range(value: &JsValue) -> Option<FfiTimeRange> {
    Some(FfiTimeRange {
        start_seconds: get_f64(value, "start_seconds")?,
        duration_seconds: get_f64(value, "duration_seconds")?,
    })
}

fn decode_metadata_event(event: &JsValue) -> Option<FfiItemEvent> {
    let data = &Reflect::get(event, &JsValue::from_str("metadata")).ok()?;
    if !data.is_object() || data.is_null() {
        return None;
    }
    let artwork = Reflect::get(data, &JsValue::from_str("artwork")).ok()?;
    let artwork = if artwork.is_null() || artwork.is_undefined() {
        None
    } else {
        Some(kithara::platform::sync::Arc::new(
            artwork.dyn_into::<Uint8Array>().ok()?.to_vec(),
        ))
    };
    Some(FfiItemEvent::TrackMetadataChanged {
        metadata: FfiTrackMetadata::from(&kithara::decode::TrackMetadata {
            album: get_str(data, "album"),
            album_artist: get_str(data, "album_artist"),
            artist: get_str(data, "artist"),
            artwork,
            artwork_mime: get_str(data, "artwork_mime"),
            bpm: get_f64(data, "bpm").map(narrow_f32),
            initial_key: get_str(data, "initial_key"),
            replaygain_album_gain_db: get_f64(data, "replaygain_album_gain_db").map(narrow_f32),
            replaygain_track_gain_db: get_f64(data, "replaygain_track_gain_db").map(narrow_f32),
            title: get_str(data, "title"),
            track_number: get_f64(data, "track_number").map(ItemDecode::narrow_u32),
        }),
    })
}
