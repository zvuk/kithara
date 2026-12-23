use super::types::FfiPlayerEvent;

pub(super) fn player_equal(actual: &FfiPlayerEvent, expected: &FfiPlayerEvent) {
    match expected {
        FfiPlayerEvent::TimeChanged { .. }
        | FfiPlayerEvent::DurationChanged { .. }
        | FfiPlayerEvent::BufferedDurationChanged { .. }
        | FfiPlayerEvent::RateChanged { .. }
        | FfiPlayerEvent::VolumeChanged { .. }
        | FfiPlayerEvent::MuteChanged { .. }
        | FfiPlayerEvent::CurrentItemChanged { .. }
        | FfiPlayerEvent::StatusChanged { .. }
        | FfiPlayerEvent::TimeControlStatusChanged { .. }
        | FfiPlayerEvent::Error { .. }
        | FfiPlayerEvent::MasterVolumeChanged { .. }
        | FfiPlayerEvent::AudioRouteChanged { .. }
        | FfiPlayerEvent::ItemDidPlayToEnd
        | FfiPlayerEvent::ItemDidFail { .. }
        | FfiPlayerEvent::TrackMetadataChanged { .. } => {
            transport_equal(actual, expected);
        }
        FfiPlayerEvent::TrackStatusChanged { .. }
        | FfiPlayerEvent::QueueEnded
        | FfiPlayerEvent::TrackRemoved { .. }
        | FfiPlayerEvent::RepeatModeChanged { .. }
        | FfiPlayerEvent::CurrentItemAdvanced { .. }
        | FfiPlayerEvent::PlaybackOrderChanged { .. }
        | FfiPlayerEvent::ActionAtItemEndChanged { .. }
        | FfiPlayerEvent::TrackAdded { .. }
        | FfiPlayerEvent::TrackLoadFailed { .. }
        | FfiPlayerEvent::NextTrackReady { .. }
        | FfiPlayerEvent::EngineStarted
        | FfiPlayerEvent::EngineStopped
        | FfiPlayerEvent::CrossfadeStarted { .. }
        | FfiPlayerEvent::CrossfadeSettingsChanged { .. }
        | FfiPlayerEvent::CrossfadeCompleted
        | FfiPlayerEvent::CrossfadeCancelled => {
            queue_equal(actual, expected);
        }
        FfiPlayerEvent::SynchronizationChanged { .. }
        | FfiPlayerEvent::SessionTempoChanged { .. }
        | FfiPlayerEvent::DjBpmDetected { .. }
        | FfiPlayerEvent::DjKeylockChanged { .. }
        | FfiPlayerEvent::DjStretchBackendChanged { .. }
        | FfiPlayerEvent::AssetCommitted { .. }
        | FfiPlayerEvent::AssetFailed { .. }
        | FfiPlayerEvent::AssetEvicted { .. } => {
            session_equal(actual, expected);
        }
    }
}

