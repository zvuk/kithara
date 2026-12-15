#![forbid(unsafe_code)]

use std::{fs, path::Path};

use kithara_assets::{
    AssetResourceState, AssetStore, AssetsError, OfflinePinKey, OfflinePinRecord, OfflinePinState,
    StorageBackend, WriteSide,
};
use kithara_test_utils::{
    bufpool::{TestPools, pools},
    kithara, temp_dir,
};

use super::support::{LiteralLayout, literal_layouts, pending, resource, source};

fn open_store(
    root: &Path,
    max_assets: Option<usize>,
    max_bytes: Option<u64>,
    quota: Option<u64>,
) -> AssetStore<TestPools> {
    AssetStore::builder(pools())
        .backend(StorageBackend::Disk {
            root: root.to_path_buf(),
        })
        .layouts(literal_layouts())
        .maybe_max_assets(max_assets)
        .maybe_max_bytes(max_bytes)
        .maybe_offline_quota_bytes(quota)
        .build()
}

fn record(
    identity: &str,
    variant: Option<&str>,
    asset_root: &str,
    state: OfflinePinState,
    resources: &[&str],
) -> OfflinePinRecord {
    OfflinePinRecord {
        key: OfflinePinKey {
            source_identity: identity.to_string(),
            variant: variant.map(str::to_string),
        },
        asset_root: asset_root.to_string(),
        state,
        required_resources: resources.iter().map(|path| (*path).to_string()).collect(),
    }
}

fn layout_root(store: &AssetStore<TestPools>, name: &str) -> String {
    store
        .scope::<LiteralLayout>(&source(name))
        .expect("scope")
        .asset_root()
        .to_string()
}

fn write_bytes(store: &AssetStore<TestPools>, asset_root: &str, rel: &str, data: &[u8]) {
    let scope = store
        .scope::<LiteralLayout>(&source(asset_root))
        .expect("scope");
    let key = scope.key(&resource(rel)).unwrap();
    let writer = pending(store.acquire_resource(&key, None).unwrap());
    writer.write_at(0, data).unwrap();
    drop(writer.commit(Some(data.len() as u64)).unwrap());
}

fn file_exists(dir: &Path, asset_root: &str, rel: &str) -> bool {
    dir.join(asset_root).join(rel).is_file()
}

fn reserving(total: u64) -> OfflinePinState {
    OfflinePinState::Downloading {
        bytes: 0,
        total: Some(total),
    }
}

fn other_root_reservation() -> OfflinePinRecord {
    record("other", None, "other", reserving(5), &["other.bin"])
}

fn assert_quota_refused(store: &AssetStore<TestPools>, refused: OfflinePinRecord) {
    let key = refused.key.clone();
    let error = store.pin_offline(refused).unwrap_err();
    assert!(
        matches!(error, AssetsError::OfflineQuotaExceeded { quota: 10, .. }),
        "{error:?}"
    );
    assert!(store.offline_pin(&key).is_none());
}

#[kithara::test(timeout(Long))]
fn memory_backend_refuses_durable_offline_pins() {
    let store = AssetStore::builder(pools())
        .backend(StorageBackend::Memory)
        .build();
    let pinned = record(
        "track",
        None,
        "root",
        OfflinePinState::AvailableOffline { bytes: 4 },
        &["track.bin"],
    );

    let error = store.pin_offline(pinned.clone()).unwrap_err();
    assert!(
        matches!(error, AssetsError::UnsupportedBackend),
        "{error:?}"
    );
    assert!(matches!(
        store.update_offline(pinned.clone()).unwrap_err(),
        AssetsError::UnsupportedBackend
    ));
    assert!(matches!(
        store.unpin_offline(&pinned.key).unwrap_err(),
        AssetsError::UnsupportedBackend
    ));
    assert!(store.offline_pins().is_empty());
    assert!(store.offline_pin(&pinned.key).is_none());
    assert!(store.offline_manifest_error().is_none());
}

