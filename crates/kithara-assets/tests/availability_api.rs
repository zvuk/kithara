//! Phase P-2 smoke tests for `AssetStore::{contains_range,
//! available_ranges, final_len}`.

mod support;
#[path = "support/commit.rs"]
mod support_commit;
#[path = "support/disk.rs"]
mod support_disk;
#[path = "support/memory.rs"]
mod support_memory;
#[path = "support/pending.rs"]
mod support_pending;

use kithara_assets::{ReadSide, WriteSide};
use kithara_test_utils::{bufpool::pools, kithara};
use support::{Test, resource, source};
use support_commit::write_commit;
use support_disk::disk_store;
use support_memory::memory_store;
use support_pending::pending;
use tempfile::tempdir;

const ROOT: &str = "availability-p2";

#[kithara::test(native, timeout(Long))]
fn disk_store_empty_aggregate_returns_empty() {
    let dir = tempdir().unwrap();
    let store = disk_store(dir.path());
    let scope = store.scope::<Test>(&source(ROOT)).unwrap();

    let key = scope.key(&resource("segments/0001.bin")).unwrap();
    assert!(scope.store().available_ranges(&key).is_empty());
    assert!(!scope.store().contains_range(&key, 0..1));
    assert!(
        scope.store().contains_range(&key, 0..0),
        "empty range is vacuous"
    );
    assert_eq!(scope.store().final_len(&key), None);
}

#[kithara::test(timeout(Long))]
fn mem_store_empty_aggregate_returns_empty() {
    let store = memory_store();
    let scope = store.scope::<Test>(&source(ROOT)).unwrap();

    let key = scope.key(&resource("segments/0001.bin")).unwrap();
    assert!(scope.store().available_ranges(&key).is_empty());
    assert!(!scope.store().contains_range(&key, 0..100));
    assert_eq!(scope.store().final_len(&key), None);
}

#[kithara::test(timeout(Long))]
fn unknown_length_read_clears_the_destination() {
    let pools = pools();
    let store = memory_store();
    let scope = store.scope::<Test>(&source(ROOT)).unwrap();
    let key = scope.key(&resource("segments/unknown.bin")).unwrap();
    let writer = pending(scope.store().acquire_resource(&key, None).unwrap());
    let reader = writer.commit(None).unwrap();
    assert_eq!(reader.len(), None, "fixture must have no committed length");

    let mut buffer = pools.get_with_len::<u8>(5).unwrap();
    buffer.copy_from_slice(b"stale");

    assert_eq!(reader.read_into(&mut buffer).unwrap(), 0);
    assert!(buffer.is_empty());
}

#[kithara::test(native, timeout(Long))]
fn disk_store_slow_path_finds_committed_file() {
    let dir = tempdir().unwrap();
    let store = disk_store(dir.path());
    let scope = store.scope::<Test>(&source(ROOT)).unwrap();

    let key = scope.key(&resource("segments/0001.bin")).unwrap();
    write_commit(
        scope.store().acquire_resource(&key, None).unwrap(),
        b"hello world",
    );

    assert_eq!(scope.store().final_len(&key), Some(11));
    assert!(scope.store().contains_range(&key, 0..11));
    assert!(scope.store().contains_range(&key, 0..5));
    assert!(!scope.store().contains_range(&key, 0..12));

    let ranges = scope.store().available_ranges(&key);
    let pairs: Vec<_> = ranges.iter().map(|r| (r.start, r.end)).collect();
    assert_eq!(pairs, vec![(0, 11)]);
}

#[kithara::test(native, timeout(Long))]
fn remove_resource_clears_aggregate_remove_call() {
    let dir = tempdir().unwrap();
    let store = disk_store(dir.path());
    let scope = store.scope::<Test>(&source(ROOT)).unwrap();

    let key = scope.key(&resource("segments/0001.bin")).unwrap();
    write_commit(scope.store().acquire_resource(&key, None).unwrap(), b"data");

    scope.store().remove_resource(&key).unwrap();
    assert_eq!(scope.store().final_len(&key), None);
    assert!(!scope.store().contains_range(&key, 0..4));
}
