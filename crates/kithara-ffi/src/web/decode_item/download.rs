use wasm_bindgen::JsValue;

use super::super::{
    decode_item_values::ItemDecode,
    marshal::{get_bool, get_f64, get_str},
};
use crate::types::FfiItemEvent;

pub(super) fn download_started(data: &JsValue) -> Option<FfiItemEvent> {
    Some(FfiItemEvent::DownloadStarted {
        request_id: ItemDecode::narrow_u64(get_f64(data, "request_id")?),
        wait_in_queue_seconds: get_f64(data, "wait_in_queue_seconds")?,
    })
}

pub(super) fn download_slow(data: &JsValue) -> Option<FfiItemEvent> {
    Some(FfiItemEvent::DownloadSlow {
        request_id: ItemDecode::narrow_u64(get_f64(data, "request_id")?),
        elapsed_seconds: get_f64(data, "elapsed_seconds")?,
    })
}

pub(super) fn download_first_byte(data: &JsValue) -> Option<FfiItemEvent> {
    Some(FfiItemEvent::DownloadFirstByte {
        request_id: ItemDecode::narrow_u64(get_f64(data, "request_id")?),
        ttfb_seconds: get_f64(data, "ttfb_seconds")?,
        status: ItemDecode::narrow_u16(get_f64(data, "status")?),
        partial: get_bool(data, "partial")?,
    })
}

pub(super) fn download_completed(data: &JsValue) -> Option<FfiItemEvent> {
    Some(FfiItemEvent::DownloadCompleted {
        request_id: ItemDecode::narrow_u64(get_f64(data, "request_id")?),
        bytes_transferred: ItemDecode::narrow_u64(get_f64(data, "bytes_transferred")?),
        duration_seconds: get_f64(data, "duration_seconds")?,
        bandwidth_bps: ItemDecode::narrow_u64(get_f64(data, "bandwidth_bps")?),
    })
}

pub(super) fn download_body_stalled(data: &JsValue) -> Option<FfiItemEvent> {
    Some(FfiItemEvent::DownloadBodyStalled {
        request_id: ItemDecode::narrow_u64(get_f64(data, "request_id")?),
        consumed: ItemDecode::narrow_u64(get_f64(data, "consumed")?),
        expected: get_f64(data, "expected").map(ItemDecode::narrow_u64),
        stall_seconds: get_f64(data, "stall_seconds")?,
    })
}

pub(super) fn download_body_resumed(data: &JsValue) -> Option<FfiItemEvent> {
    Some(FfiItemEvent::DownloadBodyResumed {
        request_id: ItemDecode::narrow_u64(get_f64(data, "request_id")?),
        resume_number: ItemDecode::narrow_u32(get_f64(data, "resume_number")?),
        from_offset: ItemDecode::narrow_u64(get_f64(data, "from_offset")?),
        honoured_range: get_bool(data, "honoured_range")?,
    })
}

pub(super) fn download_backoff_scheduled(data: &JsValue) -> Option<FfiItemEvent> {
    Some(FfiItemEvent::DownloadRetrying {
        request_id: ItemDecode::narrow_u64(get_f64(data, "request_id")?),
        attempt: ItemDecode::narrow_u32(get_f64(data, "attempt")?),
        max_retries: ItemDecode::narrow_u32(get_f64(data, "max_retries")?),
        error: get_str(data, "error").unwrap_or_default(),
        backoff_seconds: get_f64(data, "backoff_seconds")?,
    })
}

pub(super) fn download_budget_exhausted(data: &JsValue) -> Option<FfiItemEvent> {
    Some(FfiItemEvent::DownloadRetryExhausted {
        request_id: ItemDecode::narrow_u64(get_f64(data, "request_id")?),
        max_retries: ItemDecode::narrow_u32(get_f64(data, "max_retries")?),
        consumed: ItemDecode::narrow_u64(get_f64(data, "consumed")?),
        error: get_str(data, "error").unwrap_or_default(),
    })
}

pub(super) fn download_cancelled(data: &JsValue) -> Option<FfiItemEvent> {
    Some(FfiItemEvent::DownloadCancelled {
        request_id: ItemDecode::narrow_u64(get_f64(data, "request_id")?),
        reason: ItemDecode::decode_cancel_reason(get_str(data, "reason"))?,
        bytes_transferred: ItemDecode::narrow_u64(get_f64(data, "bytes_transferred")?),
    })
}

pub(super) fn file_opened(data: &JsValue) -> Option<FfiItemEvent> {
    Some(FfiItemEvent::FileOpened {
        codec: get_str(data, "codec").map(|value| ItemDecode::decode_audio_codec_kind(Some(value))),
        container: get_str(data, "container")
            .map(|value| ItemDecode::decode_container_kind(Some(value))),
        total_bytes: get_f64(data, "total_bytes").map(ItemDecode::narrow_u64),
        cached: get_bool(data, "cached")?,
    })
}

pub(super) fn file_total_bytes_resolved(data: &JsValue) -> Option<FfiItemEvent> {
    Some(FfiItemEvent::FileTotalBytesResolved {
        total_bytes: ItemDecode::narrow_u64(get_f64(data, "total_bytes")?),
        source: ItemDecode::decode_total_bytes_source(get_str(data, "source")),
    })
}

pub(super) fn file_cache_complete(data: &JsValue) -> Option<FfiItemEvent> {
    Some(FfiItemEvent::FileCacheComplete {
        total_bytes: ItemDecode::narrow_u64(get_f64(data, "total_bytes")?),
    })
}

pub(super) fn drm_key_acquired(data: &JsValue) -> Option<FfiItemEvent> {
    Some(FfiItemEvent::DrmKeyAcquired {
        key_host: get_str(data, "key_host"),
        source: ItemDecode::decode_key_source(get_str(data, "source")),
        bytes: ItemDecode::narrow_u64(get_f64(data, "bytes")?),
        latency_ms: get_f64(data, "latency_ms").map(ItemDecode::narrow_u64),
    })
}

pub(super) fn drm_segment_decrypt_failed(data: &JsValue) -> Option<FfiItemEvent> {
    Some(FfiItemEvent::DrmSegmentDecryptFailed {
        variant: ItemDecode::narrow_u32(get_f64(data, "variant")?),
        segment_index: ItemDecode::narrow_u32(get_f64(data, "segment_index")?),
        detail: get_str(data, "detail").unwrap_or_default(),
    })
}