#[kithara::test(native, timeout(Long))]
fn offline_pin_survives_reopen_after_playback_leases_drop(
    temp_dir: kithara_test_utils::TestTempDir,
) {
    let dir = temp_dir.path();
    let saved = {
        let store = open_store(dir, None, None, None);
        let root = layout_root(&store, "track");
        write_bytes(&store, "track", "track.bin", b"data");
        let scope = store.scope::<LiteralLayout>(&source("track")).unwrap();
        let key = scope.key(&resource("track.bin")).unwrap();
        let reader = store.open_resource(&key, None).unwrap();
        let pinned = record(
            "https://cdn.example/track",
            Some("hq"),
            &root,
            OfflinePinState::AvailableOffline { bytes: 4 },
            &["track.bin"],
        );
        store.pin_offline(pinned.clone()).unwrap();
        drop(reader);
        assert_eq!(store.offline_pin(&pinned.key), Some(pinned.clone()));
        pinned
    };

    let reopened = open_store(dir, None, None, None);
    assert_eq!(reopened.offline_pin(&saved.key), Some(saved));
    assert!(reopened.offline_manifest_error().is_none());
}

#[kithara::test(native, timeout(Long))]
fn failed_offline_manifest_write_keeps_no_pin(temp_dir: kithara_test_utils::TestTempDir) {
    let dir = temp_dir.path();
    let store = open_store(dir, None, None, None);
    let blocker = dir.join("_index").join("offline_pins.bin");
    fs::create_dir_all(blocker.parent().unwrap()).unwrap();
    fs::create_dir(&blocker).unwrap();
    let pinned = record("track", None, "root", reserving(4), &["track.bin"]);

    let error = store.pin_offline(pinned.clone()).unwrap_err();

    assert!(matches!(error, AssetsError::Io(_)), "{error:?}");
    assert!(store.offline_pin(&pinned.key).is_none());
    assert!(store.offline_pins().is_empty());
    assert!(
        blocker.is_dir(),
        "a failed publish must not replace the path"
    );
}

#[kithara::test(native, timeout(Long))]
fn corrupt_offline_manifest_is_kept_and_reported(temp_dir: kithara_test_utils::TestTempDir) {
    let dir = temp_dir.path();
    let path = dir.join("_index").join("offline_pins.bin");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let garbage = b"not-an-offline-pin-manifest";
    fs::write(&path, garbage).unwrap();

    let store = open_store(dir, None, None, None);
    let pinned = record(
        "track",
        None,
        "root",
        OfflinePinState::Downloading {
            bytes: 1,
            total: None,
        },
        &["track.bin"],
    );

    assert!(store.offline_manifest_error().is_some());
    assert!(matches!(
        store.pin_offline(pinned).unwrap_err(),
        AssetsError::CorruptOfflineManifest { .. }
    ));
    assert_eq!(fs::read(&path).unwrap(), garbage);
}

#[kithara::test(native, timeout(Long))]
fn offline_pin_survives_streaming_cache_pressure(temp_dir: kithara_test_utils::TestTempDir) {
    let dir = temp_dir.path();
    let store = open_store(dir, Some(1), None, None);
    let root = layout_root(&store, "pinned");
    write_bytes(&store, "pinned", "track.bin", b"keep");
    store
        .pin_offline(record(
            "pinned",
            None,
            &root,
            OfflinePinState::AvailableOffline { bytes: 4 },
            &["track.bin"],
        ))
        .unwrap();

    for name in ["s0", "s1", "s2"] {
        write_bytes(&store, name, "track.bin", name.as_bytes());
    }

    assert!(file_exists(dir, &root, "track.bin"));
    assert!(!file_exists(dir, "s0", "track.bin"));
    assert!(file_exists(dir, "s2", "track.bin"));
}

#[kithara::test(native, timeout(Long))]
fn offline_bytes_do_not_consume_streaming_quota(temp_dir: kithara_test_utils::TestTempDir) {
    let dir = temp_dir.path();
    let store = open_store(dir, None, Some(10), None);
    let root = layout_root(&store, "pinned");
    write_bytes(&store, "pinned", "track.bin", &[7; 100]);
    store
        .pin_offline(record(
            "pinned",
            None,
            &root,
            OfflinePinState::AvailableOffline { bytes: 100 },
            &["track.bin"],
        ))
        .unwrap();
    write_bytes(&store, "small-a", "track.bin", b"aaaa");
    write_bytes(&store, "small-b", "track.bin", b"bbbb");

    assert!(file_exists(dir, &root, "track.bin"));
    assert!(
        file_exists(dir, "small-a", "track.bin"),
        "offline bytes must not evict a streaming asset that fits max_bytes"
    );
    assert!(file_exists(dir, "small-b", "track.bin"));
}

