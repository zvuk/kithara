use js_sys::{Array, Reflect};
use wasm_bindgen::{JsCast, JsValue};

use super::marshal::{
    consts::FAILURE, crossfade_length, discriminant, get_bool, get_f64, get_failure, get_id_req,
    get_opt_id, get_str, narrow_f32,
};
use crate::types::{
    FfiActionAtItemEnd, FfiAdvanceReason, FfiCrossfadeCurve, FfiCrossfadeLength,
    FfiCrossfadeSettings, FfiEvictReason, FfiPlaybackOrder, FfiPlayerEvent, FfiPlayerStatus,
    FfiRepeatMode, FfiRouteChangeReason, FfiSourceFailure, FfiSourceFailureKind,
    FfiStretchBackendKind, FfiSyncSnapshot, FfiSyncStatus, FfiTimeControlStatus, FfiTrackStatus,
    FfiTrackSync,
};

pub(crate) fn decode(data: &JsValue) -> Option<FfiPlayerEvent> {
    let kind = get_str(data, "kind")?;
    for decoder in [
        decode_playback_time_and_audio,
        decode_playback_state,
        decode_item_events,
        decode_queue_indexed,
        decode_mix_and_sync,
        decode_dj_and_assets,
    ] {
        if let Some(event) = decoder(&kind, data) {
            return Some(event);
        }
    }
    None
}

fn decode_playback_time_and_audio(kind: &str, data: &JsValue) -> Option<FfiPlayerEvent> {
    Some(match kind {
        "TimeChanged" => FfiPlayerEvent::TimeChanged {
            seconds: get_f64(data, "seconds")?,
        },
        "DurationChanged" => FfiPlayerEvent::DurationChanged {
            seconds: get_f64(data, "seconds")?,
        },
        "BufferedDurationChanged" => FfiPlayerEvent::BufferedDurationChanged {
            seconds: get_f64(data, "seconds")?,
        },
        "RateChanged" => FfiPlayerEvent::RateChanged {
            rate: narrow_f32(get_f64(data, "rate")?),
        },
        "VolumeChanged" => FfiPlayerEvent::VolumeChanged {
            volume: narrow_f32(get_f64(data, "volume")?),
        },
        "MuteChanged" => FfiPlayerEvent::MuteChanged {
            muted: get_bool(data, "muted")?,
        },
        _ => return None,
    })
}

fn decode_playback_state(kind: &str, data: &JsValue) -> Option<FfiPlayerEvent> {
    Some(match kind {
        "CurrentItemChanged" => FfiPlayerEvent::CurrentItemChanged {
            item_id: get_opt_id(data, "item_id"),
        },
        "StatusChanged" => FfiPlayerEvent::StatusChanged {
            status: decode_player_status(get_f64(data, "status")?),
        },
        "TimeControlStatusChanged" => FfiPlayerEvent::TimeControlStatusChanged {
            status: decode_time_control(get_f64(data, "status")?),
        },
        "Error" => FfiPlayerEvent::Error {
            error: get_str(data, "error").unwrap_or_default(),
        },
        "MasterVolumeChanged" => FfiPlayerEvent::MasterVolumeChanged {
            volume: narrow_f32(get_f64(data, "volume")?),
        },
        "AudioRouteChanged" => FfiPlayerEvent::AudioRouteChanged {
            reason: decode_route_change_reason(get_str(data, "reason")),
        },
        _ => return None,
    })
}

fn decode_item_events(kind: &str, data: &JsValue) -> Option<FfiPlayerEvent> {
    Some(match kind {
        "ItemDidPlayToEnd" => FfiPlayerEvent::ItemDidPlayToEnd,
        "ItemDidFail" => FfiPlayerEvent::ItemDidFail {
            item_id: get_opt_id(data, "item_id"),
            failure: get_failure(data, FAILURE)?,
        },
        "TrackMetadataChanged" => FfiPlayerEvent::TrackMetadataChanged {
            item_id: get_id_req(data, "item_id")?,
        },
        "TrackStatusChanged" => FfiPlayerEvent::TrackStatusChanged {
            item_id: get_id_req(data, "item_id")?,
            status: decode_track_status(data),
        },
        "QueueEnded" => FfiPlayerEvent::QueueEnded,
        "TrackRemoved" => FfiPlayerEvent::TrackRemoved {
            item_id: get_id_req(data, "item_id")?,
        },
        "RepeatModeChanged" => FfiPlayerEvent::RepeatModeChanged {
            mode: decode_repeat_mode(get_str(data, "mode")),
        },
        "CurrentItemAdvanced" => FfiPlayerEvent::CurrentItemAdvanced {
            item_id: get_opt_id(data, "item_id"),
            reason: decode_advance_reason(get_str(data, "reason")),
        },
        _ => return None,
    })
}

