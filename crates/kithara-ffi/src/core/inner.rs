use kithara::{
    abr::{AbrHandle, AbrMode},
    events::TrackId,
    platform::sync::Arc,
    queue::RepeatMode,
};

use crate::{
    item::AudioPlayerItem,
    types::{FfiAbrMode, FfiError, FfiRepeatMode, peak_bitrate_cap},
};

/// Apply ABR mode on the current handle, ignoring absence and logging refusal.
pub(crate) fn apply_abr_mode(handle: Option<AbrHandle>, mode: FfiAbrMode) {
    let Some(handle) = handle else {
        return;
    };
    if let Err(err) = handle.set_mode(AbrMode::from(mode)) {
        tracing::warn!(?err, "set_abr_mode rejected by ABR state");
    }
}

/// Push the tighter non-zero peak bitrate ceiling onto the current ABR handle.
pub(crate) fn apply_peak_bitrate(handle: Option<AbrHandle>, wifi_bps: f64, cellular_bps: f64) {
    if let Some(handle) = handle {
        handle.set_max_bandwidth_bps(peak_bitrate_cap(wifi_bps, cellular_bps));
    }
}

/// Saturating `usize` to `u32` count for FFI surfaces; logs and returns 0 on overflow.
pub(crate) fn checked_u32_count(len: usize, label: &str) -> u32 {
    u32::try_from(len).unwrap_or_else(|_| {
        tracing::error!(count = len, label, "BUG: {label} exceeds u32::MAX");
        0
    })
}

/// Map queue track order onto retained caller items, dropping unknown ids.
pub(crate) fn collect_ordered_items(
    track_ids: impl IntoIterator<Item = TrackId>,
    lookup: impl FnMut(TrackId) -> Option<Arc<AudioPlayerItem>>,
) -> Vec<Arc<AudioPlayerItem>> {
    track_ids.into_iter().filter_map(lookup).collect()
}

/// Track id for `item` and optional predecessor used by insert commands.
pub(crate) fn insert_track_ids(
    item: &AudioPlayerItem,
    after: Option<&AudioPlayerItem>,
) -> (TrackId, Option<TrackId>) {
    (item.track_id(), after.map(AudioPlayerItem::track_id))
}

/// Convert an FFI repeat mode into the queue owner mode.
pub(crate) fn parse_repeat_mode(mode: FfiRepeatMode) -> Result<RepeatMode, FfiError> {
    RepeatMode::try_from(mode).map_err(|rejected| FfiError::InvalidArgument {
        reason: format!("repeat mode {rejected:?} is not supported"),
    })
}

#[cfg(test)]
mod tests {
    use kithara_test_utils::kithara;

    use super::{
        Arc, RepeatMode, checked_u32_count, collect_ordered_items, insert_track_ids,
        parse_repeat_mode,
    };
    use crate::{
        item::AudioPlayerItem,
        types::{FfiError, FfiItemConfig, FfiRepeatMode},
    };

    #[kithara::test]
    fn checked_u32_count_passes_through_fitting_lengths() {
        assert_eq!(checked_u32_count(0, "queue length"), 0);
        assert_eq!(checked_u32_count(17, "EQ band count"), 17);
        assert_eq!(
            checked_u32_count(u32::MAX as usize, "queue length"),
            u32::MAX
        );
    }

    #[kithara::test]
    fn checked_u32_count_returns_zero_when_length_exceeds_u32() {
        let overflow = (u32::MAX as usize).saturating_add(1);
        if overflow > u32::MAX as usize {
            assert_eq!(checked_u32_count(overflow, "queue length"), 0);
        }
    }

    #[kithara::test]
    fn collect_ordered_items_keeps_queue_order_and_skips_missing() {
        let first = AudioPlayerItem::new(FfiItemConfig::for_test("https://example.test/a.mp3"));
        let second = AudioPlayerItem::new(FfiItemConfig::for_test("https://example.test/b.mp3"));
        let missing = AudioPlayerItem::new(FfiItemConfig::for_test("https://example.test/c.mp3"));
        let ordered = collect_ordered_items(
            [first.track_id(), missing.track_id(), second.track_id()],
            |id| {
                if id == first.track_id() {
                    Some(Arc::clone(&first))
                } else if id == second.track_id() {
                    Some(Arc::clone(&second))
                } else {
                    None
                }
            },
        );
        assert_eq!(ordered.len(), 2);
        assert!(Arc::ptr_eq(&ordered[0], &first));
        assert!(Arc::ptr_eq(&ordered[1], &second));
    }

    #[kithara::test]
    fn insert_track_ids_extracts_item_and_optional_predecessor() {
        let item = AudioPlayerItem::new(FfiItemConfig::for_test("https://example.test/item.mp3"));
        let after = AudioPlayerItem::new(FfiItemConfig::for_test("https://example.test/after.mp3"));
        assert_eq!(insert_track_ids(&item, None), (item.track_id(), None));
        assert_eq!(
            insert_track_ids(&item, Some(&after)),
            (item.track_id(), Some(after.track_id()))
        );
    }

    #[kithara::test]
    fn parse_repeat_mode_accepts_supported_modes() {
        assert_eq!(
            parse_repeat_mode(FfiRepeatMode::Off).expect("off mode"),
            RepeatMode::Off
        );
        assert_eq!(
            parse_repeat_mode(FfiRepeatMode::One).expect("one mode"),
            RepeatMode::One
        );
        assert_eq!(
            parse_repeat_mode(FfiRepeatMode::All).expect("all mode"),
            RepeatMode::All
        );
    }

    #[kithara::test]
    fn parse_repeat_mode_rejects_unknown() {
        let error = parse_repeat_mode(FfiRepeatMode::Unknown).expect_err("unknown");
        assert!(matches!(
            error,
            FfiError::InvalidArgument { reason }
                if reason == "repeat mode Unknown is not supported"
        ));
    }
}
