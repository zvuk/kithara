use kithara_assets::{
    AssetStore, AssetsError, OfflinePinKey, OfflinePinRecord, OfflinePinState, ReadSide,
    ResourceKey, StorageBackend, WriteSide,
};
use kithara_storage::StorageError;
use kithara_test_utils::{
    TestTempDir,
    bufpool::{TestPools, pools},
    kithara, temp_dir,
};

use super::support::{LiteralLayout, literal_layouts, pending, resource, source};

fn store(directory: &TestTempDir) -> AssetStore<TestPools> {
    AssetStore::builder(pools())
        .backend(StorageBackend::Disk {
            root: directory.path().to_path_buf(),
        })
        .layouts(literal_layouts())
        .max_assets(1)
        .max_bytes(1)
        .offline_quota_bytes(10)
        .build()
}

fn key(store: &AssetStore<TestPools>, path: &str) -> ResourceKey {
    store
        .scope::<LiteralLayout>(&source("variants"))
        .unwrap()
        .key(&resource(path))
        .unwrap()
}

fn pin_high(store: &AssetStore<TestPools>) -> OfflinePinKey {
    let high = key(store, "high.bin");
    let writer = pending(store.acquire_resource(&high, None).unwrap());
    writer.write_at(0, b"pinned").unwrap();
    drop(writer.commit(Some(6)).unwrap());
    store.checkpoint().unwrap();
    let pin = OfflinePinRecord {
        key: OfflinePinKey {
            source_identity: "track".to_owned(),
            variant: Some("high".to_owned()),
        },
        asset_root: high.asset_root().unwrap().to_owned(),
        state: OfflinePinState::AvailableOffline { bytes: 6 },
        required_resources: vec![high.rel_path().unwrap().to_owned()],
    };
    store.pin_offline(pin.clone()).unwrap();
    pin.key
}

fn quota_error(error: &StorageError) -> bool {
    matches!(error, StorageError::Io(error) if matches!(
        error.get_ref().and_then(|error| error.downcast_ref::<AssetsError>()),
        Some(AssetsError::OfflineQuotaExceeded { .. })
    ))
}

#[kithara::test(native, timeout(Long))]
#[case::direct(false)]
#[case::raw(true)]
fn streaming_variant_cannot_overgrow_pinned_root(#[case] raw: bool, temp_dir: TestTempDir) {
    let store = store(&temp_dir);
    let pin = pin_high(&store);
    let low = key(&store, "low.bin");
    let writer = pending(store.acquire_resource(&low, None).unwrap());
    writer.write_at(0, b"fits").unwrap();
    let error = if raw {
        writer.raw_write_handle().write_at(4, b"!").unwrap_err()
    } else {
        writer.write_at(4, b"!").unwrap_err()
    };
    assert!(quota_error(&error), "{error:?}");
    assert!(!store.contains_range(&low, 4..5));
    let reader = writer.commit(Some(4)).unwrap();
    let writer = reader.reactivate().unwrap();
    assert!(quota_error(&writer.write_at(4, b"!").unwrap_err()));
    drop(writer.commit(Some(4)).unwrap());
    assert!(matches!(
        store.offline_pin(&pin).unwrap().state,
        OfflinePinState::AvailableOffline { bytes: 6 }
    ));
    assert_eq!(store.final_len(&key(&store, "high.bin")), Some(6));
    assert_eq!(store.final_len(&low), Some(4));
}

#[kithara::test(native, timeout(Long))]
fn a_raw_handle_acquired_before_pinning_still_obeys_offline_quota(temp_dir: TestTempDir) {
    let store = store(&temp_dir);
    let low = key(&store, "low.bin");
    let writer = pending(store.acquire_resource(&low, None).unwrap());
    let raw = writer.raw_write_handle();
    raw.write_at(0, b"fits").unwrap();
    let pin = pin_high(&store);
    assert!(quota_error(&raw.write_at(4, b"!").unwrap_err()));
    assert!(!store.contains_range(&low, 4..5));
    assert!(store.offline_pin(&pin).is_some());
    drop(raw);
    drop(writer.commit(Some(4)).unwrap());
}

#[kithara::test(native, timeout(Long))]
#[case::oversized(Some(5))]
#[case::unknown(None)]
fn commit_cannot_bypass_protected_root_admission(
    #[case] final_len: Option<u64>,
    temp_dir: TestTempDir,
) {
    let store = store(&temp_dir);
    let pin = pin_high(&store);
    let low = key(&store, "low.bin");
    let writer = pending(store.acquire_resource(&low, None).unwrap());
    writer.write_at(0, b"x").unwrap();
    assert!(writer.commit(final_len).is_err());
    assert!(store.offline_pin(&pin).is_some());
    assert_eq!(store.final_len(&key(&store, "high.bin")), Some(6));
    assert_eq!(store.final_len(&low), None);
}