#[kithara::test(native, timeout(Long))]
fn offline_quota_refuses_overflow_and_unpin_releases_it(temp_dir: kithara_test_utils::TestTempDir) {
    let dir = temp_dir.path();
    let store = open_store(dir, None, None, Some(10));
    let first = record("first", None, "root-a", reserving(6), &["a.bin"]);
    let second = record("second", None, "root-b", reserving(6), &["b.bin"]);
    store.pin_offline(first.clone()).unwrap();

    let error = store.pin_offline(second.clone()).unwrap_err();
    assert!(
        matches!(
            error,
            AssetsError::OfflineQuotaExceeded {
                required: 6,
                available: 4,
                quota: 10,
            }
        ),
        "{error:?}"
    );
    assert_eq!(store.offline_pin(&first.key), Some(first.clone()));
    assert!(store.offline_pin(&second.key).is_none());

    store.unpin_offline(&first.key).unwrap();
    store.pin_offline(second.clone()).unwrap();
    assert!(store.offline_pin(&first.key).is_none());
    assert_eq!(store.offline_pin(&second.key), Some(second));
}

#[kithara::test(native, timeout(Long))]
fn update_offline_enforces_quota_as_bytes_grow(temp_dir: kithara_test_utils::TestTempDir) {
    let dir = temp_dir.path();
    let store = open_store(dir, None, None, Some(10));
    let growing = record(
        "track",
        None,
        "root",
        OfflinePinState::Downloading {
            bytes: 4,
            total: None,
        },
        &["track.bin"],
    );
    store.pin_offline(growing.clone()).unwrap();

    let mut admitted = growing.clone();
    admitted.state = OfflinePinState::Downloading {
        bytes: 9,
        total: None,
    };
    store.update_offline(admitted.clone()).unwrap();

    let mut overflow = admitted.clone();
    overflow.state = OfflinePinState::Downloading {
        bytes: 11,
        total: None,
    };
    let error = store.update_offline(overflow).unwrap_err();
    assert!(
        matches!(
            error,
            AssetsError::OfflineQuotaExceeded {
                required: 11,
                available: 10,
                quota: 10,
            }
        ),
        "{error:?}"
    );
    admitted.state = OfflinePinState::Downloading {
        bytes: 0,
        total: None,
    };
    assert_eq!(store.offline_pin(&growing.key), Some(admitted));
}

#[kithara::test(native, timeout(Long))]
#[case::unpin_first(true)]
#[case::unpin_second(false)]
fn variants_of_one_cached_root_charge_its_bytes_once(
    #[case] unpin_first: bool,
    temp_dir: kithara_test_utils::TestTempDir,
) {
    let dir = temp_dir.path();
    let store = open_store(dir, Some(1), None, Some(10));
    let root = layout_root(&store, "shared");
    write_bytes(&store, "shared", "track.bin", b"stored");
    let [first, second] = ["hq", "lq"].map(|variant| {
        record(
            "track",
            Some(variant),
            &root,
            OfflinePinState::AvailableOffline { bytes: 6 },
            &["track.bin"],
        )
    });
    store.pin_offline(first.clone()).unwrap();
    store.pin_offline(second.clone()).unwrap();
    assert_quota_refused(&store, other_root_reservation());

    let (unpinned, remaining) = if unpin_first {
        (first, second)
    } else {
        (second, first)
    };
    store.unpin_offline(&unpinned.key).unwrap();
    assert_eq!(store.offline_pin(&remaining.key), Some(remaining.clone()));
    for name in ["s0", "s1", "s2"] {
        write_bytes(&store, name, "track.bin", name.as_bytes());
    }
    assert!(file_exists(dir, &root, "track.bin"));
    assert!(!file_exists(dir, "s0", "track.bin"));
    assert_quota_refused(&store, other_root_reservation());

    store.unpin_offline(&remaining.key).unwrap();
    store.pin_offline(other_root_reservation()).unwrap();
}

