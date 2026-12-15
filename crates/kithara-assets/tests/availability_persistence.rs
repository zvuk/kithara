//! Phase P-4 integration tests for availability persistence.

#![cfg(not(target_arch = "wasm32"))]

mod support;
#[path = "support/commit.rs"]
mod support_commit;
#[path = "support/disk.rs"]
mod support_disk;
#[path = "support/hub.rs"]
mod support_hub;
#[path = "support/memory.rs"]
mod support_memory;
#[path = "support/pending.rs"]
mod support_pending;

use std::{fs, num::NonZeroUsize, path::Path};

use kithara_assets::{AssetStore, FlushHub, FlushPolicy, ResourceKey, WriteSide};
use kithara_platform::{
    CancelToken, thread,
    time::{Duration, Instant},
};
use kithara_test_utils::{bufpool::TestPools, kithara};
use support::{Test, resource, source};
use support_commit::write_commit;
use support_disk::disk_store;
use support_hub::disk_store_with_hub;
use support_memory::memory_store;
use support_pending::pending;
use tempfile::tempdir;

/// Block until the snapshot at `path` names `key_name`. Resource keys are
/// archived as plain UTF-8, so their presence in the file is what proves the
/// flush worker wrote the committed resource out.
fn wait_for_snapshot_naming(path: &Path, key_name: &str) {
    let deadline = Instant::now() + Duration::from_secs(2);
    let needle = key_name.as_bytes();
    loop {
        if fs::read(path).is_ok_and(|bytes| bytes.windows(needle.len()).any(|w| w == needle)) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "availability worker never wrote a snapshot naming {key_name} at {}",
            path.display()
        );
        thread::yield_now();
    }
}

/// Rebuild a store on `root` until its hydrated availability index has dropped
/// `key`, then hand that store back. A snapshot that still carries the resource
/// wins over the on-disk scan, so this only clears once the deletion is durable.
fn wait_for_persisted_deletion(root: &Path, key: &ResourceKey) -> AssetStore<TestPools> {
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let reopened = disk_store(root);
        if reopened.final_len(key).is_none() {
            return reopened;
        }
        assert!(
            Instant::now() < deadline,
            "availability worker never persisted the deletion under {}",
            root.display()
        );
        thread::yield_now();
    }
}

#[kithara::test(native, timeout(Long))]
fn disk_checkpoint_persists_committed_resource_across_rebuild() {
    let dir = tempdir().unwrap();
    let root = "p4-persist";

    {
        let store = disk_store(dir.path());
        let scope = store.scope::<Test>(&source(root)).unwrap();
        let key = scope.key(&resource("segments/0001.bin")).unwrap();
        write_commit(
            scope.store().acquire_resource(&key, None).unwrap(),
            b"hello world",
        );
        store.checkpoint().unwrap();
    }

    let store = disk_store(dir.path());
    let scope = store.scope::<Test>(&source(root)).unwrap();
    let key = scope.key(&resource("segments/0001.bin")).unwrap();

    assert_eq!(scope.store().final_len(&key), Some(11));
    assert!(scope.store().contains_range(&key, 0..11));

    let ranges = scope.store().available_ranges(&key);
    let pairs: Vec<_> = ranges.iter().map(|r| (r.start, r.end)).collect();
    assert_eq!(pairs, vec![(0, 11)]);
}

/// How a test drops the committed resource.
enum Deletion {
    Resource,
    Asset,
}

#[kithara::test(native, timeout(Long))]
#[case::remove_resource(Deletion::Resource)]
#[case::delete_asset(Deletion::Asset)]
fn a_deletion_persists_in_availability_across_rebuild(#[case] deletion: Deletion) {
    let dir = tempdir().unwrap();
    let root = "deletion-persist";
    let key_name = "master.m3u8";

    {
        let store = disk_store(dir.path());
        let scope = store.scope::<Test>(&source(root)).unwrap();
        let key = scope.key(&resource(key_name)).unwrap();
        write_commit(
            scope.store().acquire_resource(&key, None).unwrap(),
            b"poisoned",
        );
        store.checkpoint().unwrap();
    }

    {
        let store = disk_store(dir.path());
        let scope = store.scope::<Test>(&source(root)).unwrap();
        let key = scope.key(&resource(key_name)).unwrap();
        assert!(store.contains_range(&key, 0..8));
        match deletion {
            Deletion::Resource => store.remove_resource(&key).unwrap(),
            Deletion::Asset => scope.delete_asset().unwrap(),
        }
        assert!(!store.contains_range(&key, 0..8));
        store.checkpoint().unwrap();
    }

    let reopened = disk_store(dir.path());
    let scope = reopened.scope::<Test>(&source(root)).unwrap();
    let key = scope.key(&resource(key_name)).unwrap();
    assert!(!reopened.contains_range(&key, 0..8));
}

