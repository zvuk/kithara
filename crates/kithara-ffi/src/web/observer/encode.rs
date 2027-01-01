use js_sys::{Array, Object};
use wasm_bindgen::JsValue;

use super::{
    enums::{
        action_at_item_end_str, advance_reason_str, crossfade_curve_str, evict_reason_str,
        playback_order_str, repeat_mode_str, route_change_reason_str, stretch_backend_kind_str,
        sync_status_str,
    },
    marshal::{
        consts::{FAILURE, KIND},
        encode_crossfade_duration, set_bool, set_f64, set_failure, set_id, set_js, set_opt_f64,
        set_opt_id, set_opt_str, set_opt_u64_f64, set_str, set_u64_f64,
    },
};
use crate::types::{
    FfiPlayerEvent, FfiPlayerStatus, FfiSyncSnapshot, FfiTimeControlStatus, FfiTrackStatus,
};

pub(crate) fn encode(event: &FfiPlayerEvent) -> JsValue {
    let obj = Object::new();
    set_str(&obj, KIND, player_event_kind(event));
    match event {
        FfiPlayerEvent::SynchronizationChanged { state } => encode_sync_snapshot(&obj, state),
        FfiPlayerEvent::SessionTempoChanged { beats_per_minute } => {
            set_f64(&obj, "beats_per_minute", *beats_per_minute);
        }
        FfiPlayerEvent::TimeChanged { seconds }
        | FfiPlayerEvent::DurationChanged { seconds }
        | FfiPlayerEvent::BufferedDurationChanged { seconds } => {
            set_f64(&obj, "seconds", *seconds);
        }
        FfiPlayerEvent::RateChanged { rate } => {
            set_f64(&obj, "rate", f64::from(*rate));
        }
        FfiPlayerEvent::CurrentItemChanged { item_id } => {
            set_opt_id(&obj, "item_id", *item_id);
        }
        FfiPlayerEvent::StatusChanged { status } => {
            set_f64(&obj, "status", player_status_code(*status));
        }
        FfiPlayerEvent::TimeControlStatusChanged { status } => {
            set_f64(&obj, "status", time_control_code(*status));
        }
        FfiPlayerEvent::Error { error } => {
            set_str(&obj, "error", error);
        }
        FfiPlayerEvent::VolumeChanged { volume }
        | FfiPlayerEvent::MasterVolumeChanged { volume } => {
            set_f64(&obj, "volume", f64::from(*volume));
        }
        FfiPlayerEvent::MuteChanged { muted } => {
            set_bool(&obj, "muted", *muted);
        }
        FfiPlayerEvent::ItemDidPlayToEnd
        | FfiPlayerEvent::QueueEnded
        | FfiPlayerEvent::EngineStarted
        | FfiPlayerEvent::EngineStopped
        | FfiPlayerEvent::CrossfadeCompleted
        | FfiPlayerEvent::CrossfadeCancelled => {}
        FfiPlayerEvent::ItemDidFail { item_id, failure } => {
            set_opt_id(&obj, "item_id", *item_id);
            set_failure(&obj, FAILURE, failure);
        }
        FfiPlayerEvent::TrackMetadataChanged { item_id }
        | FfiPlayerEvent::TrackRemoved { item_id } => {
            set_id(&obj, "item_id", *item_id);
        }
        FfiPlayerEvent::TrackStatusChanged { item_id, status } => {
            set_id(&obj, "item_id", *item_id);
            encode_track_status(&obj, status);
        }
        FfiPlayerEvent::CrossfadeStarted { settings }
        | FfiPlayerEvent::CrossfadeSettingsChanged { settings } => {
            let _ = encode_crossfade_duration(&obj, settings.duration);
            set_str(&obj, "curve", crossfade_curve_str(settings.curve));
            set_f64(&obj, "depth", f64::from(settings.depth));
            set_f64(&obj, "position", f64::from(settings.position));
        }
        FfiPlayerEvent::PlaybackOrderChanged { order } => {
            set_str(&obj, "order", playback_order_str(*order));
        }
        FfiPlayerEvent::ActionAtItemEndChanged { action } => {
            set_str(&obj, "action", action_at_item_end_str(*action));
        }
        FfiPlayerEvent::TrackAdded { item_id, index }
        | FfiPlayerEvent::NextTrackReady { item_id, index } => {
            set_id(&obj, "item_id", *item_id);
            set_u64_f64(&obj, "index", *index);
        }
        FfiPlayerEvent::TrackLoadFailed {
            item_id,
            failure,
            auto_skipped,
        } => {
            set_id(&obj, "item_id", *item_id);
            set_failure(&obj, FAILURE, failure);
            set_bool(&obj, "auto_skipped", *auto_skipped);
        }
        FfiPlayerEvent::RepeatModeChanged { mode } => {
            set_str(&obj, "mode", repeat_mode_str(*mode));
        }
        FfiPlayerEvent::CurrentItemAdvanced { item_id, reason } => {
            set_opt_id(&obj, "item_id", *item_id);
            set_str(&obj, "reason", advance_reason_str(*reason));
        }
        FfiPlayerEvent::AudioRouteChanged { reason } => {
            set_str(&obj, "reason", route_change_reason_str(*reason));
        }
        FfiPlayerEvent::DjBpmDetected {
            slot,
            bpm,
            confidence,
            first_beat_offset_seconds,
        } => {
            set_u64_f64(&obj, "slot", *slot);
            set_f64(&obj, "bpm", *bpm);
            set_opt_f64(&obj, "confidence", confidence.map(f64::from));
            set_f64(
                &obj,
                "first_beat_offset_seconds",
                *first_beat_offset_seconds,
            );
        }
        FfiPlayerEvent::DjKeylockChanged { on } => {
            set_bool(&obj, "on", *on);
        }
        FfiPlayerEvent::DjStretchBackendChanged { kind } => {
            set_str(&obj, "backend", stretch_backend_kind_str(*kind));
        }
        FfiPlayerEvent::AssetCommitted {
            asset_root,
            rel_path,
            final_len,
        } => {
            set_str(&obj, "asset_root", asset_root);
            set_str(&obj, "rel_path", rel_path);
            set_opt_u64_f64(&obj, "final_len", *final_len);
        }
        FfiPlayerEvent::AssetFailed {
            asset_root,
            rel_path,
            reason,
        } => {
            set_str(&obj, "asset_root", asset_root);
            set_str(&obj, "rel_path", rel_path);
            set_str(&obj, "reason", reason);
        }
        FfiPlayerEvent::AssetEvicted { asset_root, reason } => {
            set_str(&obj, "asset_root", asset_root);
            set_str(&obj, "reason", evict_reason_str(*reason));
        }
    }
    obj.into()
}