#[kithara::test(native, timeout(Long))]
#[case::both_missing(false)]
#[case::first_stored(true)]
fn distinct_resources_of_one_root_keep_separate_reservations(
    #[case] first_stored: bool,
    temp_dir: kithara_test_utils::TestTempDir,
) {
    let store = open_store(temp_dir.path(), None, None, Some(10));
    let root = layout_root(&store, "shared");
    let first_state = if first_stored {
        write_bytes(&store, "shared", "hq.bin", b"stored");
        OfflinePinState::AvailableOffline { bytes: 6 }
    } else {
        reserving(6)
    };
    let first = record("track", Some("hq"), &root, first_state, &["hq.bin"]);
    store.pin_offline(first.clone()).unwrap();

    assert_quota_refused(
        &store,
        record("track", Some("lq"), &root, reserving(6), &["lq.bin"]),
    );
    assert_eq!(store.offline_pin(&first.key), Some(first));
}

#[kithara::test(native, timeout(Long))]
#[case::unpin_first(true)]
#[case::unpin_second(false)]
fn identical_missing_resources_share_one_reservation(
    #[case] unpin_first: bool,
    temp_dir: kithara_test_utils::TestTempDir,
) {
    let store = open_store(temp_dir.path(), None, None, Some(10));
    let root = layout_root(&store, "shared");
    let [mut first, second] = ["hq", "lq"]
        .map(|variant| record("track", Some(variant), &root, reserving(6), &["track.bin"]));
    store.pin_offline(first.clone()).unwrap();
    store.pin_offline(second.clone()).unwrap();
    first.state = reserving(9);
    store.update_offline(first.clone()).unwrap();
    assert_quota_refused(&store, other_root_reservation());

    let (unpinned, remaining) = if unpin_first {
        (first, second)
    } else {
        (second, first)
    };
    store.unpin_offline(&unpinned.key).unwrap();
    assert_eq!(store.offline_pin(&remaining.key), Some(remaining.clone()));
    assert_quota_refused(&store, other_root_reservation());

    store.unpin_offline(&remaining.key).unwrap();
    store.pin_offline(other_root_reservation()).unwrap();
}

#[kithara::test(native, timeout(Long))]
fn unpin_returns_unleased_root_to_eviction(temp_dir: kithara_test_utils::TestTempDir) {
    let dir = temp_dir.path();
    let store = open_store(dir, Some(1), None, None);
    let root = layout_root(&store, "pinned");
    write_bytes(&store, "pinned", "track.bin", b"keep");
    let pinned = record(
        "pinned",
        None,
        &root,
        OfflinePinState::AvailableOffline { bytes: 4 },
        &["track.bin"],
    );
    store.pin_offline(pinned.clone()).unwrap();
    store.unpin_offline(&pinned.key).unwrap();
    write_bytes(&store, "next", "track.bin", b"next");

    assert!(store.offline_pin(&pinned.key).is_none());
    assert!(!file_exists(dir, &root, "track.bin"));
    assert!(file_exists(dir, "next", "track.bin"));
}

#[kithara::test(native, timeout(Long))]
fn unpin_keeps_root_while_a_reader_lease_holds_it(temp_dir: kithara_test_utils::TestTempDir) {
    let dir = temp_dir.path();
    let store = open_store(dir, Some(1), None, None);
    let root = layout_root(&store, "pinned");
    write_bytes(&store, "pinned", "track.bin", b"keep");
    let scope = store.scope::<LiteralLayout>(&source("pinned")).unwrap();
    let key = scope.key(&resource("track.bin")).unwrap();
    let reader = store.open_resource(&key, None).unwrap();
    let pinned = record(
        "pinned",
        None,
        &root,
        OfflinePinState::AvailableOffline { bytes: 4 },
        &["track.bin"],
    );
    store.pin_offline(pinned.clone()).unwrap();
    store.unpin_offline(&pinned.key).unwrap();
    write_bytes(&store, "next", "track.bin", b"next");

    assert!(file_exists(dir, &root, "track.bin"));
    drop(reader);
    write_bytes(&store, "later", "track.bin", b"later");
    assert!(!file_exists(dir, &root, "track.bin"));
}

