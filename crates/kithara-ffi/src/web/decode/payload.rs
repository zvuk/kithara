use js_sys::{Array, Reflect};
use wasm_bindgen::{JsCast, JsValue};

use super::super::{
    enums::{decode_crossfade_curve, decode_sync_status},
    marshal::{
        consts::FAILURE, crossfade_length, discriminant, get_bool, get_f64, get_failure,
        get_id_req, get_str, narrow_f32,
    },
};
use crate::types::{
    FfiCrossfadeLength, FfiCrossfadeSettings, FfiPlayerStatus, FfiSourceFailure,
    FfiSourceFailureKind, FfiSyncSnapshot, FfiTimeControlStatus, FfiTrackStatus, FfiTrackSync,
};

pub(super) fn decode_crossfade_settings(data: &JsValue) -> Option<FfiCrossfadeSettings> {
    Some(FfiCrossfadeSettings {
        duration: decode_crossfade_duration(data)?,
        curve: decode_crossfade_curve(get_str(data, "curve")),
        depth: narrow_f32(get_f64(data, "depth")?),
        position: narrow_f32(get_f64(data, "position")?),
    })
}

pub(super) fn decode_player_status(code: f64) -> FfiPlayerStatus {
    match discriminant(code) {
        1 => FfiPlayerStatus::ReadyToPlay,
        2 => FfiPlayerStatus::Failed,
        _ => FfiPlayerStatus::Unknown,
    }
}

pub(super) fn decode_time_control(code: f64) -> FfiTimeControlStatus {
    match discriminant(code) {
        1 => FfiTimeControlStatus::WaitingToPlay,
        2 => FfiTimeControlStatus::Playing,
        _ => FfiTimeControlStatus::Paused,
    }
}

fn other_source_failure() -> FfiSourceFailure {
    FfiSourceFailure {
        kind: FfiSourceFailureKind::Other,
        detail: String::new(),
    }
}

pub(super) fn decode_track_status(data: &JsValue) -> FfiTrackStatus {
    match discriminant(get_f64(data, "status").unwrap_or(0.0)) {
        1 => FfiTrackStatus::Loading,
        2 => FfiTrackStatus::Slow,
        3 => FfiTrackStatus::Loaded,
        4 => FfiTrackStatus::Failed {
            failure: get_failure(data, FAILURE).unwrap_or_else(other_source_failure),
        },
        5 => FfiTrackStatus::Consumed,
        6 => FfiTrackStatus::Cancelled,
        _ => FfiTrackStatus::Pending,
    }
}

fn decode_crossfade_duration(data: &JsValue) -> Option<FfiCrossfadeLength> {
    crossfade_length(&Reflect::get(data, &"duration".into()).ok()?)
}

pub(super) fn decode_sync_snapshot(data: &JsValue) -> Option<FfiSyncSnapshot> {
    let arr = Reflect::get(data, &JsValue::from_str("tracks"))
        .ok()?
        .dyn_into::<Array>()
        .ok()?;
    let mut tracks: Vec<FfiTrackSync> = Vec::with_capacity(arr.length() as usize);
    for entry in arr.iter() {
        tracks.push(FfiTrackSync {
            item: get_id_req(&entry, "item")?,
            status: decode_sync_status(get_str(&entry, "status")),
            reason: get_str(&entry, "reason"),
        });
    }
    Some(FfiSyncSnapshot {
        requested: get_bool(data, "requested")?,
        key_lock: get_bool(data, "key_lock"),
        tracks,
    })
}
