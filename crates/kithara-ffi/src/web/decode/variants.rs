use wasm_bindgen::JsValue;

use super::{
    super::marshal::{
        consts::FAILURE, get_bool, get_f64, get_failure, get_id_req, get_opt_id, narrow_f32,
    },
    payload,
};
use crate::types::FfiPlayerEvent;

pub(super) fn time_changed(data: &JsValue) -> Option<FfiPlayerEvent> {
    Some(FfiPlayerEvent::TimeChanged {
        seconds: get_f64(data, "seconds")?,
    })
}

pub(super) fn duration_changed(data: &JsValue) -> Option<FfiPlayerEvent> {
    Some(FfiPlayerEvent::DurationChanged {
        seconds: get_f64(data, "seconds")?,
    })
}

pub(super) fn buffered_duration_changed(data: &JsValue) -> Option<FfiPlayerEvent> {
    Some(FfiPlayerEvent::BufferedDurationChanged {
        seconds: get_f64(data, "seconds")?,
    })
}

pub(super) fn rate_changed(data: &JsValue) -> Option<FfiPlayerEvent> {
    Some(FfiPlayerEvent::RateChanged {
        rate: narrow_f32(get_f64(data, "rate")?),
    })
}

pub(super) fn volume_changed(data: &JsValue) -> Option<FfiPlayerEvent> {
    Some(FfiPlayerEvent::VolumeChanged {
        volume: narrow_f32(get_f64(data, "volume")?),
    })
}

pub(super) fn mute_changed(data: &JsValue) -> Option<FfiPlayerEvent> {
    Some(FfiPlayerEvent::MuteChanged {
        muted: get_bool(data, "muted")?,
    })
}

pub(super) fn status_changed(data: &JsValue) -> Option<FfiPlayerEvent> {
    Some(FfiPlayerEvent::StatusChanged {
        status: payload::decode_player_status(get_f64(data, "status")?),
    })
}

pub(super) fn time_control_status_changed(data: &JsValue) -> Option<FfiPlayerEvent> {
    Some(FfiPlayerEvent::TimeControlStatusChanged {
        status: payload::decode_time_control(get_f64(data, "status")?),
    })
}

pub(super) fn master_volume_changed(data: &JsValue) -> Option<FfiPlayerEvent> {
    Some(FfiPlayerEvent::MasterVolumeChanged {
        volume: narrow_f32(get_f64(data, "volume")?),
    })
}

pub(super) fn item_did_fail(data: &JsValue) -> Option<FfiPlayerEvent> {
    Some(FfiPlayerEvent::ItemDidFail {
        item_id: get_opt_id(data, "item_id"),
        failure: get_failure(data, FAILURE)?,
    })
}

pub(super) fn track_metadata_changed(data: &JsValue) -> Option<FfiPlayerEvent> {
    Some(FfiPlayerEvent::TrackMetadataChanged {
        item_id: get_id_req(data, "item_id")?,
    })
}

pub(super) fn track_status_changed(data: &JsValue) -> Option<FfiPlayerEvent> {
    Some(FfiPlayerEvent::TrackStatusChanged {
        item_id: get_id_req(data, "item_id")?,
        status: payload::decode_track_status(data),
    })
}

pub(super) fn track_removed(data: &JsValue) -> Option<FfiPlayerEvent> {
    Some(FfiPlayerEvent::TrackRemoved {
        item_id: get_id_req(data, "item_id")?,
    })
}

pub(super) fn track_added(data: &JsValue) -> Option<FfiPlayerEvent> {
    Some(FfiPlayerEvent::TrackAdded {
        item_id: get_id_req(data, "item_id")?,
        index: num_traits::cast(get_f64(data, "index")?).unwrap_or(0),
    })
}

pub(super) fn track_load_failed(data: &JsValue) -> Option<FfiPlayerEvent> {
    Some(FfiPlayerEvent::TrackLoadFailed {
        item_id: get_id_req(data, "item_id")?,
        failure: get_failure(data, FAILURE)?,
        auto_skipped: get_bool(data, "auto_skipped")?,
    })
}

pub(super) fn next_track_ready(data: &JsValue) -> Option<FfiPlayerEvent> {
    Some(FfiPlayerEvent::NextTrackReady {
        item_id: get_id_req(data, "item_id")?,
        index: num_traits::cast(get_f64(data, "index")?).unwrap_or(0),
    })
}

pub(super) fn crossfade_started(data: &JsValue) -> Option<FfiPlayerEvent> {
    Some(FfiPlayerEvent::CrossfadeStarted {
        settings: payload::decode_crossfade_settings(data)?,
    })
}

pub(super) fn crossfade_settings_changed(data: &JsValue) -> Option<FfiPlayerEvent> {
    Some(FfiPlayerEvent::CrossfadeSettingsChanged {
        settings: payload::decode_crossfade_settings(data)?,
    })
}

pub(super) fn synchronization_changed(data: &JsValue) -> Option<FfiPlayerEvent> {
    Some(FfiPlayerEvent::SynchronizationChanged {
        state: payload::decode_sync_snapshot(data)?,
    })
}

pub(super) fn session_tempo_changed(data: &JsValue) -> Option<FfiPlayerEvent> {
    Some(FfiPlayerEvent::SessionTempoChanged {
        beats_per_minute: get_f64(data, "beats_per_minute")?,
    })
}

pub(super) fn dj_bpm_detected(data: &JsValue) -> Option<FfiPlayerEvent> {
    Some(FfiPlayerEvent::DjBpmDetected {
        slot: num_traits::cast(get_f64(data, "slot")?).unwrap_or(0),
        bpm: get_f64(data, "bpm")?,
        confidence: get_f64(data, "confidence").map(narrow_f32),
        first_beat_offset_seconds: get_f64(data, "first_beat_offset_seconds")?,
    })
}

pub(super) fn dj_keylock_changed(data: &JsValue) -> Option<FfiPlayerEvent> {
    Some(FfiPlayerEvent::DjKeylockChanged {
        on: get_bool(data, "on")?,
    })
}