fn transport_equal(actual: &FfiPlayerEvent, expected: &FfiPlayerEvent) {
    match expected {
        FfiPlayerEvent::TimeChanged { seconds } => {
            let FfiPlayerEvent::TimeChanged {
                seconds: actual_seconds,
            } = actual
            else {
                panic!("expected TimeChanged, got {actual:?}");
            };
            assert_eq!(actual_seconds, seconds, "TimeChanged.seconds");
        }
        FfiPlayerEvent::DurationChanged { seconds } => {
            let FfiPlayerEvent::DurationChanged {
                seconds: actual_seconds,
            } = actual
            else {
                panic!("expected DurationChanged, got {actual:?}");
            };
            assert_eq!(actual_seconds, seconds, "DurationChanged.seconds");
        }
        FfiPlayerEvent::BufferedDurationChanged { seconds } => {
            let FfiPlayerEvent::BufferedDurationChanged {
                seconds: actual_seconds,
            } = actual
            else {
                panic!("expected BufferedDurationChanged, got {actual:?}");
            };
            assert_eq!(actual_seconds, seconds, "BufferedDurationChanged.seconds");
        }
        FfiPlayerEvent::RateChanged { rate } => {
            let FfiPlayerEvent::RateChanged { rate: actual_rate } = actual else {
                panic!("expected RateChanged, got {actual:?}");
            };
            assert_eq!(actual_rate, rate, "RateChanged.rate");
        }
        FfiPlayerEvent::VolumeChanged { volume } => {
            let FfiPlayerEvent::VolumeChanged {
                volume: actual_volume,
            } = actual
            else {
                panic!("expected VolumeChanged, got {actual:?}");
            };
            assert_eq!(actual_volume, volume, "VolumeChanged.volume");
        }
        FfiPlayerEvent::MuteChanged { muted } => {
            let FfiPlayerEvent::MuteChanged {
                muted: actual_muted,
            } = actual
            else {
                panic!("expected MuteChanged, got {actual:?}");
            };
            assert_eq!(actual_muted, muted, "MuteChanged.muted");
        }
        FfiPlayerEvent::CurrentItemChanged { item_id } => {
            let FfiPlayerEvent::CurrentItemChanged {
                item_id: actual_item_id,
            } = actual
            else {
                panic!("expected CurrentItemChanged, got {actual:?}");
            };
            assert_eq!(actual_item_id, item_id, "CurrentItemChanged.item_id");
        }
        FfiPlayerEvent::StatusChanged { status } => {
            let FfiPlayerEvent::StatusChanged {
                status: actual_status,
            } = actual
            else {
                panic!("expected StatusChanged, got {actual:?}");
            };
            assert_eq!(actual_status, status, "StatusChanged.status");
        }
        FfiPlayerEvent::TimeControlStatusChanged { status } => {
            let FfiPlayerEvent::TimeControlStatusChanged {
                status: actual_status,
            } = actual
            else {
                panic!("expected TimeControlStatusChanged, got {actual:?}");
            };
            assert_eq!(actual_status, status, "TimeControlStatusChanged.status");
        }
        FfiPlayerEvent::Error { error } => {
            let FfiPlayerEvent::Error {
                error: actual_error,
            } = actual
            else {
                panic!("expected Error, got {actual:?}");
            };
            assert_eq!(actual_error, error, "Error.error");
        }
        FfiPlayerEvent::MasterVolumeChanged { volume } => {
            let FfiPlayerEvent::MasterVolumeChanged {
                volume: actual_volume,
            } = actual
            else {
                panic!("expected MasterVolumeChanged, got {actual:?}");
            };
            assert_eq!(actual_volume, volume, "MasterVolumeChanged.volume");
        }
        FfiPlayerEvent::AudioRouteChanged { reason } => {
            let FfiPlayerEvent::AudioRouteChanged {
                reason: actual_reason,
            } = actual
            else {
                panic!("expected AudioRouteChanged, got {actual:?}");
            };
            assert_eq!(actual_reason, reason, "AudioRouteChanged.reason");
        }
        FfiPlayerEvent::ItemDidPlayToEnd => {
            assert!(matches!(actual, FfiPlayerEvent::ItemDidPlayToEnd))
        }
        FfiPlayerEvent::ItemDidFail { item_id, failure } => {
            let FfiPlayerEvent::ItemDidFail {
                item_id: actual_item_id,
                failure: actual_failure,
            } = actual
            else {
                panic!("expected ItemDidFail, got {actual:?}");
            };
            assert_eq!(actual_item_id, item_id, "ItemDidFail.item_id");
            assert_eq!(actual_failure, failure, "ItemDidFail.failure");
        }
        FfiPlayerEvent::TrackMetadataChanged { item_id } => {
            let FfiPlayerEvent::TrackMetadataChanged {
                item_id: actual_item_id,
            } = actual
            else {
                panic!("expected TrackMetadataChanged, got {actual:?}");
            };
            assert_eq!(actual_item_id, item_id, "TrackMetadataChanged.item_id");
        }
        _ => panic!("expected transport event, got {expected:?}"),
    }
}

