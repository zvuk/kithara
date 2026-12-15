#![forbid(unsafe_code)]

use std::{
    future::Future,
    pin::pin,
    sync::atomic::{AtomicU64, AtomicUsize, Ordering},
    task::{Context, Wake, Waker},
};

mod support;

use kithara_assets::{
    AcquisitionResult, AssetReader, AssetResourceState, AssetStore, AssetWriter, ReadSide,
    ResourceKey, ResourceLease, StorageBackend, WriteSide, WriterEpoch, WriterHandle,
    WriterOutcome, mock::xor_processor,
};
use kithara_platform::sync::Arc;
use kithara_storage::StorageError;
use kithara_test_utils::{bufpool::TestPools, kithara};
use support::{Test, resource, source};
use tempfile::{TempDir, tempdir};

const ROOT: &str = "partial-prefix";

type Store = AssetStore<TestPools>;
type Attached = (
    AssetReader<TestPools>,
    ResourceLease<TestPools>,
    Option<WriterHandle<TestPools>>,
);

struct WakeCount(AtomicUsize);

impl WakeCount {
    fn count(&self) -> usize {
        self.0.load(Ordering::SeqCst)
    }
}

impl Wake for WakeCount {
    fn wake(self: Arc<Self>) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

fn counting_waker() -> (Arc<WakeCount>, Waker) {
    let count = Arc::new(WakeCount(AtomicUsize::new(0)));
    let waker = Waker::from(Arc::clone(&count));
    (count, waker)
}

fn make_store(disk: bool) -> (Store, Option<TempDir>) {
    let dir = disk.then(|| tempdir().expect("create temp dir"));
    let backend = dir
        .as_ref()
        .map_or(StorageBackend::Memory, |dir| StorageBackend::Disk {
            root: (dir.path()).into(),
        });
    let store = AssetStore::builder(support::pools())
        .backend(backend)
        .build();
    (store, dir)
}

fn pending<W: WriteSide>(acq: AcquisitionResult<W, W::Reader>) -> W {
    let AcquisitionResult::Pending(writer) = acq else {
        panic!("expected a Pending writer");
    };
    writer
}

fn resource_key(store: &Store, name: &str) -> ResourceKey {
    store
        .scope::<Test>(&source(ROOT))
        .expect("open asset scope")
        .key(&resource(name))
        .expect("resource key")
}

fn acquire_pending(store: &Store, key: &ResourceKey) -> AssetWriter<TestPools> {
    pending(
        store
            .acquire_resource(key, None)
            .expect("acquire pending writer"),
    )
}

fn attach(store: &Store, key: &ResourceKey) -> Attached {
    let AcquisitionResult::Pending(attachment) = store
        .attach_pending_resource(key, Arc::new(AtomicU64::new(0)), None)
        .expect("attach pending resource")
    else {
        panic!("pending resource attach must be Pending");
    };
    attachment.into()
}

fn assert_read<R: ReadSide>(reader: &R, at: u64, expected: &[u8], what: &str) {
    let mut buf = vec![0u8; expected.len()];
    let read = reader.read_at(at, &mut buf).expect(what);
    assert_eq!(read, expected.len(), "{what}");
    assert_eq!(buf.as_slice(), expected, "{what}");
}

fn assert_not_readable<R: ReadSide>(reader: &R, len: usize, what: &str) {
    let mut buf = vec![0u8; len];
    let error = reader.read_at(0, &mut buf).expect_err(what);
    assert!(
        matches!(error, StorageError::NotReadable),
        "{what}: {error}"
    );
}

fn assert_only_range(store: &Store, key: &ResourceKey, start: u64, end: u64) {
    let actual: Vec<_> = store
        .available_ranges(key)
        .iter()
        .map(|range| (range.start, range.end))
        .collect();
    assert_eq!(actual, [(start, end)]);
}

fn assert_state(store: &Store, key: &ResourceKey, expected: &AssetResourceState) {
    assert_eq!(
        &store.resource_state(key).expect("resource state"),
        expected
    );
}

fn assert_left(outcome: &WriterOutcome<()>) {
    assert!(
        matches!(outcome, WriterOutcome::Current(())),
        "leave must run on the current writer epoch"
    );
}

fn write_current(epoch: &WriterEpoch<TestPools>, offset: u64, data: &[u8]) {
    epoch
        .write_at(offset, data, None)
        .current()
        .expect("writer epoch is current")
        .expect("epoch write");
}

fn commit_current(epoch: &WriterEpoch<TestPools>, final_len: u64) {
    epoch
        .commit(Some(final_len))
        .current()
        .expect("writer epoch is current")
        .expect("epoch commit");
}

#[kithara::test(native, timeout(Long))]
#[case::memory(false)]
#[case::disk(true)]
fn abandoned_writer_drops_uncommitted_bytes(#[case] disk: bool) {
    let (store, _dir) = make_store(disk);
    let key = resource_key(&store, "segments/abandoned.bin");
    let writer = acquire_pending(&store, &key);
    writer
        .write_at(0, b"prefix-payload")
        .expect("write uncommitted prefix");
    assert!(store.contains_range(&key, 0..14));

    writer.abandon();

    assert!(!store.contains_range(&key, 0..14));
    assert!(store.available_ranges(&key).is_empty());
    assert_eq!(store.final_len(&key), None);
}

#[kithara::test(native, timeout(Long))]
#[case::memory(false)]
#[case::disk(true)]
fn leave_preserves_prefix_and_successor_continues_from_written_offset(#[case] disk: bool) {
    let (store, _dir) = make_store(disk);
    let key = resource_key(&store, "segments/prefix.bin");
    let writer1 = acquire_pending(&store, &key);
    writer1
        .write_at(0, b"0123456789abcdef")
        .expect("write prefix");
    writer1.leave(16);

    assert!(store.contains_range(&key, 0..16));
    assert_only_range(&store, &key, 0, 16);
    assert_eq!(store.final_len(&key), None);
    assert_state(&store, &key, &AssetResourceState::Active);

    let writer2 = acquire_pending(&store, &key);
    assert_eq!(writer2.reader().next_gap(0, 32), Some(16..32));
    assert_read(
        &writer2.reader(),
        0,
        b"0123456789abcdef",
        "successor reads the left prefix",
    );
    writer2
        .write_at(16, b"GHIJKLMNOPQRSTUV")
        .expect("write continuation");
    let committed = writer2.commit(Some(32)).expect("commit full resource");
    assert_read(
        &committed,
        0,
        b"0123456789abcdefGHIJKLMNOPQRSTUV",
        "read committed resource",
    );
    assert_eq!(store.final_len(&key), Some(32));
}

#[kithara::test(native, timeout(Long))]
#[case::memory(false)]
#[case::disk(true)]
fn leave_clamps_uncommitted_availability_to_written_offset(#[case] disk: bool) {
    let (store, _dir) = make_store(disk);
    let key = resource_key(&store, "segments/clamped.bin");
    let writer = acquire_pending(&store, &key);
    writer.write_at(0, b"0123456789abcdef").expect("write head");
    writer.write_at(24, b"tailgap!").expect("write tail");
    writer.leave(10);

    assert!(store.contains_range(&key, 0..10));
    assert!(!store.contains_range(&key, 10..16));
    assert!(!store.contains_range(&key, 24..32));

    let key2 = resource_key(&store, "segments/empty-leave.bin");
    let writer = acquire_pending(&store, &key2);
    writer
        .write_at(0, b"01234567")
        .expect("write prefix to clear");
    writer.leave(0);

    assert!(store.available_ranges(&key2).is_empty());
    assert_state(&store, &key2, &AssetResourceState::Active);
}

#[kithara::test(native, timeout(Long))]
#[case::memory(false)]
#[case::disk(true)]
fn leave_wakes_joined_reader_waiting_for_writer_release(#[case] disk: bool) {
    let (store, _dir) = make_store(disk);
    let key = resource_key(&store, "segments/wake.bin");
    let writer1 = acquire_pending(&store, &key);
    let AcquisitionResult::Joined(joined) =
        store.acquire_resource(&key, None).expect("second acquire")
    else {
        panic!("second acquire must join the live writer");
    };
    let mut released = pin!(joined.writer_released());
    let mut cx = Context::from_waker(Waker::noop());
    assert!(
        released.as_mut().poll(&mut cx).is_pending(),
        "joined reader waits while the writer is held"
    );

    writer1.write_at(0, b"hello").expect("write prefix");
    writer1.leave(5);

    assert!(
        released.as_mut().poll(&mut cx).is_ready(),
        "leave wakes the joined reader"
    );
    assert!(store.contains_range(&key, 0..5));
    assert_read(
        &joined,
        0,
        b"hello",
        "the joined reader keeps reading the prefix",
    );

    let writer2 = acquire_pending(&store, &key);
    assert_read(
        &writer2.reader(),
        0,
        b"hello",
        "successor reads the left prefix",
    );
    writer2.write_at(5, b"world").expect("write continuation");
    let committed = writer2.commit(Some(10)).expect("commit continuation");
    assert_read(&committed, 0, b"helloworld", "read committed continuation");
}

#[kithara::test(native, timeout(Long))]
#[case::memory(false)]
#[case::disk(true)]
fn processed_writer_leave_hides_uncommitted_ciphertext_from_readers(#[case] disk: bool) {
    let (store, _dir) = make_store(disk);
    let key = resource_key(&store, "segments/cipher.bin");
    let processor = xor_processor(0x5a, None);
    let writer1 = pending(
        store
            .acquire_resource_with_ctx(&key, None, Some(Arc::clone(&processor)))
            .expect("acquire processed writer"),
    );
    writer1
        .write_at(0, b"secret-ciphertext")
        .expect("write ciphertext");
    let reader1 = writer1.reader();
    writer1.leave(17);

    assert_not_readable(&reader1, 17, "left ciphertext stays unreadable");
    assert_only_range(&store, &key, 0, 17);

    let writer2 = pending(
        store
            .acquire_resource_with_ctx(&key, None, Some(processor))
            .expect("successor acquire"),
    );
    assert_eq!(writer2.reader().next_gap(0, 31), Some(17..31));
    writer2
        .write_at(17, b"+then-its-tail")
        .expect("write ciphertext continuation");
    let committed = writer2.commit(Some(31)).expect("commit processed resource");
    let expected: Vec<u8> = b"secret-ciphertext+then-its-tail"
        .iter()
        .map(|byte| byte ^ 0x5a)
        .collect();
    assert_read(
        &committed,
        0,
        &expected,
        "one commit processes the left prefix and its continuation",
    );
    assert_not_readable(
        &reader1,
        17,
        "the reader minted before leave stays unreadable",
    );
}

#[kithara::test(native, timeout(Long))]
#[case::memory(false)]
#[case::disk(true)]
fn pending_resource_leave_retains_prefix_across_last_lease_detach_and_successor_resumes(
    #[case] disk: bool,
) {
    let (store, _dir) = make_store(disk);
    let key = resource_key(&store, "segments/prefetch.bin");
    let (r1, lease1, writer1) = attach(&store, &key);
    let w1 = writer1.expect("prefetch owns the writer");
    write_current(&w1.epoch(), 0, b"prefetched");
    assert_left(&w1.epoch().leave(10));
    assert!(!w1.is_current(), "leave releases the writer epoch");
    drop(w1);
    drop(r1);
    drop(lease1);

    assert!(store.contains_range(&key, 0..10));
    assert_only_range(&store, &key, 0, 10);
    assert_state(&store, &key, &AssetResourceState::Active);

    let (r2, _lease2, writer2) = attach(&store, &key);
    let w2 = writer2.expect("successor owns the writer");
    assert_read(&r2, 0, b"prefetched", "successor reads the left prefix");
    assert_eq!(r2.next_gap(0, 20), Some(10..20));
    write_current(&w2.epoch(), 10, b"0123456789");
    commit_current(&w2.epoch(), 20);
    assert_read(
        &r2,
        0,
        b"prefetched0123456789",
        "successor reads the full resource",
    );
    assert_eq!(store.final_len(&key), Some(20));
}

#[kithara::test(native, timeout(Long))]
#[case::memory(false)]
#[case::disk(true)]
fn pending_resource_leave_wakes_attached_follower_to_take_writer(#[case] disk: bool) {
    let (store, _dir) = make_store(disk);
    let key = resource_key(&store, "segments/handoff.bin");
    let (r1, lease1, writer1) = attach(&store, &key);
    let w1 = writer1.expect("prefetch owns the writer");
    let (r2, lease2, follower) = attach(&store, &key);
    assert!(follower.is_none(), "follower attaches without the writer");
    let (wakes, waker) = counting_waker();
    lease2.register_peer_waker(&waker);

    write_current(&w1.epoch(), 0, b"part1");
    assert_left(&w1.epoch().leave(5));

    assert_eq!(wakes.count(), 1, "leave wakes the attached follower");
    assert!(
        w1.epoch().write_at(5, b"stale", None).current().is_none(),
        "left epoch must reject writes"
    );
    let w2 = lease2
        .try_take_writer()
        .expect("follower takes the writer after leave");
    drop(w1);
    drop(r1);
    drop(lease1);

    write_current(&w2.epoch(), 5, b"part2");
    commit_current(&w2.epoch(), 10);
    assert_read(
        &r2,
        0,
        b"part1part2",
        "follower reads the handed-off resource",
    );
}

#[kithara::test(native, timeout(Long))]
#[case::memory(false)]
#[case::disk(true)]
fn pending_resource_follower_taking_the_left_writer_owns_the_sessions_end(#[case] disk: bool) {
    let (store, _dir) = make_store(disk);
    let key = resource_key(&store, "segments/taken-over.bin");
    let (r1, lease1, writer1) = attach(&store, &key);
    let w1 = writer1.expect("prefetch owns the writer");
    let (r2, lease2, follower) = attach(&store, &key);
    assert!(follower.is_none(), "follower attaches without the writer");
    write_current(&w1.epoch(), 0, b"prefetch");
    assert_left(&w1.epoch().leave(7));
    drop(w1);
    drop(r1);
    drop(lease1);
    assert!(store.contains_range(&key, 0..7));

    let w2 = lease2
        .try_take_writer()
        .expect("follower takes the left writer");
    drop(w2);
    drop(r2);
    drop(lease2);

    assert!(!store.contains_range(&key, 0..7));
    assert_state(&store, &key, &AssetResourceState::Missing);
}

#[kithara::test(native, timeout(Long))]
#[case::memory(false)]
#[case::disk(true)]
fn pending_resource_drop_without_leave_still_removes_uncommitted_bytes(#[case] disk: bool) {
    let (store, _dir) = make_store(disk);
    let key = resource_key(&store, "segments/ephemeral.bin");
    let (r1, lease1, writer1) = attach(&store, &key);
    let w1 = writer1.expect("prefetch owns the writer");
    write_current(&w1.epoch(), 0, b"ephemeral");
    drop(w1);
    drop(r1);
    drop(lease1);

    assert!(!store.contains_range(&key, 0..9));
    assert!(store.available_ranges(&key).is_empty());
    assert_state(&store, &key, &AssetResourceState::Missing);
}
