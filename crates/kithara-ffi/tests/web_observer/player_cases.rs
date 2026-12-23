use super::*;

fn distinct_failure() -> FfiSourceFailure {
    source_failure(FfiSourceFailureKind::Forbidden, "blocked")
}

pub(super) fn player_transport_event_cases() -> Vec<(FfiPlayerEvent, &'static [&'static str])> {
    vec![
        (
            FfiPlayerEvent::TimeChanged { seconds: 12.5 },
            &["kind", "seconds"],
        ),
        (
            FfiPlayerEvent::DurationChanged { seconds: 240.25 },
            &["kind", "seconds"],
        ),
        (
            FfiPlayerEvent::BufferedDurationChanged { seconds: 30.5 },
            &["kind", "seconds"],
        ),
        (
            FfiPlayerEvent::RateChanged { rate: 1.25 },
            &["kind", "rate"],
        ),
        (
            FfiPlayerEvent::VolumeChanged { volume: 0.375 },
            &["kind", "volume"],
        ),
        (
            FfiPlayerEvent::MuteChanged { muted: true },
            &["kind", "muted"],
        ),
        (
            FfiPlayerEvent::CurrentItemChanged {
                item_id: Some(TrackId(MAX_SAFE_INTEGER)),
            },
            &["kind"],
        ),
        (
            FfiPlayerEvent::StatusChanged {
                status: FfiPlayerStatus::Failed,
            },
            &["kind", "status"],
        ),
        (
            FfiPlayerEvent::TimeControlStatusChanged {
                status: FfiTimeControlStatus::Playing,
            },
            &["kind", "status"],
        ),
        (
            FfiPlayerEvent::Error {
                error: "disk full".to_owned(),
            },
            &["kind"],
        ),
        (
            FfiPlayerEvent::MasterVolumeChanged { volume: 0.625 },
            &["kind", "volume"],
        ),
        (
            FfiPlayerEvent::AudioRouteChanged {
                reason: FfiRouteChangeReason::NewDeviceAvailable,
            },
            &["kind"],
        ),
        (FfiPlayerEvent::ItemDidPlayToEnd, &["kind"]),
        (
            FfiPlayerEvent::ItemDidFail {
                item_id: Some(TrackId(MAX_SAFE_INTEGER)),
                failure: distinct_failure(),
            },
            &["kind", "failure", "failure.kind"],
        ),
        (
            FfiPlayerEvent::TrackMetadataChanged {
                item_id: TrackId(MAX_SAFE_INTEGER),
            },
            &["kind", "item_id"],
        ),
    ]
}

