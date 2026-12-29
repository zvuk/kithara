use crate::types::{
    FfiActionAtItemEnd, FfiAdvanceReason, FfiCrossfadeCurve, FfiEvictReason, FfiPlaybackOrder,
    FfiRepeatMode, FfiRouteChangeReason, FfiStretchBackendKind, FfiSyncStatus,
};

macro_rules! str_enum {
    (
        $ty:ty,
        decode $decode:ident,
        encode $encode:ident,
        fallback $fallback:ident => $fallback_lit:literal,
        { $($lit:literal => $variant:ident),+ $(,)? }
    ) => {
        pub(crate) fn $decode(value: Option<String>) -> $ty {
            match value.as_deref() {
                $(Some($lit) => <$ty>::$variant,)+
                _ => <$ty>::$fallback,
            }
        }

        pub(super) fn $encode(value: $ty) -> &'static str {
            match value {
                $(<$ty>::$variant => $lit,)+
                <$ty>::$fallback => $fallback_lit,
            }
        }
    };
}

str_enum!(FfiActionAtItemEnd, decode decode_action_at_item_end, encode action_at_item_end_str, fallback Unknown => "Unknown", {
    "Advance" => Advance,
    "Pause" => Pause,
    "None" => None,
});

str_enum!(FfiAdvanceReason, decode decode_advance_reason, encode advance_reason_str, fallback Unknown => "Unknown", {
    "InitialLoad" => InitialLoad,
    "NaturalEof" => NaturalEof,
    "CrossfadePreArm" => CrossfadePreArm,
    "UserSelect" => UserSelect,
    "UserNext" => UserNext,
    "UserPrev" => UserPrev,
    "TrackFailed" => TrackFailed,
    "RemovedCurrent" => RemovedCurrent,
    "Repeat" => Repeat,
    "Cancelled" => Cancelled,
});

str_enum!(FfiCrossfadeCurve, decode decode_crossfade_curve, encode crossfade_curve_str, fallback Unknown => "Unknown", {
    "Linear" => Linear,
    "EqualPower" => EqualPower,
});

str_enum!(FfiEvictReason, decode decode_evict_reason, encode evict_reason_str, fallback Unknown => "Unknown", {
    "QuotaBytes" => QuotaBytes,
    "QuotaAssets" => QuotaAssets,
    "Displaced" => Displaced,
});

str_enum!(FfiPlaybackOrder, decode decode_playback_order, encode playback_order_str, fallback Unknown => "Unknown", {
    "Sequential" => Sequential,
    "Shuffle" => Shuffle,
});

str_enum!(FfiRepeatMode, decode decode_repeat_mode, encode repeat_mode_str, fallback Unknown => "Unknown", {
    "Off" => Off,
    "One" => One,
    "All" => All,
});

str_enum!(FfiRouteChangeReason, decode decode_route_change_reason, encode route_change_reason_str, fallback Unknown => "Unknown", {
    "NewDeviceAvailable" => NewDeviceAvailable,
    "OldDeviceUnavailable" => OldDeviceUnavailable,
    "CategoryChange" => CategoryChange,
    "Override" => Override,
    "WakeFromSleep" => WakeFromSleep,
    "NoSuitableRouteForCategory" => NoSuitableRouteForCategory,
    "RouteConfigurationChange" => RouteConfigurationChange,
});

str_enum!(FfiStretchBackendKind, decode decode_stretch_backend_kind, encode stretch_backend_kind_str, fallback Unknown => "Unknown", {
    "Signalsmith" => Signalsmith,
    "Bungee" => Bungee,
});

str_enum!(FfiSyncStatus, decode decode_sync_status, encode sync_status_str, fallback Off => "Off", {
    "On" => On,
    "WaitingForGrid" => WaitingForGrid,
    "Preparing" => Preparing,
    "Scheduled" => Scheduled,
    "Unsyncable" => Unsyncable,
    "Correcting" => Correcting,
});