#[kithara::test(native, timeout(Long))]
fn startup_reconciles_downloading_to_committed_bytes(temp_dir: kithara_test_utils::TestTempDir) {
    let dir = temp_dir.path();
    let manifest = dir.join("_index").join("offline_pins.bin");
    let pinned = {
        let store = open_store(dir, None, None, None);
        let root = layout_root(&store, "track");
        write_bytes(&store, "track", "seg.bin", b"data");
        let pinned = record(
            "track",
            None,
            &root,
            OfflinePinState::Downloading {
                bytes: 100,
                total: Some(200),
            },
            &["seg.bin"],
        );
        store.pin_offline(pinned.clone()).unwrap();
        pinned
    };
    let before = fs::read(&manifest).unwrap();

    let store = open_store(dir, None, None, None);
    let restored = store.offline_pin(&pinned.key).unwrap();
    assert_eq!(
        restored.state,
        OfflinePinState::Downloading {
            bytes: 4,
            total: Some(200),
        }
    );
    assert_ne!(fs::read(&manifest).unwrap(), before);
}

#[kithara::test(native, timeout(Long))]
fn startup_downgrades_available_offline_when_payload_is_missing(
    temp_dir: kithara_test_utils::TestTempDir,
) {
    let dir = temp_dir.path();
    let manifest = dir.join("_index").join("offline_pins.bin");
    let pinned = {
        let store = open_store(dir, None, None, None);
        let root = layout_root(&store, "track");
        write_bytes(&store, "track", "track.bin", b"data");
        let pinned = record(
            "track",
            None,
            &root,
            OfflinePinState::AvailableOffline { bytes: 4 },
            &["track.bin"],
        );
        store.pin_offline(pinned.clone()).unwrap();
        drop(store);
        fs::remove_file(dir.join(&root).join("track.bin")).unwrap();
        pinned
    };
    let before = fs::read(&manifest).unwrap();

    let store = open_store(dir, None, None, None);
    let restored = store.offline_pin(&pinned.key).unwrap();
    assert_eq!(
        restored.state,
        OfflinePinState::Failed {
            reason: "missing committed payload on recovery".to_string(),
        }
    );
    assert_ne!(fs::read(&manifest).unwrap(), before);
}

#[kithara::test(native, timeout(Long))]
fn failed_download_keeps_its_stored_bytes_in_offline_quota(
    temp_dir: kithara_test_utils::TestTempDir,
) {
    let store = open_store(temp_dir.path(), None, None, Some(10));
    write_bytes(&store, "failed", "segment.bin", b"stored");
    let mut failed = record(
        "failed",
        None,
        "failed",
        OfflinePinState::Downloading {
            bytes: 6,
            total: None,
        },
        &["segment.bin"],
    );
    store.pin_offline(failed.clone()).unwrap();
    failed.state = OfflinePinState::Failed {
        reason: "interrupted".to_owned(),
    };
    store.update_offline(failed.clone()).unwrap();
    let next = record("next", None, "next", reserving(6), &["track.bin"]);
    assert!(matches!(
        store.pin_offline(next.clone()),
        Err(AssetsError::OfflineQuotaExceeded { available: 4, .. })
    ));
    store.unpin_offline(&failed.key).unwrap();
    store.pin_offline(next).unwrap();
}

#[kithara::test(native, timeout(Long))]
fn offline_pin_rejects_paths_outside_the_store(temp_dir: kithara_test_utils::TestTempDir) {
    let store = open_store(temp_dir.path(), None, None, None);
    let invalid = record(
        "outside",
        None,
        "../outside",
        OfflinePinState::AvailableOffline { bytes: 1 },
        &["track.bin"],
    );
    assert!(matches!(
        store.pin_offline(invalid),
        Err(AssetsError::InvalidKey)
    ));
    let invalid = record(
        "outside",
        None,
        "safe",
        OfflinePinState::AvailableOffline { bytes: 1 },
        &["../outside"],
    );
    assert!(matches!(
        store.pin_offline(invalid),
        Err(AssetsError::InvalidKey)
    ));
    assert!(store.offline_pins().is_empty());
}