#[kithara::test(native, timeout(Long))]
fn worker_persists_resource_deletion_without_checkpoint() {
    let dir = tempdir().unwrap();
    let root = "worker-delete-persist";
    let key_name = "empty.m3u8";
    let hub = FlushHub::new(
        CancelToken::never(),
        FlushPolicy {
            debounce: Duration::ZERO,
            force_every_n_ops: NonZeroUsize::MIN,
        },
    );
    let store = disk_store_with_hub(dir.path(), hub);
    let scope = store.scope::<Test>(&source(root)).unwrap();
    let key = scope.key(&resource(key_name)).unwrap();
    let resource_path = dir
        .path()
        .join(scope.asset_root())
        .join(key.rel_path().expect("relative test key"));
    let writer = pending(store.acquire_resource(&key, None).unwrap());
    drop(writer.commit(Some(0)).unwrap());

    let availability_path = dir.path().join("_index/availability.bin");
    assert!(resource_path.is_file());

    // The worker flushes asynchronously, so the snapshot on disk goes through
    // several revisions and a single "the bytes changed" rendezvous can land on
    // one that predates the deletion. Pin both ends of the property instead:
    // the resource must reach the snapshot, and it must then leave it.
    wait_for_snapshot_naming(&availability_path, key_name);

    store.remove_resource(&key).unwrap();
    assert!(!resource_path.exists());

    let reopened = wait_for_persisted_deletion(dir.path(), &key);
    assert_eq!(reopened.final_len(&key), None);
    assert!(reopened.available_ranges(&key).is_empty());
}

#[kithara::test(native, timeout(Long))]
fn disk_checkpoint_drops_partial_writes_when_writer_abandons_without_commit() {
    let dir = tempdir().unwrap();
    let root = "p4-partial";

    {
        let store = disk_store(dir.path());
        let scope = store.scope::<Test>(&source(root)).unwrap();
        let key = scope.key(&resource("segments/partial.bin")).unwrap();
        let res = pending(scope.store().acquire_resource(&key, None).unwrap());
        res.write_at(0, b"aaa").unwrap();
        res.write_at(10, b"bbb").unwrap();
        drop(res);
        store.checkpoint().unwrap();
    }

    let store = disk_store(dir.path());
    let scope = store.scope::<Test>(&source(root)).unwrap();
    let key = scope.key(&resource("segments/partial.bin")).unwrap();

    let ranges = scope.store().available_ranges(&key);
    let pairs: Vec<_> = ranges.iter().map(|r| (r.start, r.end)).collect();
    assert!(
        pairs.is_empty(),
        "writer abandoned without commit must leave availability empty, got {pairs:?}"
    );
    assert!(!scope.store().contains_range(&key, 0..3));
    assert!(!scope.store().contains_range(&key, 10..13));
    assert_eq!(scope.store().final_len(&key), None);
}

#[kithara::test(native, timeout(Long))]
fn disk_checkpoint_without_prior_writes_is_noop() {
    let dir = tempdir().unwrap();
    let root = "p4-empty";
    let store = disk_store(dir.path());

    store.checkpoint().unwrap();

    let store2 = disk_store(dir.path());
    let scope2 = store2.scope::<Test>(&source(root)).unwrap();
    let key = scope2.key(&resource("ghost.bin")).unwrap();

    assert!(scope2.store().available_ranges(&key).is_empty());
    assert_eq!(scope2.store().final_len(&key), None);
}

#[kithara::test(timeout(Long))]
fn mem_checkpoint_is_noop_and_aggregate_is_ephemeral() {
    let root = "p4-mem";

    {
        let store = memory_store();
        let scope = store.scope::<Test>(&source(root)).unwrap();
        let key = scope.key(&resource("segments/mem.bin")).unwrap();
        write_commit(scope.store().acquire_resource(&key, None).unwrap(), b"abcd");
        store.checkpoint().unwrap();
    }

    let store = memory_store();
    let scope = store.scope::<Test>(&source(root)).unwrap();
    let key = scope.key(&resource("segments/mem.bin")).unwrap();
    assert!(scope.store().available_ranges(&key).is_empty());
    assert_eq!(scope.store().final_len(&key), None);
}

#[kithara::test(native, timeout(Long))]
fn disk_checkpoint_is_idempotent() {
    let dir = tempdir().unwrap();
    let root = "p4-idem";

    let store = disk_store(dir.path());
    let scope = store.scope::<Test>(&source(root)).unwrap();
    let key = scope.key(&resource("segments/idempotent.bin")).unwrap();
    write_commit(
        scope.store().acquire_resource(&key, None).unwrap(),
        b"hello",
    );

    store.checkpoint().unwrap();
    store.checkpoint().unwrap();
    store.checkpoint().unwrap();

    let store2 = disk_store(dir.path());
    let scope2 = store2.scope::<Test>(&source(root)).unwrap();
    assert_eq!(scope2.store().final_len(&key), Some(5));
}