fn decode_queue_indexed(kind: &str, data: &JsValue) -> Option<FfiPlayerEvent> {
    Some(match kind {
        "PlaybackOrderChanged" => FfiPlayerEvent::PlaybackOrderChanged {
            order: decode_playback_order(get_str(data, "order")),
        },
        "ActionAtItemEndChanged" => FfiPlayerEvent::ActionAtItemEndChanged {
            action: decode_action_at_item_end(get_str(data, "action")),
        },
        "TrackAdded" => FfiPlayerEvent::TrackAdded {
            item_id: get_id_req(data, "item_id")?,
            index: num_traits::cast(get_f64(data, "index")?).unwrap_or(0),
        },
        "TrackLoadFailed" => FfiPlayerEvent::TrackLoadFailed {
            item_id: get_id_req(data, "item_id")?,
            failure: get_failure(data, FAILURE)?,
            auto_skipped: get_bool(data, "auto_skipped")?,
        },
        "NextTrackReady" => FfiPlayerEvent::NextTrackReady {
            item_id: get_id_req(data, "item_id")?,
            index: num_traits::cast(get_f64(data, "index")?).unwrap_or(0),
        },
        _ => return None,
    })
}

fn decode_mix_and_sync(kind: &str, data: &JsValue) -> Option<FfiPlayerEvent> {
    Some(match kind {
        "EngineStarted" => FfiPlayerEvent::EngineStarted,
        "EngineStopped" => FfiPlayerEvent::EngineStopped,
        "CrossfadeStarted" => FfiPlayerEvent::CrossfadeStarted {
            settings: decode_crossfade_settings(data)?,
        },
        "CrossfadeSettingsChanged" => FfiPlayerEvent::CrossfadeSettingsChanged {
            settings: decode_crossfade_settings(data)?,
        },
        "CrossfadeCompleted" => FfiPlayerEvent::CrossfadeCompleted,
        "CrossfadeCancelled" => FfiPlayerEvent::CrossfadeCancelled,
        "SynchronizationChanged" => FfiPlayerEvent::SynchronizationChanged {
            state: decode_sync_snapshot(data)?,
        },
        "SessionTempoChanged" => FfiPlayerEvent::SessionTempoChanged {
            beats_per_minute: get_f64(data, "beats_per_minute")?,
        },
        _ => return None,
    })
}