#[kithara::test(native, timeout(Long))]
fn offline_reservation_sum_cannot_wrap_at_the_largest_quota(
    temp_dir: kithara_test_utils::TestTempDir,
) {
    let store = open_store(temp_dir.path(), None, None, Some(u64::MAX));
    store
        .pin_offline(record(
            "first",
            None,
            "first",
            reserving(u64::MAX),
            &["first.bin"],
        ))
        .unwrap();
    let error = store
        .pin_offline(record(
            "second",
            None,
            "second",
            reserving(1),
            &["second.bin"],
        ))
        .unwrap_err();
    assert!(matches!(
        error,
        AssetsError::OfflineQuotaExceeded {
            required: 1,
            available: 0,
            quota: u64::MAX
        }
    ));
}

/// Damage applied to a committed payload between a clean close and reopen.
#[derive(Clone, Copy)]
enum PayloadDamage {
    Truncated,
    Grown,
    Directory,
}

fn damage_payload(path: &Path, damage: PayloadDamage) {
    match damage {
        PayloadDamage::Truncated => {
            fs::OpenOptions::new()
                .write(true)
                .open(path)
                .unwrap()
                .set_len(1)
                .unwrap();
        }
        PayloadDamage::Grown => {
            let mut bytes = fs::read(path).unwrap();
            bytes.extend_from_slice(b"more");
            fs::write(path, bytes).unwrap();
        }
        PayloadDamage::Directory => {
            fs::remove_file(path).unwrap();
            fs::create_dir(path).unwrap();
        }
    }
}

#[kithara::test(native, timeout(Long))]
#[case::truncated(PayloadDamage::Truncated)]
#[case::grown(PayloadDamage::Grown)]
#[case::directory(PayloadDamage::Directory)]
fn reopened_pin_fails_when_committed_payload_no_longer_matches(
    #[case] damage: PayloadDamage,
    temp_dir: kithara_test_utils::TestTempDir,
) {
    let dir = temp_dir.path();
    let manifest = dir.join("_index").join("offline_pins.bin");
    let (pinned, payload) = {
        let store = open_store(dir, None, None, None);
        let root = layout_root(&store, "track");
        write_bytes(&store, "track", "track.bin", b"data");
        let pinned = record(
            "track",
            None,
            &root,
            OfflinePinState::AvailableOffline { bytes: 4 },
            &["track.bin"],
        );
        store.pin_offline(pinned.clone()).unwrap();
        let payload = dir.join(&root).join("track.bin");
        drop(store);
        (pinned, payload)
    };
    let before = fs::read(&manifest).unwrap();
    damage_payload(&payload, damage);

    let store = open_store(dir, None, None, None);
    let restored = store.offline_pin(&pinned.key).unwrap();
    assert_eq!(
        restored.state,
        OfflinePinState::Failed {
            reason: "missing committed payload on recovery".to_string(),
        }
    );
    let scope = store.scope::<LiteralLayout>(&source("track")).unwrap();
    let key = scope.key(&resource("track.bin")).unwrap();
    assert_eq!(store.final_len(&key), None);
    assert!(!store.contains_range(&key, 0..4));
    assert!(matches!(
        store.resource_state(&key).unwrap(),
        AssetResourceState::Missing
    ));
    assert!(store.open_resource(&key, None).is_err());
    assert!(store.offline_manifest_error().is_none());
    assert_ne!(fs::read(&manifest).unwrap(), before);
    assert!(payload.exists());
}