fn player_event_kind(event: &FfiPlayerEvent) -> &'static str {
    match event {
        FfiPlayerEvent::SynchronizationChanged { .. } => "SynchronizationChanged",
        FfiPlayerEvent::SessionTempoChanged { .. } => "SessionTempoChanged",
        FfiPlayerEvent::TimeChanged { .. } => "TimeChanged",
        FfiPlayerEvent::RateChanged { .. } => "RateChanged",
        FfiPlayerEvent::CurrentItemChanged { .. } => "CurrentItemChanged",
        FfiPlayerEvent::StatusChanged { .. } => "StatusChanged",
        FfiPlayerEvent::TimeControlStatusChanged { .. } => "TimeControlStatusChanged",
        FfiPlayerEvent::Error { .. } => "Error",
        FfiPlayerEvent::DurationChanged { .. } => "DurationChanged",
        FfiPlayerEvent::BufferedDurationChanged { .. } => "BufferedDurationChanged",
        FfiPlayerEvent::VolumeChanged { .. } => "VolumeChanged",
        FfiPlayerEvent::MuteChanged { .. } => "MuteChanged",
        FfiPlayerEvent::ItemDidPlayToEnd => "ItemDidPlayToEnd",
        FfiPlayerEvent::ItemDidFail { .. } => "ItemDidFail",
        FfiPlayerEvent::TrackMetadataChanged { .. } => "TrackMetadataChanged",
        FfiPlayerEvent::TrackStatusChanged { .. } => "TrackStatusChanged",
        FfiPlayerEvent::QueueEnded => "QueueEnded",
        FfiPlayerEvent::CrossfadeStarted { .. } => "CrossfadeStarted",
        FfiPlayerEvent::CrossfadeSettingsChanged { .. } => "CrossfadeSettingsChanged",
        FfiPlayerEvent::PlaybackOrderChanged { .. } => "PlaybackOrderChanged",
        FfiPlayerEvent::ActionAtItemEndChanged { .. } => "ActionAtItemEndChanged",
        FfiPlayerEvent::TrackAdded { .. } => "TrackAdded",
        FfiPlayerEvent::TrackRemoved { .. } => "TrackRemoved",
        FfiPlayerEvent::TrackLoadFailed { .. } => "TrackLoadFailed",
        FfiPlayerEvent::RepeatModeChanged { .. } => "RepeatModeChanged",
        FfiPlayerEvent::NextTrackReady { .. } => "NextTrackReady",
        FfiPlayerEvent::CurrentItemAdvanced { .. } => "CurrentItemAdvanced",
        FfiPlayerEvent::EngineStarted => "EngineStarted",
        FfiPlayerEvent::EngineStopped => "EngineStopped",
        FfiPlayerEvent::CrossfadeCompleted => "CrossfadeCompleted",
        FfiPlayerEvent::CrossfadeCancelled => "CrossfadeCancelled",
        FfiPlayerEvent::MasterVolumeChanged { .. } => "MasterVolumeChanged",
        FfiPlayerEvent::AudioRouteChanged { .. } => "AudioRouteChanged",
        FfiPlayerEvent::DjBpmDetected { .. } => "DjBpmDetected",
        FfiPlayerEvent::DjKeylockChanged { .. } => "DjKeylockChanged",
        FfiPlayerEvent::DjStretchBackendChanged { .. } => "DjStretchBackendChanged",
        FfiPlayerEvent::AssetCommitted { .. } => "AssetCommitted",
        FfiPlayerEvent::AssetFailed { .. } => "AssetFailed",
        FfiPlayerEvent::AssetEvicted { .. } => "AssetEvicted",
    }
}

