#![forbid(unsafe_code)]

use crate::{
    error::AssetsResult,
    index::{AvailabilityIndex, LruIndex, PinDurability, PinsIndex},
};

/// Clear availability, durable pins, and LRU entries for one asset root.
pub(crate) fn clear_asset_indexes(
    availability: &AvailabilityIndex,
    pins: &PinsIndex,
    lru: &LruIndex,
    asset_root: &str,
) -> AssetsResult<()> {
    availability.clear_root(asset_root);
    let pins_result = pins.remove(asset_root, PinDurability::Durable).map(|_| ());
    let lru_result = lru.remove(asset_root);
    pins_result.and(lru_result)
}

#[cfg(test)]
mod tests {
    use kithara_test_utils::kithara;

    use super::*;
    use crate::{
        index::{AvailabilityIndex, LruIndex, PinDurability, PinsIndex},
        layout::ResourceKey,
    };

    #[kithara::test]
    fn clear_asset_indexes_removes_root_from_all_indexes() {
        let availability = AvailabilityIndex::new();
        let key = ResourceKey::relative("asset", "track.bin");
        availability.record_commit(&key, 4);

        let pins = PinsIndex::ephemeral();
        pins.add("asset", PinDurability::Durable)
            .expect("pin addition should succeed");
        let lru = LruIndex::ephemeral();
        lru.touch("asset", Some(4))
            .expect("lru touch should succeed");

        clear_asset_indexes(&availability, &pins, &lru, "asset")
            .expect("clearing asset indexes should succeed");

        assert!(!availability.contains_range(&key, 0..4));
        assert!(!pins.snapshot().contains("asset"));
        assert_eq!(lru.total_bytes_best_effort(), 0);
    }
}