pub(super) fn player_queue_event_cases() -> Vec<(FfiPlayerEvent, &'static [&'static str])> {
    vec![
        (
            FfiPlayerEvent::TrackStatusChanged {
                item_id: TrackId(MAX_SAFE_INTEGER),
                status: FfiTrackStatus::Loaded,
            },
            &["kind", "item_id"],
        ),
        (FfiPlayerEvent::QueueEnded, &["kind"]),
        (
            FfiPlayerEvent::TrackRemoved {
                item_id: TrackId(MAX_SAFE_INTEGER),
            },
            &["kind", "item_id"],
        ),
        (
            FfiPlayerEvent::RepeatModeChanged {
                mode: FfiRepeatMode::All,
            },
            &["kind"],
        ),
        (
            FfiPlayerEvent::CurrentItemAdvanced {
                item_id: Some(TrackId(MAX_SAFE_INTEGER)),
                reason: FfiAdvanceReason::UserNext,
            },
            &["kind"],
        ),
        (
            FfiPlayerEvent::PlaybackOrderChanged {
                order: FfiPlaybackOrder::Shuffle,
            },
            &["kind"],
        ),
        (
            FfiPlayerEvent::ActionAtItemEndChanged {
                action: FfiActionAtItemEnd::Pause,
            },
            &["kind"],
        ),
        (
            FfiPlayerEvent::TrackAdded {
                item_id: TrackId(MAX_SAFE_INTEGER),
                index: MAX_SAFE_INTEGER - 1,
            },
            &["kind", "item_id", "index"],
        ),
        (
            FfiPlayerEvent::TrackLoadFailed {
                item_id: TrackId(MAX_SAFE_INTEGER),
                failure: distinct_failure(),
                auto_skipped: true,
            },
            &["kind", "item_id", "failure", "failure.kind", "auto_skipped"],
        ),
        (
            FfiPlayerEvent::NextTrackReady {
                item_id: TrackId(MAX_SAFE_INTEGER),
                index: MAX_SAFE_INTEGER - 2,
            },
            &["kind", "item_id", "index"],
        ),
        (FfiPlayerEvent::EngineStarted, &["kind"]),
        (FfiPlayerEvent::EngineStopped, &["kind"]),
        (
            FfiPlayerEvent::CrossfadeStarted {
                settings: FfiCrossfadeSettings {
                    duration: FfiCrossfadeLength::Seconds(2.5),
                    curve: FfiCrossfadeCurve::Linear,
                    depth: 0.25,
                    position: 0.75,
                },
            },
            &[
                "kind",
                "duration",
                "duration.unit",
                "duration.value",
                "depth",
                "position",
            ],
        ),
        (
            FfiPlayerEvent::CrossfadeSettingsChanged {
                settings: FfiCrossfadeSettings {
                    duration: FfiCrossfadeLength::Bars(4),
                    curve: FfiCrossfadeCurve::EqualPower,
                    depth: 0.5,
                    position: 0.125,
                },
            },
            &[
                "kind",
                "duration",
                "duration.unit",
                "duration.value",
                "depth",
                "position",
            ],
        ),
        (FfiPlayerEvent::CrossfadeCompleted, &["kind"]),
        (FfiPlayerEvent::CrossfadeCancelled, &["kind"]),
    ]
}

pub(super) fn player_session_event_cases() -> Vec<(FfiPlayerEvent, &'static [&'static str])> {
    vec![
        (
            FfiPlayerEvent::SynchronizationChanged {
                state: FfiSyncSnapshot {
                    requested: true,
                    key_lock: Some(false),
                    tracks: vec![FfiTrackSync {
                        item: TrackId(MAX_SAFE_INTEGER),
                        status: FfiSyncStatus::WaitingForGrid,
                        reason: Some("loading".to_owned()),
                    }],
                },
            },
            &["kind", "tracks", "tracks.0.item", "requested"],
        ),
        (
            FfiPlayerEvent::SessionTempoChanged {
                beats_per_minute: 128.5,
            },
            &["kind", "beats_per_minute"],
        ),
        (
            FfiPlayerEvent::DjBpmDetected {
                slot: MAX_SAFE_INTEGER,
                bpm: 96.5,
                confidence: Some(0.875),
                first_beat_offset_seconds: 0.25,
            },
            &["kind", "slot", "bpm", "first_beat_offset_seconds"],
        ),
        (
            FfiPlayerEvent::DjKeylockChanged { on: true },
            &["kind", "on"],
        ),
        (
            FfiPlayerEvent::DjStretchBackendChanged {
                kind: FfiStretchBackendKind::Bungee,
            },
            &["kind"],
        ),
        (
            FfiPlayerEvent::AssetCommitted {
                asset_root: "roots/live".to_owned(),
                rel_path: "tracks/a.flac".to_owned(),
                final_len: Some(MAX_SAFE_INTEGER),
            },
            &["kind"],
        ),
        (
            FfiPlayerEvent::AssetFailed {
                asset_root: "roots/cache".to_owned(),
                rel_path: "tracks/b.mp3".to_owned(),
                reason: "checksum".to_owned(),
            },
            &["kind"],
        ),
        (
            FfiPlayerEvent::AssetEvicted {
                asset_root: "roots/quota".to_owned(),
                reason: FfiEvictReason::QuotaBytes,
            },
            &["kind"],
        ),
    ]
}
