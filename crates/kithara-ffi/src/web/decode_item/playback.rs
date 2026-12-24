use js_sys::Reflect;
use wasm_bindgen::JsValue;

use super::{
    super::{
        decode_item_values::ItemDecode,
        marshal::{consts::FAILURE, get_bool, get_f64, get_failure, get_str, narrow_f32},
    },
    payload,
};
use crate::types::FfiItemEvent;

pub(super) fn duration_changed(data: &JsValue) -> Option<FfiItemEvent> {
    Some(FfiItemEvent::DurationChanged {
        seconds: get_f64(data, "seconds")?,
    })
}

pub(super) fn loaded_ranges_changed(data: &JsValue) -> Option<FfiItemEvent> {
    Some(FfiItemEvent::LoadedRangesChanged {
        ranges: payload::decode_time_ranges(data, "ranges")?,
    })
}

pub(super) fn status_changed(data: &JsValue) -> Option<FfiItemEvent> {
    Some(FfiItemEvent::StatusChanged {
        status: ItemDecode::decode_item_status(get_f64(data, "status")?),
    })
}

pub(super) fn seek_complete(data: &JsValue) -> Option<FfiItemEvent> {
    Some(FfiItemEvent::SeekComplete {
        position_seconds: get_f64(data, "position_seconds")?,
    })
}

pub(super) fn seek_rejected(data: &JsValue) -> Option<FfiItemEvent> {
    Some(FfiItemEvent::SeekRejected {
        target_seconds: get_f64(data, "target_seconds")?,
    })
}

pub(super) fn error(data: &JsValue) -> Option<FfiItemEvent> {
    Some(FfiItemEvent::Error {
        failure: get_failure(data, FAILURE)?,
    })
}

pub(super) fn track_failed(data: &JsValue) -> Option<FfiItemEvent> {
    Some(FfiItemEvent::TrackFailed {
        reason: ItemDecode::decode_track_failure_kind(data)?,
    })
}

pub(super) fn variants_discovered(data: &JsValue) -> Option<FfiItemEvent> {
    Some(FfiItemEvent::VariantsDiscovered {
        variants: payload::decode_variants(data, "variants")?,
    })
}

pub(super) fn variant_selected(data: &JsValue) -> Option<FfiItemEvent> {
    Some(FfiItemEvent::VariantSelected {
        variant: payload::decode_variant(&Reflect::get(data, &JsValue::from_str("variant")).ok()?)?,
    })
}

pub(super) fn variant_applied(data: &JsValue) -> Option<FfiItemEvent> {
    Some(FfiItemEvent::VariantApplied {
        variant: payload::decode_variant(&Reflect::get(data, &JsValue::from_str("variant")).ok()?)?,
    })
}

pub(super) fn decoder_changed(data: &JsValue) -> Option<FfiItemEvent> {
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

pub(super) fn decode_error(data: &JsValue) -> Option<FfiItemEvent> {
    Some(FfiItemEvent::DecodeError {
        class: ItemDecode::decode_decode_error_class(get_str(data, "class")),
        kind: ItemDecode::decode_decode_error_kind(data)?,
        codec: get_str(data, "codec").map(|value| ItemDecode::decode_audio_codec_kind(Some(value))),
        detail: get_str(data, "detail").unwrap_or_default(),
    })
}

pub(super) fn gapless_resolved(data: &JsValue) -> Option<FfiItemEvent> {
    Some(FfiItemEvent::GaplessResolved {
        leading_frames: ItemDecode::narrow_u64(get_f64(data, "leading_frames")?),
        trailing_frames: ItemDecode::narrow_u64(get_f64(data, "trailing_frames")?),
        domain: ItemDecode::decode_frame_domain(get_str(data, "domain")),
        codec: get_str(data, "codec").map(|value| ItemDecode::decode_audio_codec_kind(Some(value))),
        sample_rate: ItemDecode::narrow_u32(get_f64(data, "sample_rate")?),
    })
}

pub(super) fn decoder_ready(data: &JsValue) -> Option<FfiItemEvent> {
    Some(FfiItemEvent::DecoderReady {
        base_offset: ItemDecode::narrow_u64(get_f64(data, "base_offset")?),
        variant: get_f64(data, "variant").map(ItemDecode::narrow_u32),
    })
}

pub(super) fn audio_format_detected(data: &JsValue) -> Option<FfiItemEvent> {
    Some(FfiItemEvent::AudioFormatDetected {
        channels: ItemDecode::narrow_u16(get_f64(data, "channels")?),
        sample_rate: ItemDecode::narrow_u32(get_f64(data, "sample_rate")?),
    })
}

pub(super) fn audio_format_changed(data: &JsValue) -> Option<FfiItemEvent> {
    Some(FfiItemEvent::AudioFormatChanged {
        old_channels: ItemDecode::narrow_u16(get_f64(data, "old_channels")?),
        old_sample_rate: ItemDecode::narrow_u32(get_f64(data, "old_sample_rate")?),
        new_channels: ItemDecode::narrow_u16(get_f64(data, "new_channels")?),
        new_sample_rate: ItemDecode::narrow_u32(get_f64(data, "new_sample_rate")?),
    })
}

pub(super) fn resampler_configured(data: &JsValue) -> Option<FfiItemEvent> {
    Some(FfiItemEvent::ResamplerConfigured {
        backend: ItemDecode::decode_resampler_kind(get_str(data, "backend")),
        input_rate: ItemDecode::narrow_u32(get_f64(data, "input_rate")?),
        output_rate: ItemDecode::narrow_u32(get_f64(data, "output_rate")?),
        channels: ItemDecode::narrow_u16(get_f64(data, "channels")?),
        bypassed: get_bool(data, "bypassed")?,
    })
}

pub(super) fn playback_resampler_configured(data: &JsValue) -> Option<FfiItemEvent> {
    Some(FfiItemEvent::PlaybackResamplerConfigured {
        backend: ItemDecode::decode_playback_resampler_kind(get_str(data, "backend")),
        host_sample_rate: ItemDecode::narrow_u32(get_f64(data, "host_sample_rate")?),
        source_sample_rate: ItemDecode::narrow_u32(get_f64(data, "source_sample_rate")?),
        active: get_bool(data, "active")?,
    })
}

pub(super) fn underrun_started(data: &JsValue) -> Option<FfiItemEvent> {
    Some(FfiItemEvent::UnderrunStarted {
        position_ms: ItemDecode::narrow_u64(get_f64(data, "position_ms")?),
    })
}

pub(super) fn underrun_ended(data: &JsValue) -> Option<FfiItemEvent> {
    Some(FfiItemEvent::UnderrunEnded {
        position_ms: ItemDecode::narrow_u64(get_f64(data, "position_ms")?),
    })
}

pub(super) fn buffer_health(data: &JsValue) -> Option<FfiItemEvent> {
    Some(FfiItemEvent::BufferHealth {
        buffered_ms: ItemDecode::narrow_u64(get_f64(data, "buffered_ms")?),
        decoded_frontier_ms: ItemDecode::narrow_u64(get_f64(data, "decoded_frontier_ms")?),
    })
}

pub(super) fn engine_load(data: &JsValue) -> Option<FfiItemEvent> {
    Some(FfiItemEvent::EngineLoad {
        load: narrow_f32(get_f64(data, "load")?),
        ms_per_chunk: narrow_f32(get_f64(data, "ms_per_chunk")?),
        realtime_factor: narrow_f32(get_f64(data, "realtime_factor")?),
    })
}