fn decode_dj_and_assets(kind: &str, data: &JsValue) -> Option<FfiPlayerEvent> {
    Some(match kind {
        "DjBpmDetected" => FfiPlayerEvent::DjBpmDetected {
            slot: num_traits::cast(get_f64(data, "slot")?).unwrap_or(0),
            bpm: get_f64(data, "bpm")?,
            confidence: get_f64(data, "confidence").map(narrow_f32),
            first_beat_offset_seconds: get_f64(data, "first_beat_offset_seconds")?,
        },
        "DjKeylockChanged" => FfiPlayerEvent::DjKeylockChanged {
            on: get_bool(data, "on")?,
        },
        "DjStretchBackendChanged" => FfiPlayerEvent::DjStretchBackendChanged {
            kind: decode_stretch_backend_kind(get_str(data, "backend")),
        },
        "AssetCommitted" => FfiPlayerEvent::AssetCommitted {
            asset_root: get_str(data, "asset_root").unwrap_or_default(),
            rel_path: get_str(data, "rel_path").unwrap_or_default(),
            final_len: get_f64(data, "final_len").map(|value| num_traits::cast(value).unwrap_or(0)),
        },
        "AssetFailed" => FfiPlayerEvent::AssetFailed {
            asset_root: get_str(data, "asset_root").unwrap_or_default(),
            rel_path: get_str(data, "rel_path").unwrap_or_default(),
            reason: get_str(data, "reason").unwrap_or_default(),
        },
        "AssetEvicted" => FfiPlayerEvent::AssetEvicted {
            asset_root: get_str(data, "asset_root").unwrap_or_default(),
            reason: decode_evict_reason(get_str(data, "reason")),
        },
        _ => return None,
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

fn decode_crossfade_curve(value: Option<String>) -> FfiCrossfadeCurve {
    match value.as_deref() {
        Some("Linear") => FfiCrossfadeCurve::Linear,
        Some("EqualPower") => FfiCrossfadeCurve::EqualPower,
        _ => FfiCrossfadeCurve::Unknown,
    }
}

fn decode_playback_order(value: Option<String>) -> FfiPlaybackOrder {
    match value.as_deref() {
        Some("Sequential") => FfiPlaybackOrder::Sequential,
        Some("Shuffle") => FfiPlaybackOrder::Shuffle,
        _ => FfiPlaybackOrder::Unknown,
    }
}

fn decode_action_at_item_end(value: Option<String>) -> FfiActionAtItemEnd {
    match value.as_deref() {
        Some("Advance") => FfiActionAtItemEnd::Advance,
        Some("Pause") => FfiActionAtItemEnd::Pause,
        Some("None") => FfiActionAtItemEnd::None,
        _ => FfiActionAtItemEnd::Unknown,
    }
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

fn decode_advance_reason(value: Option<String>) -> FfiAdvanceReason {
    match value.as_deref() {
        Some("InitialLoad") => FfiAdvanceReason::InitialLoad,
        Some("NaturalEof") => FfiAdvanceReason::NaturalEof,
        Some("CrossfadePreArm") => FfiAdvanceReason::CrossfadePreArm,
        Some("UserSelect") => FfiAdvanceReason::UserSelect,
        Some("UserNext") => FfiAdvanceReason::UserNext,
        Some("UserPrev") => FfiAdvanceReason::UserPrev,
        Some("TrackFailed") => FfiAdvanceReason::TrackFailed,
        Some("RemovedCurrent") => FfiAdvanceReason::RemovedCurrent,
        Some("Repeat") => FfiAdvanceReason::Repeat,
        Some("Cancelled") => FfiAdvanceReason::Cancelled,
        _ => FfiAdvanceReason::Unknown,
    }
}

fn decode_repeat_mode(value: Option<String>) -> FfiRepeatMode {
    match value.as_deref() {
        Some("Off") => FfiRepeatMode::Off,
        Some("One") => FfiRepeatMode::One,
        Some("All") => FfiRepeatMode::All,
        _ => FfiRepeatMode::Unknown,
    }
}

fn decode_route_change_reason(value: Option<String>) -> FfiRouteChangeReason {
    match value.as_deref() {
        Some("NewDeviceAvailable") => FfiRouteChangeReason::NewDeviceAvailable,
        Some("OldDeviceUnavailable") => FfiRouteChangeReason::OldDeviceUnavailable,
        Some("CategoryChange") => FfiRouteChangeReason::CategoryChange,
        Some("Override") => FfiRouteChangeReason::Override,
        Some("WakeFromSleep") => FfiRouteChangeReason::WakeFromSleep,
        Some("NoSuitableRouteForCategory") => FfiRouteChangeReason::NoSuitableRouteForCategory,
        Some("RouteConfigurationChange") => FfiRouteChangeReason::RouteConfigurationChange,
        _ => FfiRouteChangeReason::Unknown,
    }
}

fn decode_stretch_backend_kind(value: Option<String>) -> FfiStretchBackendKind {
    match value.as_deref() {
        Some("Signalsmith") => FfiStretchBackendKind::Signalsmith,
        Some("Bungee") => FfiStretchBackendKind::Bungee,
        _ => FfiStretchBackendKind::Unknown,
    }
}

fn decode_evict_reason(value: Option<String>) -> FfiEvictReason {
    match value.as_deref() {
        Some("QuotaBytes") => FfiEvictReason::QuotaBytes,
        Some("QuotaAssets") => FfiEvictReason::QuotaAssets,
        Some("Displaced") => FfiEvictReason::Displaced,
        _ => FfiEvictReason::Unknown,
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

fn decode_sync_status(value: Option<String>) -> FfiSyncStatus {
    match value.as_deref() {
        Some("On") => FfiSyncStatus::On,
        Some("WaitingForGrid") => FfiSyncStatus::WaitingForGrid,
        Some("Unsyncable") => FfiSyncStatus::Unsyncable,
        Some("Correcting") => FfiSyncStatus::Correcting,
        _ => FfiSyncStatus::Off,
    }
}
