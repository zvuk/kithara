#![forbid(unsafe_code)]

#[cfg(not(target_arch = "wasm32"))]
use std::{fs, io::ErrorKind, path::Path};

#[cfg(not(target_arch = "wasm32"))]
use crate::resource::AssetResourceState;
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

/// Map `fs::metadata` for `path` into an [`AssetResourceState`].
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn resource_state_from_metadata(path: &Path) -> AssetsResult<AssetResourceState> {
    match fs::metadata(path) {
        Ok(metadata) => Ok(AssetResourceState::Committed {
            final_len: Some(metadata.len()),
        }),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(AssetResourceState::Missing),
        Err(error) => Err(error.into()),
    }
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

    #[cfg(not(target_arch = "wasm32"))]
    #[kithara::test]
    fn resource_state_from_metadata_maps_missing_and_committed() {
        use std::fs;

        let dir = tempfile::tempdir().expect("tempdir for cleanup metadata test");
        let missing = dir.path().join("gone.bin");
        assert_eq!(
            resource_state_from_metadata(&missing).expect("missing metadata query should succeed"),
            AssetResourceState::Missing
        );

        let present = dir.path().join("present.bin");
        fs::write(&present, b"abcd").expect("write test fixture file");
        assert_eq!(
            resource_state_from_metadata(&present).expect("present metadata query should succeed"),
            AssetResourceState::Committed { final_len: Some(4) }
        );
    }
}
