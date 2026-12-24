use js_sys::{Array, Reflect, Uint8Array};
use wasm_bindgen::{JsCast, JsValue};

use super::super::{
    decode_item_values::ItemDecode,
    marshal::{get_f64, get_str, narrow_f32},
};
use crate::types::{FfiItemEvent, FfiTimeRange, FfiTrackMetadata, FfiVariant};

pub(super) fn decode_variants(data: &JsValue, key: &str) -> Option<Vec<FfiVariant>> {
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

pub(super) fn decode_variant(value: &JsValue) -> Option<FfiVariant> {
    Some(FfiVariant {
        name: get_str(value, "name"),
        index: ItemDecode::narrow_u32(get_f64(value, "index")?),
        bandwidth_bps: ItemDecode::narrow_u64(get_f64(value, "bandwidth_bps")?),
    })
}

pub(super) fn decode_time_ranges(data: &JsValue, key: &str) -> Option<Vec<FfiTimeRange>> {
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

pub(super) fn track_metadata_changed(event: &JsValue) -> Option<FfiItemEvent> {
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
