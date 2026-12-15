#![cfg(not(target_arch = "wasm32"))]

mod support;
#[path = "support/commit.rs"]
mod support_commit;
#[path = "support/hub.rs"]
mod support_hub;
#[path = "support/pending.rs"]
mod support_pending;

use kithara_assets::{AssetsError, FlushHub, FlushPolicy};
use kithara_platform::CancelToken;
use kithara_test_utils::kithara;
use support::{Test, resource, source};
use support_commit::write_commit;
use support_hub::disk_store_with_hub;
use support_pending::pending;
use tempfile::tempdir;

#[kithara::test(native, timeout(Long))]
fn shared_hub_flush_now_persists_every_store() {
    let dir = tempdir().unwrap();
    let hub = FlushHub::new(CancelToken::never(), FlushPolicy::default());

    let store_a = disk_store_with_hub(&dir.path().join("a"), hub.clone());
    let store_b = disk_store_with_hub(&dir.path().join("b"), hub.clone());

    let scope_a = store_a.scope::<Test>(&source("track-a")).unwrap();
    let scope_b = store_b.scope::<Test>(&source("track-b")).unwrap();
    let key_a = scope_a.key(&resource("payload.bin")).unwrap();
    let key_b = scope_b.key(&resource("payload.bin")).unwrap();
    write_commit(store_a.acquire_resource(&key_a, None).unwrap(), b"alpha");
    write_commit(store_b.acquire_resource(&key_b, None).unwrap(), b"bravo");

    let avail_a = dir.path().join("a/_index/availability.bin");
    let avail_b = dir.path().join("b/_index/availability.bin");

    // The shared flush worker may have already background-persisted availability
    // (non-durable) after the commits above — its presence here is timing-
    // dependent (see kithara-assets README). flush_now() is the explicit,
    // authoritative durable write asserted below for BOTH stores.
    hub.flush_now().expect("hub.flush_now must succeed");

    assert!(
        avail_a.metadata().is_ok_and(|m| m.len() > 0),
        "store A availability must land after shared flush_now"
    );
    assert!(
        avail_b.metadata().is_ok_and(|m| m.len() > 0),
        "store B availability must land after shared flush_now"
    );
}

#[kithara::test(native, timeout(Long))]
fn shared_hub_checkpoint_covers_a_live_pending_writer_pin() {
    let dir = tempdir().unwrap();
    let hub = FlushHub::new(CancelToken::never(), FlushPolicy::default());

    let _store_a = disk_store_with_hub(&dir.path().join("a"), hub.clone());
    let store_b = disk_store_with_hub(&dir.path().join("b"), hub.clone());
    let scope_b = store_b.scope::<Test>(&source("track-b")).unwrap();
    let key_b = scope_b.key(&resource("payload.bin")).unwrap();
    let writer = pending(store_b.acquire_resource(&key_b, None).unwrap());

    hub.flush_now().expect("hub.flush_now must succeed");

    let bytes = std::fs::read(dir.path().join("b/_index/pins.bin")).unwrap();
    let archived = rkyv::access::<
        kithara_assets::index::schema::ArchivedPinsIndexFile,
        rkyv::rancor::Error,
    >(&bytes)
    .unwrap();
    let expected_root = scope_b.asset_root().to_string();
    assert!(
        archived
            .pinned
            .iter()
            .any(|(root, pinned)| root.as_str() == expected_root.as_str() && *pinned),
        "checkpoint must publish the pin while its writer is still alive"
    );
    drop(writer);
}

#[kithara::test(native, timeout(Long))]
fn an_unwritable_index_dir_fails_the_pin_it_cannot_persist() {
    let dir = tempdir().unwrap();
    std::fs::write(dir.path().join("_index"), b"not a directory").unwrap();
    let hub = FlushHub::new(CancelToken::never(), FlushPolicy::default());
    let store = disk_store_with_hub(dir.path(), hub);
    let scope = store.scope::<Test>(&source("track")).unwrap();
    let key = scope.key(&resource("payload.bin")).unwrap();

    let Err(error) = store.acquire_resource(&key, None) else {
        panic!("a writer whose durable pin cannot reach disk must not be admitted");
    };
    assert!(matches!(error, AssetsError::Io(_)), "got {error:?}");
}