fn encode_track_status(obj: &Object, status: &FfiTrackStatus) {
    let code = match status {
        FfiTrackStatus::Pending => 0.0,
        FfiTrackStatus::Loading => 1.0,
        FfiTrackStatus::Slow => 2.0,
        FfiTrackStatus::Loaded => 3.0,
        FfiTrackStatus::Failed { .. } => 4.0,
        FfiTrackStatus::Consumed => 5.0,
        FfiTrackStatus::Cancelled => 6.0,
    };
    set_f64(obj, "status", code);
    if let FfiTrackStatus::Failed { failure } = status {
        set_failure(obj, FAILURE, failure);
    }
}

fn player_status_code(status: FfiPlayerStatus) -> f64 {
    match status {
        FfiPlayerStatus::Unknown => 0.0,
        FfiPlayerStatus::ReadyToPlay => 1.0,
        FfiPlayerStatus::Failed => 2.0,
    }
}

fn time_control_code(status: FfiTimeControlStatus) -> f64 {
    match status {
        FfiTimeControlStatus::Paused => 0.0,
        FfiTimeControlStatus::WaitingToPlay => 1.0,
        FfiTimeControlStatus::Playing => 2.0,
    }
}

fn encode_sync_snapshot(obj: &Object, state: &FfiSyncSnapshot) {
    set_bool(obj, "requested", state.requested);
    if let Some(key_lock) = state.key_lock {
        set_bool(obj, "key_lock", key_lock);
    }
    let tracks = Array::new();
    for track in &state.tracks {
        let entry = Object::new();
        set_id(&entry, "item", track.item);
        set_str(&entry, "status", sync_status_str(track.status));
        set_opt_str(&entry, "reason", track.reason.as_deref());
        tracks.push(&entry);
    }
    set_js(obj, "tracks", &tracks);
}