#[kithara::test(native, timeout(Long))]
fn zero_byte_offline_manifest_blocks_mutation_and_keeps_payload(
    temp_dir: kithara_test_utils::TestTempDir,
) {
    let dir = temp_dir.path();
    let manifest = dir.join("_index").join("offline_pins.bin");
    let root = {
        let store = open_store(dir, None, None, None);
        let root = layout_root(&store, "pinned");
        write_bytes(&store, "pinned", "track.bin", b"keep");
        drop(store);
        root
    };
    fs::write(&manifest, b"").unwrap();

    let store = open_store(dir, Some(1), None, None);
    assert!(store.offline_manifest_error().is_some());
    assert!(matches!(
        store
            .pin_offline(record(
                "pinned",
                None,
                &root,
                OfflinePinState::AvailableOffline { bytes: 4 },
                &["track.bin"],
            ))
            .unwrap_err(),
        AssetsError::CorruptOfflineManifest { .. }
    ));
    let other = store.scope::<LiteralLayout>(&source("other")).unwrap();
    let other_key = other.key(&resource("track.bin")).unwrap();
    let writer = pending(store.acquire_resource(&other_key, None).unwrap());
    assert!(writer.write_at(0, b"next").is_err());
    writer.abandon();
    assert!(file_exists(dir, &root, "track.bin"));
    let scope = store.scope::<LiteralLayout>(&source("pinned")).unwrap();
    assert!(matches!(
        scope.delete_asset().unwrap_err(),
        AssetsError::CorruptOfflineManifest { .. }
    ));
    assert!(file_exists(dir, &root, "track.bin"));
    assert!(fs::read(&manifest).unwrap().is_empty());
}

fn completion_store(root: &Path) -> AssetStore<TestPools> {
    let hub = kithara_assets::FlushHub::new(
        kithara_platform::CancelScope::new(None).token(),
        kithara_assets::FlushPolicy {
            debounce: kithara_platform::time::Duration::from_secs(3_600),
            force_every_n_ops: std::num::NonZeroUsize::MAX,
        },
    );
    AssetStore::builder(pools())
        .backend(StorageBackend::Disk {
            root: root.to_path_buf(),
        })
        .layouts(literal_layouts())
        .flush_hub(hub)
        .build()
}

fn publish_completion(
    store: &AssetStore<TestPools>,
    pin: OfflinePinRecord,
    update: bool,
) -> Result<(), AssetsError> {
    if update {
        store.update_offline(pin)
    } else {
        store.pin_offline(pin)
    }
}

#[kithara::test(native, timeout(Long))]
#[case::pin(false)]
#[case::update(true)]
fn offline_completion_requires_committed_payload_and_persists_availability(
    #[case] update: bool,
    temp_dir: kithara_test_utils::TestTempDir,
) {
    let dir = temp_dir.path();
    let store = completion_store(dir);
    let manifest = dir.join("_index/offline_pins.bin");
    assert!(!manifest.exists());
    let pinned = record(
        "track",
        None,
        "track",
        OfflinePinState::AvailableOffline { bytes: 4 },
        &["track.bin"],
    );
    if update {
        let mut downloading = pinned.clone();
        downloading.state = reserving(4);
        store.pin_offline(downloading).unwrap();
    }
    assert!(matches!(
        publish_completion(&store, pinned.clone(), update),
        Err(AssetsError::InvalidKey)
    ));
    let scope = store.scope::<LiteralLayout>(&source("track")).unwrap();
    let key = scope.key(&resource("track.bin")).unwrap();
    let writer = pending(store.acquire_resource(&key, None).unwrap());
    writer.write_at(0, b"data").unwrap();
    assert!(matches!(
        publish_completion(&store, pinned.clone(), update),
        Err(AssetsError::InvalidKey)
    ));
    assert!(!matches!(
        store.offline_pin(&pinned.key).map(|pin| pin.state),
        Some(OfflinePinState::AvailableOffline { .. })
    ));
    drop(writer.commit(Some(4)).unwrap());
    let availability = dir.join("_index/availability.bin");
    assert!(
        !availability.exists(),
        "background publication must be deferred"
    );
    let payload_path = dir.join("track/track.bin");
    let withheld = dir.join("track/withheld.bin");
    fs::rename(&payload_path, &withheld).unwrap();
    assert!(matches!(
        publish_completion(&store, pinned.clone(), update),
        Err(AssetsError::InvalidKey)
    ));
    fs::rename(&withheld, &payload_path).unwrap();
    let mut empty = pinned.clone();
    empty.required_resources.clear();
    assert!(matches!(
        publish_completion(&store, empty, update),
        Err(AssetsError::InvalidKey)
    ));
    publish_completion(&store, pinned.clone(), update).unwrap();
    let bytes = fs::read(&availability).unwrap();
    let archived = rkyv::access::<
        kithara_assets::index::schema::ArchivedAvailabilityFile,
        rkyv::rancor::Error,
    >(&bytes)
    .unwrap();
    let payload = archived
        .assets
        .get("track")
        .unwrap()
        .resources
        .get("track.bin")
        .unwrap();
    assert!(payload.is_committed);
    assert_eq!(
        payload.final_len.as_ref().map(|len| len.to_native()),
        Some(4)
    );
    assert_eq!(store.offline_pin(&pinned.key), Some(pinned.clone()));
    drop(scope);
    drop(store);
    assert_eq!(
        open_store(dir, None, None, None).offline_pin(&pinned.key),
        Some(pinned)
    );
}