fn queue_equal(actual: &FfiPlayerEvent, expected: &FfiPlayerEvent) {
    match expected {
        FfiPlayerEvent::TrackStatusChanged { item_id, status } => {
            let FfiPlayerEvent::TrackStatusChanged {
                item_id: actual_item_id,
                status: actual_status,
            } = actual
            else {
                panic!("expected TrackStatusChanged, got {actual:?}");
            };
            assert_eq!(actual_item_id, item_id, "TrackStatusChanged.item_id");
            assert_eq!(actual_status, status, "TrackStatusChanged.status");
        }
        FfiPlayerEvent::QueueEnded => assert!(matches!(actual, FfiPlayerEvent::QueueEnded)),
        FfiPlayerEvent::TrackRemoved { item_id } => {
            let FfiPlayerEvent::TrackRemoved {
                item_id: actual_item_id,
            } = actual
            else {
                panic!("expected TrackRemoved, got {actual:?}");
            };
            assert_eq!(actual_item_id, item_id, "TrackRemoved.item_id");
        }
        FfiPlayerEvent::RepeatModeChanged { mode } => {
            let FfiPlayerEvent::RepeatModeChanged { mode: actual_mode } = actual else {
                panic!("expected RepeatModeChanged, got {actual:?}");
            };
            assert_eq!(actual_mode, mode, "RepeatModeChanged.mode");
        }
        FfiPlayerEvent::CurrentItemAdvanced { item_id, reason } => {
            let FfiPlayerEvent::CurrentItemAdvanced {
                item_id: actual_item_id,
                reason: actual_reason,
            } = actual
            else {
                panic!("expected CurrentItemAdvanced, got {actual:?}");
            };
            assert_eq!(actual_item_id, item_id, "CurrentItemAdvanced.item_id");
            assert_eq!(actual_reason, reason, "CurrentItemAdvanced.reason");
        }
        FfiPlayerEvent::PlaybackOrderChanged { order } => {
            let FfiPlayerEvent::PlaybackOrderChanged {
                order: actual_order,
            } = actual
            else {
                panic!("expected PlaybackOrderChanged, got {actual:?}");
            };
            assert_eq!(actual_order, order, "PlaybackOrderChanged.order");
        }
        FfiPlayerEvent::ActionAtItemEndChanged { action } => {
            let FfiPlayerEvent::ActionAtItemEndChanged {
                action: actual_action,
            } = actual
            else {
                panic!("expected ActionAtItemEndChanged, got {actual:?}");
            };
            assert_eq!(actual_action, action, "ActionAtItemEndChanged.action");
        }
        FfiPlayerEvent::TrackAdded { item_id, index } => {
            let FfiPlayerEvent::TrackAdded {
                item_id: actual_item_id,
                index: actual_index,
            } = actual
            else {
                panic!("expected TrackAdded, got {actual:?}");
            };
            assert_eq!(actual_item_id, item_id, "TrackAdded.item_id");
            assert_eq!(actual_index, index, "TrackAdded.index");
        }
        FfiPlayerEvent::TrackLoadFailed {
            item_id,
            failure,
            auto_skipped,
        } => {
            let FfiPlayerEvent::TrackLoadFailed {
                item_id: actual_item_id,
                failure: actual_failure,
                auto_skipped: actual_auto_skipped,
            } = actual
            else {
                panic!("expected TrackLoadFailed, got {actual:?}");
            };
            assert_eq!(actual_item_id, item_id, "TrackLoadFailed.item_id");
            assert_eq!(actual_failure, failure, "TrackLoadFailed.failure");
            assert_eq!(
                actual_auto_skipped, auto_skipped,
                "TrackLoadFailed.auto_skipped"
            );
        }
        FfiPlayerEvent::NextTrackReady { item_id, index } => {
            let FfiPlayerEvent::NextTrackReady {
                item_id: actual_item_id,
                index: actual_index,
            } = actual
            else {
                panic!("expected NextTrackReady, got {actual:?}");
            };
            assert_eq!(actual_item_id, item_id, "NextTrackReady.item_id");
            assert_eq!(actual_index, index, "NextTrackReady.index");
        }
        FfiPlayerEvent::EngineStarted => assert!(matches!(actual, FfiPlayerEvent::EngineStarted)),
        FfiPlayerEvent::EngineStopped => assert!(matches!(actual, FfiPlayerEvent::EngineStopped)),
        FfiPlayerEvent::CrossfadeStarted { settings } => {
            let FfiPlayerEvent::CrossfadeStarted {
                settings: actual_settings,
            } = actual
            else {
                panic!("expected CrossfadeStarted, got {actual:?}");
            };
            assert_eq!(actual_settings, settings, "CrossfadeStarted.settings");
        }
        FfiPlayerEvent::CrossfadeSettingsChanged { settings } => {
            let FfiPlayerEvent::CrossfadeSettingsChanged {
                settings: actual_settings,
            } = actual
            else {
                panic!("expected CrossfadeSettingsChanged, got {actual:?}");
            };
            assert_eq!(
                actual_settings, settings,
                "CrossfadeSettingsChanged.settings"
            );
        }
        FfiPlayerEvent::CrossfadeCompleted => {
            assert!(matches!(actual, FfiPlayerEvent::CrossfadeCompleted))
        }
        FfiPlayerEvent::CrossfadeCancelled => {
            assert!(matches!(actual, FfiPlayerEvent::CrossfadeCancelled))
        }
        _ => panic!("expected queue event, got {expected:?}"),
    }
}

