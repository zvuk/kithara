use js_sys::{Array, Reflect};
use wasm_bindgen::{JsCast, JsValue};

use super::{
    enums::{
        decode_action_at_item_end, decode_advance_reason, decode_crossfade_curve,
        decode_evict_reason, decode_playback_order, decode_repeat_mode, decode_route_change_reason,
        decode_stretch_backend_kind, decode_sync_status,
    },
    marshal::{
        consts::FAILURE, crossfade_length, discriminant, get_bool, get_f64, get_failure,
        get_id_req, get_opt_id, get_str, narrow_f32,
    },
};
use crate::types::{
    FfiCrossfadeLength, FfiCrossfadeSettings, FfiPlayerEvent, FfiPlayerStatus, FfiSourceFailure,
    FfiSourceFailureKind, FfiSyncSnapshot, FfiTimeControlStatus, FfiTrackStatus, FfiTrackSync,
};

pub(crate) fn decode(data: &JsValue) -> Option<FfiPlayerEvent> {
    let kind = get_str(data, "kind")?;
    match kind.as_str() {
        "TimeChanged" => time_changed(data),
        "DurationChanged" => duration_changed(data),
        "BufferedDurationChanged" => buffered_duration_changed(data),
        "RateChanged" => rate_changed(data),
        "VolumeChanged" => volume_changed(data),
        "MuteChanged" => mute_changed(data),
        "CurrentItemChanged" => Some(FfiPlayerEvent::CurrentItemChanged {
            item_id: get_opt_id(data, "item_id"),
        }),
        "StatusChanged" => status_changed(data),
        "TimeControlStatusChanged" => time_control_status_changed(data),
        "Error" => Some(FfiPlayerEvent::Error {
            error: get_str(data, "error").unwrap_or_default(),
        }),
        "MasterVolumeChanged" => master_volume_changed(data),
        "AudioRouteChanged" => Some(FfiPlayerEvent::AudioRouteChanged {
            reason: decode_route_change_reason(get_str(data, "reason")),
        }),
        "ItemDidPlayToEnd" => Some(FfiPlayerEvent::ItemDidPlayToEnd),
        "ItemDidFail" => item_did_fail(data),
        "TrackMetadataChanged" => track_metadata_changed(data),
        "TrackStatusChanged" => track_status_changed(data),
        "QueueEnded" => Some(FfiPlayerEvent::QueueEnded),
        "TrackRemoved" => track_removed(data),
        "RepeatModeChanged" => Some(FfiPlayerEvent::RepeatModeChanged {
            mode: decode_repeat_mode(get_str(data, "mode")),
        }),
        "CurrentItemAdvanced" => Some(FfiPlayerEvent::CurrentItemAdvanced {
            item_id: get_opt_id(data, "item_id"),
            reason: decode_advance_reason(get_str(data, "reason")),
        }),
        "PlaybackOrderChanged" => Some(FfiPlayerEvent::PlaybackOrderChanged {
            order: decode_playback_order(get_str(data, "order")),
        }),
        "ActionAtItemEndChanged" => Some(FfiPlayerEvent::ActionAtItemEndChanged {
            action: decode_action_at_item_end(get_str(data, "action")),
        }),
        "TrackAdded" => track_added(data),
        "TrackLoadFailed" => track_load_failed(data),
        "NextTrackReady" => next_track_ready(data),
        "EngineStarted" => Some(FfiPlayerEvent::EngineStarted),
        "EngineStopped" => Some(FfiPlayerEvent::EngineStopped),
        "CrossfadeStarted" => crossfade_started(data),
        "CrossfadeSettingsChanged" => crossfade_settings_changed(data),
        "CrossfadeCompleted" => Some(FfiPlayerEvent::CrossfadeCompleted),
        "CrossfadeCancelled" => Some(FfiPlayerEvent::CrossfadeCancelled),
        "SynchronizationChanged" => synchronization_changed(data),
        "SessionTempoChanged" => session_tempo_changed(data),
        "DjBpmDetected" => dj_bpm_detected(data),
        "DjKeylockChanged" => dj_keylock_changed(data),
        "DjStretchBackendChanged" => Some(FfiPlayerEvent::DjStretchBackendChanged {
            kind: decode_stretch_backend_kind(get_str(data, "backend")),
        }),
        "AssetCommitted" => Some(FfiPlayerEvent::AssetCommitted {
            asset_root: get_str(data, "asset_root").unwrap_or_default(),
            rel_path: get_str(data, "rel_path").unwrap_or_default(),
            final_len: get_f64(data, "final_len").map(|value| num_traits::cast(value).unwrap_or(0)),
        }),
        "AssetFailed" => Some(FfiPlayerEvent::AssetFailed {
            asset_root: get_str(data, "asset_root").unwrap_or_default(),
            rel_path: get_str(data, "rel_path").unwrap_or_default(),
            reason: get_str(data, "reason").unwrap_or_default(),
        }),
        "AssetEvicted" => Some(FfiPlayerEvent::AssetEvicted {
            asset_root: get_str(data, "asset_root").unwrap_or_default(),
            reason: decode_evict_reason(get_str(data, "reason")),
        }),
        _ => None,
    }
}

fn time_changed(data: &JsValue) -> Option<FfiPlayerEvent> {
    Some(FfiPlayerEvent::TimeChanged {
        seconds: get_f64(data, "seconds")?,
    })
}

fn duration_changed(data: &JsValue) -> Option<FfiPlayerEvent> {
    Some(FfiPlayerEvent::DurationChanged {
        seconds: get_f64(data, "seconds")?,
    })
}

fn buffered_duration_changed(data: &JsValue) -> Option<FfiPlayerEvent> {
    Some(FfiPlayerEvent::BufferedDurationChanged {
        seconds: get_f64(data, "seconds")?,
    })
}