#[kithara::test(native, timeout(Long))]
#[case::pin(false)]
#[case::update(true)]
fn offline_completion_fails_when_availability_cannot_be_checkpointed(
    #[case] update: bool,
    temp_dir: kithara_test_utils::TestTempDir,
) {
    let dir = temp_dir.path();
    let store = completion_store(dir);
    write_bytes(&store, "track", "track.bin", b"data");
    let pinned = record(
        "track",
        None,
        "track",
        OfflinePinState::AvailableOffline { bytes: 4 },
        &["track.bin"],
    );
    if update {
        let mut downloading = pinned.clone();
        downloading.state = reserving(4);
        store.pin_offline(downloading).unwrap();
    }
    let blocker = dir.join("_index/availability.bin");
    fs::create_dir_all(&blocker).unwrap();
    assert!(matches!(
        publish_completion(&store, pinned.clone(), update),
        Err(AssetsError::Io(_))
    ));
    assert!(!matches!(
        store.offline_pin(&pinned.key).map(|pin| pin.state),
        Some(OfflinePinState::AvailableOffline { .. })
    ));
    assert!(blocker.is_dir());
}

#[kithara::test(native, timeout(Long))]
#[case::removed(false)]
#[case::manifest_publish_failed(true)]
fn required_resource_removal_invalidates_only_dependent_pins(
    #[case] block_manifest: bool,
    temp_dir: kithara_test_utils::TestTempDir,
) {
    let dir = temp_dir.path();
    let store = completion_store(dir);
    write_bytes(&store, "track", "high.bin", b"high");
    write_bytes(&store, "track", "low.bin", b"low");
    let high = record(
        "track",
        Some("high"),
        "track",
        OfflinePinState::AvailableOffline { bytes: 4 },
        &["high.bin"],
    );
    let shared = record(
        "track",
        Some("shared"),
        "track",
        OfflinePinState::AvailableOffline { bytes: 4 },
        &["high.bin"],
    );
    let low = record(
        "track",
        Some("low"),
        "track",
        OfflinePinState::AvailableOffline { bytes: 3 },
        &["low.bin"],
    );
    for pin in [&high, &shared, &low] {
        store.pin_offline(pin.clone()).unwrap();
    }
    let manifest = dir.join("_index/offline_pins.bin");
    if block_manifest {
        fs::remove_file(&manifest).unwrap();
        fs::create_dir(&manifest).unwrap();
    }
    let scope = store.scope::<LiteralLayout>(&source("track")).unwrap();
    let key = scope.key(&resource("high.bin")).unwrap();
    let result = store.remove_resource(&key);
    if block_manifest {
        assert!(matches!(result, Err(AssetsError::Io(_))));
        assert_eq!(store.offline_pin(&high.key), Some(high));
        assert_eq!(store.offline_pin(&shared.key), Some(shared));
        assert!(file_exists(dir, "track", "high.bin"));
    } else {
        result.unwrap();
        for pin in [&high, &shared] {
            assert!(matches!(
                store.offline_pin(&pin.key).unwrap().state,
                OfflinePinState::Failed { .. }
            ));
        }
        assert!(!file_exists(dir, "track", "high.bin"));
        assert_eq!(store.final_len(&key), None);
    }
    assert_eq!(store.offline_pin(&low.key), Some(low));
    assert!(file_exists(dir, "track", "low.bin"));
}