fn session_equal(actual: &FfiPlayerEvent, expected: &FfiPlayerEvent) {
    match expected {
        FfiPlayerEvent::SynchronizationChanged { state } => {
            let FfiPlayerEvent::SynchronizationChanged {
                state: actual_state,
            } = actual
            else {
                panic!("expected SynchronizationChanged, got {actual:?}");
            };
            assert_eq!(actual_state, state, "SynchronizationChanged.state");
        }
        FfiPlayerEvent::SessionTempoChanged { beats_per_minute } => {
            let FfiPlayerEvent::SessionTempoChanged {
                beats_per_minute: actual_beats_per_minute,
            } = actual
            else {
                panic!("expected SessionTempoChanged, got {actual:?}");
            };
            assert_eq!(
                actual_beats_per_minute, beats_per_minute,
                "SessionTempoChanged.beats_per_minute",
            );
        }
        FfiPlayerEvent::DjBpmDetected {
            slot,
            bpm,
            confidence,
            first_beat_offset_seconds,
        } => {
            let FfiPlayerEvent::DjBpmDetected {
                slot: actual_slot,
                bpm: actual_bpm,
                confidence: actual_confidence,
                first_beat_offset_seconds: actual_first_beat_offset_seconds,
            } = actual
            else {
                panic!("expected DjBpmDetected, got {actual:?}");
            };
            assert_eq!(actual_slot, slot, "DjBpmDetected.slot");
            assert_eq!(actual_bpm, bpm, "DjBpmDetected.bpm");
            assert_eq!(actual_confidence, confidence, "DjBpmDetected.confidence");
            assert_eq!(
                actual_first_beat_offset_seconds, first_beat_offset_seconds,
                "DjBpmDetected.first_beat_offset_seconds",
            );
        }
        FfiPlayerEvent::DjKeylockChanged { on } => {
            let FfiPlayerEvent::DjKeylockChanged { on: actual_on } = actual else {
                panic!("expected DjKeylockChanged, got {actual:?}");
            };
            assert_eq!(actual_on, on, "DjKeylockChanged.on");
        }
        FfiPlayerEvent::DjStretchBackendChanged { kind } => {
            let FfiPlayerEvent::DjStretchBackendChanged { kind: actual_kind } = actual else {
                panic!("expected DjStretchBackendChanged, got {actual:?}");
            };
            assert_eq!(actual_kind, kind, "DjStretchBackendChanged.kind");
        }
        FfiPlayerEvent::AssetCommitted {
            asset_root,
            rel_path,
            final_len,
        } => {
            let FfiPlayerEvent::AssetCommitted {
                asset_root: actual_asset_root,
                rel_path: actual_rel_path,
                final_len: actual_final_len,
            } = actual
            else {
                panic!("expected AssetCommitted, got {actual:?}");
            };
            assert_eq!(actual_asset_root, asset_root, "AssetCommitted.asset_root");
            assert_eq!(actual_rel_path, rel_path, "AssetCommitted.rel_path");
            assert_eq!(actual_final_len, final_len, "AssetCommitted.final_len");
        }
        FfiPlayerEvent::AssetFailed {
            asset_root,
            rel_path,
            reason,
        } => {
            let FfiPlayerEvent::AssetFailed {
                asset_root: actual_asset_root,
                rel_path: actual_rel_path,
                reason: actual_reason,
            } = actual
            else {
                panic!("expected AssetFailed, got {actual:?}");
            };
            assert_eq!(actual_asset_root, asset_root, "AssetFailed.asset_root");
            assert_eq!(actual_rel_path, rel_path, "AssetFailed.rel_path");
            assert_eq!(actual_reason, reason, "AssetFailed.reason");
        }
        FfiPlayerEvent::AssetEvicted { asset_root, reason } => {
            let FfiPlayerEvent::AssetEvicted {
                asset_root: actual_asset_root,
                reason: actual_reason,
            } = actual
            else {
                panic!("expected AssetEvicted, got {actual:?}");
            };
            assert_eq!(actual_asset_root, asset_root, "AssetEvicted.asset_root");
            assert_eq!(actual_reason, reason, "AssetEvicted.reason");
        }
        _ => panic!("expected session event, got {expected:?}"),
    }
}