fn rate_changed(data: &JsValue) -> Option<FfiPlayerEvent> {
    Some(FfiPlayerEvent::RateChanged {
        rate: narrow_f32(get_f64(data, "rate")?),
    })
}

fn volume_changed(data: &JsValue) -> Option<FfiPlayerEvent> {
    Some(FfiPlayerEvent::VolumeChanged {
        volume: narrow_f32(get_f64(data, "volume")?),
    })
}

fn mute_changed(data: &JsValue) -> Option<FfiPlayerEvent> {
    Some(FfiPlayerEvent::MuteChanged {
        muted: get_bool(data, "muted")?,
    })
}

fn status_changed(data: &JsValue) -> Option<FfiPlayerEvent> {
    Some(FfiPlayerEvent::StatusChanged {
        status: decode_player_status(get_f64(data, "status")?),
    })
}

fn time_control_status_changed(data: &JsValue) -> Option<FfiPlayerEvent> {
    Some(FfiPlayerEvent::TimeControlStatusChanged {
        status: decode_time_control(get_f64(data, "status")?),
    })
}

fn master_volume_changed(data: &JsValue) -> Option<FfiPlayerEvent> {
    Some(FfiPlayerEvent::MasterVolumeChanged {
        volume: narrow_f32(get_f64(data, "volume")?),
    })
}

fn item_did_fail(data: &JsValue) -> Option<FfiPlayerEvent> {
    Some(FfiPlayerEvent::ItemDidFail {
        item_id: get_opt_id(data, "item_id"),
        failure: get_failure(data, FAILURE)?,
    })
}

fn track_metadata_changed(data: &JsValue) -> Option<FfiPlayerEvent> {
    Some(FfiPlayerEvent::TrackMetadataChanged {
        item_id: get_id_req(data, "item_id")?,
    })
}

fn track_status_changed(data: &JsValue) -> Option<FfiPlayerEvent> {
    Some(FfiPlayerEvent::TrackStatusChanged {
        item_id: get_id_req(data, "item_id")?,
        status: decode_track_status(data),
    })
}

fn track_removed(data: &JsValue) -> Option<FfiPlayerEvent> {
    Some(FfiPlayerEvent::TrackRemoved {
        item_id: get_id_req(data, "item_id")?,
    })
}

fn track_added(data: &JsValue) -> Option<FfiPlayerEvent> {
    Some(FfiPlayerEvent::TrackAdded {
        item_id: get_id_req(data, "item_id")?,
        index: num_traits::cast(get_f64(data, "index")?).unwrap_or(0),
    })
}

fn track_load_failed(data: &JsValue) -> Option<FfiPlayerEvent> {
    Some(FfiPlayerEvent::TrackLoadFailed {
        item_id: get_id_req(data, "item_id")?,
        failure: get_failure(data, FAILURE)?,
        auto_skipped: get_bool(data, "auto_skipped")?,
    })
}

fn next_track_ready(data: &JsValue) -> Option<FfiPlayerEvent> {
    Some(FfiPlayerEvent::NextTrackReady {
        item_id: get_id_req(data, "item_id")?,
        index: num_traits::cast(get_f64(data, "index")?).unwrap_or(0),
    })
}

fn crossfade_started(data: &JsValue) -> Option<FfiPlayerEvent> {
    Some(FfiPlayerEvent::CrossfadeStarted {
        settings: decode_crossfade_settings(data)?,
    })
}

fn crossfade_settings_changed(data: &JsValue) -> Option<FfiPlayerEvent> {
    Some(FfiPlayerEvent::CrossfadeSettingsChanged {
        settings: decode_crossfade_settings(data)?,
    })
}

fn synchronization_changed(data: &JsValue) -> Option<FfiPlayerEvent> {
    Some(FfiPlayerEvent::SynchronizationChanged {
        state: decode_sync_snapshot(data)?,
    })
}

fn session_tempo_changed(data: &JsValue) -> Option<FfiPlayerEvent> {
    Some(FfiPlayerEvent::SessionTempoChanged {
        beats_per_minute: get_f64(data, "beats_per_minute")?,
    })
}

fn dj_bpm_detected(data: &JsValue) -> Option<FfiPlayerEvent> {
    Some(FfiPlayerEvent::DjBpmDetected {
        slot: num_traits::cast(get_f64(data, "slot")?).unwrap_or(0),
        bpm: get_f64(data, "bpm")?,
        confidence: get_f64(data, "confidence").map(narrow_f32),
        first_beat_offset_seconds: get_f64(data, "first_beat_offset_seconds")?,
    })
}

fn dj_keylock_changed(data: &JsValue) -> Option<FfiPlayerEvent> {
    Some(FfiPlayerEvent::DjKeylockChanged {
        on: get_bool(data, "on")?,
    })
}

fn decode_crossfade_settings(data: &JsValue) -> Option<FfiCrossfadeSettings> {
    Some(FfiCrossfadeSettings {
        duration: decode_crossfade_duration(data)?,
        curve: decode_crossfade_curve(get_str(data, "curve")),
        depth: narrow_f32(get_f64(data, "depth")?),
        position: narrow_f32(get_f64(data, "position")?),
    })
}

fn decode_player_status(code: f64) -> FfiPlayerStatus {
    match discriminant(code) {
        1 => FfiPlayerStatus::ReadyToPlay,
        2 => FfiPlayerStatus::Failed,
        _ => FfiPlayerStatus::Unknown,
    }
}

fn decode_time_control(code: f64) -> FfiTimeControlStatus {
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

fn decode_track_status(data: &JsValue) -> FfiTrackStatus {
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

fn decode_sync_snapshot(data: &JsValue) -> Option<FfiSyncSnapshot> {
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
