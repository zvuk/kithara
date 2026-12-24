use wasm_bindgen::JsValue;

use super::{
    super::{
        enums::{
            decode_action_at_item_end, decode_advance_reason, decode_evict_reason,
            decode_playback_order, decode_repeat_mode, decode_route_change_reason,
            decode_stretch_backend_kind,
        },
        marshal::{get_f64, get_opt_id, get_str},
    },
    variants,
};
use crate::types::FfiPlayerEvent;

pub(crate) fn decode(data: &JsValue) -> Option<FfiPlayerEvent> {
    let kind = get_str(data, "kind")?;
    match kind.as_str() {
        "TimeChanged" => variants::time_changed(data),
        "DurationChanged" => variants::duration_changed(data),
        "BufferedDurationChanged" => variants::buffered_duration_changed(data),
        "RateChanged" => variants::rate_changed(data),
        "VolumeChanged" => variants::volume_changed(data),
        "MuteChanged" => variants::mute_changed(data),
        "CurrentItemChanged" => Some(FfiPlayerEvent::CurrentItemChanged {
            item_id: get_opt_id(data, "item_id"),
        }),
        "StatusChanged" => variants::status_changed(data),
        "TimeControlStatusChanged" => variants::time_control_status_changed(data),
        "Error" => Some(FfiPlayerEvent::Error {
            error: get_str(data, "error").unwrap_or_default(),
        }),
        "MasterVolumeChanged" => variants::master_volume_changed(data),
        "AudioRouteChanged" => Some(FfiPlayerEvent::AudioRouteChanged {
            reason: decode_route_change_reason(get_str(data, "reason")),
        }),
        "ItemDidPlayToEnd" => Some(FfiPlayerEvent::ItemDidPlayToEnd),
        "ItemDidFail" => variants::item_did_fail(data),
        "TrackMetadataChanged" => variants::track_metadata_changed(data),
        "TrackStatusChanged" => variants::track_status_changed(data),
        "QueueEnded" => Some(FfiPlayerEvent::QueueEnded),
        "TrackRemoved" => variants::track_removed(data),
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
        "TrackAdded" => variants::track_added(data),
        "TrackLoadFailed" => variants::track_load_failed(data),
        "NextTrackReady" => variants::next_track_ready(data),
        "EngineStarted" => Some(FfiPlayerEvent::EngineStarted),
        "EngineStopped" => Some(FfiPlayerEvent::EngineStopped),
        "CrossfadeStarted" => variants::crossfade_started(data),
        "CrossfadeSettingsChanged" => variants::crossfade_settings_changed(data),
        "CrossfadeCompleted" => Some(FfiPlayerEvent::CrossfadeCompleted),
        "CrossfadeCancelled" => Some(FfiPlayerEvent::CrossfadeCancelled),
        "SynchronizationChanged" => variants::synchronization_changed(data),
        "SessionTempoChanged" => variants::session_tempo_changed(data),
        "DjBpmDetected" => variants::dj_bpm_detected(data),
        "DjKeylockChanged" => variants::dj_keylock_changed(data),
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
