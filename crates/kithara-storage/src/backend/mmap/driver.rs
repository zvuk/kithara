#![forbid(unsafe_code)]

use std::{fs, path::PathBuf};

use arc_swap::ArcSwapOption;
use kithara_config::Config;
use kithara_platform::{
    CancelToken,
    sync::{Arc, Mutex, Retired},
};
use mmap_io::MemoryMappedFile;
use rangemap::RangeSet;

use crate::{
    Active, FileLease, Resource, StorageError, StorageResult,
    backend::{
        resource::ResourceWriter,
        traits::{AvailabilityObserver, Driver, DriverState},
    },
    resource::OpenMode,
};

/// Options for opening a [`MmapResource`].
#[derive(Debug, Clone, Config)]
#[config(builder(start_fn = for_path), fields(value))]
#[non_exhaustive]
pub struct MmapOptions {
    /// Path to the backing file.
    #[config(builder(start_fn))]
    pub path: PathBuf,
    /// Open mode controlling read/write behavior for existing files.
    #[config(builder(default))]
    pub mode: OpenMode,
    /// Multiplier applied to the current mapping length when a write runs
    /// past its end. The mapping grows to the larger of the write's end and
    /// `len * growth_factor`. A factor of 1 grows to exactly what each
    /// write needs and re-maps on every one. The default doubles, which keeps
    /// the number of re-maps logarithmic in the final size.
    #[config(builder(default = 2))]
    pub growth_factor: u64,
    /// Size a new file is created at. Ignored for existing files. The default
    /// is one page-aligned block. That size is enough that a small resource is
    /// written without a single re-map. It is small enough that a resource
    /// that turns out to be empty costs one sparse block.
    #[config(builder(default = 64 * 1024))]
    pub initial_len: u64,
}

/// The origin of a writable backing file's lock ownership.
#[derive(Clone, Copy)]
pub(super) enum BackingClaim {
    /// No containing owner holds an operating-system file lock.
    Local,
    /// A containing owner keeps its exclusive operating-system file lock.
    Leased,
}

/// Mmap state machine.
///
/// - `Active`: read-write mmap, used during streaming/writing.
/// - `Pending`: owns the unmapped file, staging path, and known length
///   until mapping or commit succeeds.
/// - `Committed`: read-only mmap, after commit (no writes allowed).
/// - `Empty`: zero-length committed resource (no mmap needed).
pub(super) enum MmapState {
    Active(MemoryMappedFile, Option<tempfile::TempPath>, BackingClaim),
    Pending {
        file: fs::File,
        temp: Option<tempfile::TempPath>,
        len: u64,
        claim: BackingClaim,
    },
    Committed(Arc<MemoryMappedFile>),
    Empty,
}

impl MmapState {
    pub(super) fn as_readable(&self) -> Option<&MemoryMappedFile> {
        match self {
            Self::Active(m, _, _) => Some(m),
            Self::Committed(m) => Some(m.as_ref()),
            Self::Empty | Self::Pending { .. } => None,
        }
    }

    pub(super) fn len(&self) -> u64 {
        match self {
            Self::Active(m, _, _) => m.len(),
            Self::Committed(m) => m.len(),
            Self::Pending { len, .. } => *len,
            Self::Empty => 0,
        }
    }
}

/// Mmap-backed storage driver.
#[derive(derive_more::Debug)]
pub struct MmapDriver {
    /// Immutable committed snapshot for the lock-free read fast path.
    #[debug("{:?}", self.committed.load().is_some())]
    pub(super) committed: ArcSwapOption<MemoryMappedFile>,
    #[debug(skip)]
    pub(super) retired: Mutex<Retired<MemoryMappedFile>>,
    #[debug(skip)]
    pub(super) mmap: Mutex<MmapState>,
    pub(super) config: MmapOptions,
}

impl Driver for MmapDriver {
    type Options = MmapOptions;

    fn open(opts: MmapOptions) -> StorageResult<(Self, DriverState)> {
        let mode = opts.mode;
        let (mmap_state, init) = if super::io::backing_len(&opts.path)? > 0 {
            let mmap_state = if mode == OpenMode::ReadWrite {
                let file = fs::File::options()
                    .read(true)
                    .write(true)
                    .open(&opts.path)?;
                MmapState::Active(
                    super::io::map_writable(&file, &opts.path)?,
                    None,
                    BackingClaim::Local,
                )
            } else {
                let map = super::io::map_committed(&fs::File::open(&opts.path)?, &opts.path)?;
                MmapState::Committed(Arc::new(map))
            };
            let len = mmap_state.len();
            let mut available = RangeSet::new();
            available.insert(0..len);
            let init = DriverState {
                available,
                is_committed: true,
                final_len: Some(len),
            };
            (mmap_state, init)
        } else if mode == OpenMode::ReadOnly {
            (
                MmapState::Empty,
                DriverState {
                    available: RangeSet::new(),
                    is_committed: true,
                    final_len: Some(0),
                },
            )
        } else {
            if let Some(parent) = opts.path.parent() {
                fs::create_dir_all(parent)?;
            }
            let size = opts.initial_len;
            let mmap_state = if size == 0 {
                MmapState::Empty
            } else {
                let mmap = super::io::create_backing(&opts.path, size)?;
                MmapState::Active(mmap, None, BackingClaim::Local)
            };
            (mmap_state, DriverState::default())
        };
        Ok(Self::from_state(opts, mmap_state, init))
    }
}

impl MmapDriver {
    fn from_state(
        opts: MmapOptions,
        mmap_state: MmapState,
        init: DriverState,
    ) -> (Self, DriverState) {
        let snapshot = match &mmap_state {
            MmapState::Committed(map) => Some(Arc::clone(map)),
            _ => None,
        };
        let driver = Self {
            config: opts,
            committed: ArcSwapOption::from(snapshot),
            retired: Mutex::default(),
            mmap: Mutex::new(mmap_state),
        };
        (driver, init)
    }

    fn open_leased(opts: MmapOptions, lease: FileLease<'_>) -> StorageResult<(Self, DriverState)> {
        if opts.path.as_path() != lease.path() {
            return Err(StorageError::Failed("mmap lease path mismatch".to_owned()));
        }
        if lease.is_fresh() {
            Self::open_fresh(opts, lease)
        } else {
            Self::open_published(opts, &lease)
        }
    }

    fn open_published(
        opts: MmapOptions,
        lease: &FileLease<'_>,
    ) -> StorageResult<(Self, DriverState)> {
        if opts.mode != OpenMode::ReadOnly {
            return Err(StorageError::Failed(
                "published mmap lease requires read-only mode".to_owned(),
            ));
        }
        let state = if lease.file().metadata()?.len() == 0 {
            MmapState::Empty
        } else {
            MmapState::Committed(Arc::new(super::io::map_published(
                lease.file(),
                lease.path(),
            )?))
        };
        let len = state.len();
        let mut available = RangeSet::new();
        if len > 0 {
            available.insert(0..len);
        }
        Ok(Self::from_state(
            opts,
            state,
            DriverState {
                available,
                is_committed: true,
                final_len: Some(len),
            },
        ))
    }

    fn open_fresh(opts: MmapOptions, lease: FileLease<'_>) -> StorageResult<(Self, DriverState)> {
        if opts.mode == OpenMode::ReadOnly {
            return Err(StorageError::Failed(
                "fresh mmap lease requires writable mode".to_owned(),
            ));
        }
        let state = if opts.initial_len == 0 {
            if lease.file().metadata()?.len() != 0 {
                return Err(std::io::Error::from(std::io::ErrorKind::AlreadyExists).into());
            }
            MmapState::Pending {
                file: lease.file().try_clone()?,
                temp: None,
                len: 0,
                claim: BackingClaim::Leased,
            }
        } else {
            let map = super::io::create_leased_backing(lease, opts.initial_len)?;
            MmapState::Active(map, None, BackingClaim::Leased)
        };
        Ok(Self::from_state(opts, state, DriverState::default()))
    }
}

impl Resource<Active, MmapDriver> {
    /// Open backing through the owner's exclusive file lease.
    ///
    /// # Errors
    /// Returns an error for a different path, a mode that does not match the
    /// lease phase, or a backing initialization failure.
    pub fn open_with_lease(
        cancel: CancelToken,
        opts: MmapOptions,
        lease: FileLease<'_>,
        observer: Option<Arc<dyn AvailabilityObserver>>,
    ) -> StorageResult<Self> {
        let (driver, init) = MmapDriver::open_leased(opts, lease)?;
        let core =
            crate::backend::resource::state::ResourceCore::from((cancel, driver, init, observer));
        Ok(Self::from(core))
    }
}

/// Mmap-backed storage resource.
///
/// Type alias for [`ResourceWriter<MmapDriver>`].
pub type MmapResource = ResourceWriter<MmapDriver>;

#[cfg(test)]
mod tests {
    mod kithara {
        pub(crate) use kithara_test_macros::test;
    }

    use kithara_platform::{
        CancelToken, thread,
        time::{Duration, WallInstant},
    };
    use kithara_test_utils::cancel_token;
    use tempfile::TempDir;

    use super::*;
    use crate::{
        ResourceRead,
        backend::traits::DriverIo,
        resource::{ResourceStatus, WaitOutcome},
    };

    fn create_resource(dir: &TempDir) -> MmapResource {
        create_resource_with_size(dir, None)
    }

    fn create_resource_with_size(dir: &TempDir, size: Option<u64>) -> MmapResource {
        let path = dir.path().join("test.dat");
        Resource::open(
            CancelToken::never(),
            MmapOptions::for_path(path)
                .mode(OpenMode::Auto)
                .maybe_initial_len(size)
                .build(),
        )
        .expect("BUG: open test resource with hard-coded params must succeed")
    }

    #[cfg(windows)]
    mod platform {
        use super::*;

        /// Windows unmaps the driver before it replaces the canonical path, so a
        /// failed empty commit leaves the file pending.
        pub(super) fn empty_commit_failure_leaves(mmap: &MmapState) -> bool {
            matches!(mmap, MmapState::Pending { .. })
        }

        /// Windows refuses to replace a file that a mapping holds, so the second
        /// driver's snapshot of the canonical path must go before the replace.
        pub(super) fn release_snapshot_for_replace(driver: &MmapDriver) {
            drop(driver.committed.swap(None));
        }
    }

    #[cfg(not(windows))]
    mod platform {
        use super::*;

        /// Elsewhere the map stays active through a failed empty commit.
        pub(super) fn empty_commit_failure_leaves(mmap: &MmapState) -> bool {
            matches!(mmap, MmapState::Active(..))
        }

        /// Elsewhere the snapshot stays mapped, as a reader of the old
        /// generation keeps it.
        pub(super) fn release_snapshot_for_replace(_: &MmapDriver) {}
    }

    #[kithara::test(timeout(Quick))]
    fn test_create_new_resource() {
        let dir = TempDir::new().unwrap();
        let res = create_resource(&dir);
        assert_eq!(res.len(), None);
        assert_eq!(res.status(), ResourceStatus::Active);
    }

    #[kithara::test(timeout(Quick))]
    fn test_write_and_read() {
        let dir = TempDir::new().unwrap();
        let res = create_resource(&dir);

        res.write_at(0, b"hello world").unwrap();
        let res = res.commit(Some(11)).unwrap();

        let mut buf = [0u8; 11];
        let n = res.read_at(0, &mut buf).unwrap();
        assert_eq!(n, 11);
        assert_eq!(&buf, b"hello world");
    }

    #[kithara::test(timeout(Quick))]
    fn test_write_all_read_into() {
        let dir = TempDir::new().unwrap();
        let res = create_resource(&dir);

        let res = res.write_all(b"atomic data").unwrap();

        let mut buf = Vec::new();
        let n = res.read_into(&mut buf).unwrap();
        assert_eq!(n, 11);
        assert_eq!(&buf[..], b"atomic data");
    }

    #[kithara::test(timeout(Quick))]
    fn test_wait_range_ready() {
        let dir = TempDir::new().unwrap();
        let res = create_resource(&dir);

        res.write_at(0, b"data").unwrap();

        let outcome = res.wait_range(0..4).unwrap();
        assert_eq!(outcome, WaitOutcome::Ready);
    }

    #[kithara::test(timeout(Long))]
    fn test_wait_range_blocks_then_ready() {
        let dir = TempDir::new().unwrap();
        let res = create_resource(&dir);
        let reader = res.reader();

        // Return the writer from the thread so it outlives the read: dropping an
        // uncommitted writer now marks the resource failed (anti-hang), which
        // would otherwise race the availability notify.
        let handle = thread::spawn(move || {
            thread::sleep(Duration::from_millis(50));
            res.write_at(0, b"delayed data").unwrap();
            res
        });

        let outcome = reader.wait_range(0..12).unwrap();
        assert_eq!(outcome, WaitOutcome::Ready);
        let _writer = handle.join().unwrap();
    }

    #[kithara::test(timeout(Quick))]
    fn test_wait_range_eof() {
        let dir = TempDir::new().unwrap();
        let res = create_resource(&dir);

        res.write_at(0, b"short").unwrap();
        let res = res.commit(Some(5)).unwrap();

        let outcome = res.wait_range(5..10).unwrap();
        assert_eq!(outcome, WaitOutcome::Eof);
    }

    #[kithara::test(timeout(Quick))]
    fn test_fail_wakes_waiters() {
        let dir = TempDir::new().unwrap();
        let res = create_resource(&dir);
        let reader = res.reader();

        let handle = thread::spawn(move || {
            thread::sleep(Duration::from_millis(50));
            res.fail("test error".to_string());
        });

        let result = reader.wait_range(0..100);
        assert!(result.is_err());
        handle.join().unwrap();
    }

    #[kithara::test(timeout(Long))]
    fn test_cancel_wakes_waiters() {
        let dir = TempDir::new().unwrap();
        let cancel = CancelToken::never();
        let path = dir.path().join("cancel_test.dat");

        let res: MmapResource = Resource::open(
            cancel.clone(),
            MmapOptions::for_path(path).mode(OpenMode::Auto).build(),
        )
        .expect("BUG: open cancel-test resource with hard-coded params must succeed");

        let handle = thread::spawn({
            let cancel = cancel;
            move || {
                thread::sleep(Duration::from_millis(50));
                cancel.cancel();
            }
        });

        let result = res.wait_range(0..100);
        assert!(matches!(result, Err(StorageError::Cancelled)));
        handle.join().unwrap();
    }

    #[kithara::test(timeout(Quick))]
    fn test_open_existing_file() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("existing.dat");

        {
            let res: MmapResource = Resource::open(
                CancelToken::never(),
                MmapOptions::for_path(path.clone())
                    .mode(OpenMode::Auto)
                    .build(),
            )
            .expect("BUG: opening the first resource in this test setup must succeed");
            res.write_all(b"persisted data").unwrap();
        }

        let res: MmapResource = Resource::open(
            CancelToken::never(),
            MmapOptions::for_path(path).mode(OpenMode::Auto).build(),
        )
        .expect("BUG: re-opening the resource in this test setup must succeed");

        assert_eq!(
            res.status(),
            ResourceStatus::Committed {
                final_len: Some(14)
            }
        );
        let mut buf = Vec::new();
        res.read_into(&mut buf).unwrap();
        assert_eq!(&buf[..], b"persisted data");
    }

    #[kithara::test(timeout(Quick))]
    fn test_resize_on_large_write() {
        let dir = TempDir::new().unwrap();
        let res = create_resource_with_size(&dir, Some(16));

        let big_data = vec![42u8; 1024];
        res.write_at(0, &big_data).unwrap();
        let res = res.commit(Some(1024)).unwrap();

        let mut buf = vec![0u8; 1024];
        let n = res.read_at(0, &mut buf).unwrap();
        assert_eq!(n, 1024);
        assert!(buf.iter().all(|&b| b == 42));
    }

    #[kithara::test(timeout(Quick))]
    fn failed_post_commit_reopen_keeps_snapshot() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("original.dat");
        let (mut driver, _) = MmapDriver::open(
            MmapOptions::for_path(path)
                .mode(OpenMode::ReadWrite)
                .build(),
        )
        .unwrap();
        driver.write_at(0, b"data", false).unwrap();
        driver.commit(Some(4)).unwrap();

        driver.config.path = dir.path().join("missing.dat");
        assert!(driver.write_at(0, b"lost", true).is_err());
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);

        let mut buf = [0; 4];
        assert_eq!(driver.read_committed(0, &mut buf).unwrap(), Some(4));
        assert_eq!(&buf, b"data");
    }

    #[kithara::test(platform = not(windows))]
    fn displaced_committed_mapping_is_reclaimed_by_next_writer() {
        let dir = TempDir::new().unwrap();
        let (driver, _) =
            MmapDriver::open(MmapOptions::for_path(dir.path().join("snapshot.dat")).build())
                .unwrap();
        driver.write_at(0, b"first", false).unwrap();
        driver.commit(Some(5)).unwrap();
        let reader = driver.committed.load();
        let old = Arc::downgrade(reader.as_ref().unwrap());

        driver.reactivate().unwrap();
        driver.write_at(0, b"second", false).unwrap();
        driver.commit(Some(6)).unwrap();
        drop(reader);
        assert!(
            old.upgrade().is_some(),
            "reader drop closed displaced mapping"
        );

        driver.reactivate().unwrap();
        driver.write_at(0, b"third!", false).unwrap();
        driver.commit(Some(6)).unwrap();
        assert!(old.upgrade().is_none(), "next writer must close mapping");
    }

    #[kithara::test]
    #[case::sized(Some(6), b"second", 6)]
    #[case::truncated(Some(4), b"seco", 4)]
    #[case::unbounded(None, b"second", 64)]
    fn a_rewrite_commit_replaces_the_file(
        #[case] final_len: Option<u64>,
        #[case] expected: &[u8],
        #[case] expected_file_len: u64,
    ) {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("rewrite.dat");
        let (driver, _) =
            MmapDriver::open(MmapOptions::for_path(path.clone()).initial_len(64).build()).unwrap();
        driver.write_at(0, b"first", false).unwrap();
        driver.commit(Some(5)).unwrap();

        driver.reactivate().unwrap();
        driver.write_at(0, b"second", false).unwrap();
        driver.commit(final_len).unwrap();

        let mut bytes = [0; 6];
        let expected_len = expected.len();
        assert_eq!(
            driver
                .read_committed(0, &mut bytes[..expected_len])
                .unwrap(),
            Some(expected_len)
        );
        assert_eq!(&bytes[..expected_len], expected);
        assert_eq!(&fs::read(&path).unwrap()[..expected_len], expected);
        assert_eq!(fs::metadata(&path).unwrap().len(), expected_file_len);
        assert!(!dir.path().join("rewrite.dat.kithara-rewrite").exists());
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[kithara::test(platform = not(windows))]
    fn clearing_committed_mapping_retires_it() {
        let dir = TempDir::new().unwrap();
        let (driver, _) =
            MmapDriver::open(MmapOptions::for_path(dir.path().join("clear.dat")).build()).unwrap();
        driver.write_at(0, b"first", false).unwrap();
        driver.commit(Some(5)).unwrap();
        let reader = driver.committed.load();
        let old = Arc::downgrade(reader.as_ref().unwrap());

        driver.commit(Some(0)).unwrap();
        assert_eq!(driver.committed_len(), None);
        drop(reader);
        assert!(
            old.upgrade().is_some(),
            "clear left reader to close mapping"
        );

        driver.write_at(0, b"next", false).unwrap();
        driver.commit(Some(4)).unwrap();
        assert!(old.upgrade().is_none(), "next writer must close mapping");
    }

    #[kithara::test(platform = not(windows))]
    #[case::committed(false)]
    #[case::rewrite(true)]
    fn an_empty_commit_preserves_the_previous_file_and_snapshot(#[case] rewrite: bool) {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("empty-generation.dat");
        let (driver, _) = MmapDriver::open(MmapOptions::for_path(path.clone()).build()).unwrap();
        driver.write_at(0, b"payload", false).unwrap();
        driver.commit(Some(7)).unwrap();
        let previous = fs::File::open(&path).unwrap();
        let snapshot = driver.committed.load_full().unwrap();
        if rewrite {
            driver.reactivate().unwrap();
        }

        driver.commit(Some(0)).unwrap();

        assert_eq!(fs::metadata(&path).unwrap().len(), 0);
        assert_eq!(driver.committed_len(), None);
        assert_eq!(previous.metadata().unwrap().len(), 7);
        let mut bytes = [0; 7];
        snapshot.read_into(0, &mut bytes).unwrap();
        assert_eq!(&bytes, b"payload");
    }

    #[kithara::test]
    fn a_failed_empty_commit_preserves_the_committed_snapshot() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("failed-empty.dat");
        let (mut driver, _) =
            MmapDriver::open(MmapOptions::for_path(path.clone()).build()).unwrap();
        driver.write_at(0, b"payload", false).unwrap();
        driver.commit(Some(7)).unwrap();
        driver.reactivate().unwrap();
        driver.config.path = dir.path().join("missing").join("empty.dat");

        assert!(driver.commit(Some(0)).is_err());

        assert_eq!(driver.committed_len(), Some(7));
        assert_eq!(fs::read(&path).unwrap(), b"payload");
        let mut bytes = [0; 7];
        assert_eq!(driver.read_committed(0, &mut bytes).unwrap(), Some(7));
        assert_eq!(&bytes, b"payload");
        driver.config.path = dir.path().join("blocked");
        fs::create_dir(&driver.config.path).unwrap();
        assert!(driver.commit(Some(0)).is_err());
        assert!(
            platform::empty_commit_failure_leaves(&driver.mmap.lock()),
            "the failed empty commit must leave the driver ready to retry"
        );
        assert_eq!(driver.read_committed(0, &mut bytes).unwrap(), Some(7));
        assert_eq!(&bytes, b"payload");
        driver.config.path = path.clone();
        driver.commit(Some(0)).unwrap();
        assert_eq!(fs::metadata(path).unwrap().len(), 0);
        assert_eq!(driver.committed_len(), None);
    }

    #[kithara::test]
    fn release_backing_closes_quiesced_mapping() {
        let dir = TempDir::new().unwrap();
        let (driver, _) =
            MmapDriver::open(MmapOptions::for_path(dir.path().join("release.dat")).build())
                .unwrap();
        driver.write_at(0, b"first", false).unwrap();
        driver.commit(Some(5)).unwrap();
        let snapshot = driver.committed.load();
        let old = Arc::downgrade(snapshot.as_ref().unwrap());
        drop(snapshot);

        driver.release_backing(None).unwrap();
        assert!(
            old.upgrade().is_none(),
            "release must close a quiesced mapping"
        );
    }

    #[kithara::test]
    fn release_backing_defers_a_live_reader_until_next_writer() {
        let dir = TempDir::new().unwrap();
        let (driver, _) =
            MmapDriver::open(MmapOptions::for_path(dir.path().join("held-release.dat")).build())
                .unwrap();
        driver.write_at(0, b"first", false).unwrap();
        driver.commit(Some(5)).unwrap();
        let reader = driver.committed.load();
        let old = Arc::downgrade(reader.as_ref().unwrap());

        driver.release_backing(None).unwrap();
        drop(reader);
        assert!(
            old.upgrade().is_some(),
            "reader drop closed released mapping"
        );
        driver.write_at(0, b"next", false).unwrap();
        driver.commit(Some(4)).unwrap();
        assert!(old.upgrade().is_none(), "next writer must close mapping");
    }

    #[kithara::test(timeout(Quick))]
    #[case::whole(None)]
    #[case::prefix(Some(7))]
    #[case::empty(Some(0))]
    fn releasing_active_backing_preserves_bytes_without_truncating(#[case] final_len: Option<u64>) {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("active-release.dat");
        let (driver, _) = MmapDriver::open(
            MmapOptions::for_path(path.clone())
                .initial_len(64 * 1024)
                .build(),
        )
        .unwrap();
        driver.write_at(0, b"payload", false).unwrap();

        driver.release_backing(final_len).unwrap();

        assert_eq!(driver.storage_len(), 0);
        assert_eq!(driver.committed_len(), None);
        let bytes = fs::read(&path).unwrap();
        assert_eq!(bytes.len(), 64 * 1024, "the publisher owns truncation");
        assert_eq!(&bytes[..7], b"payload");
        let ro = fs::File::open(&path).unwrap();
        let held = ro.try_clone().unwrap();
        let ro_len = ro.metadata().unwrap().len();
        *driver.mmap.lock() = MmapState::Pending {
            file: ro,
            temp: None,
            len: ro_len,
            claim: BackingClaim::Local,
        };
        driver.commit(Some(5)).unwrap();
        assert_eq!(held.metadata().unwrap().len(), ro_len);
        assert_eq!(driver.committed_len(), Some(5));
        assert_eq!(fs::read(path).unwrap(), b"paylo");
    }

    #[kithara::test(timeout(Quick))]
    #[case::failed(false)]
    #[case::cancelled(true)]
    fn backing_release_rejects_an_unhealthy_resource(#[case] cancelled: bool) {
        let dir = TempDir::new().unwrap();
        let cancel = cancel_token();
        let resource: MmapResource = Resource::open(
            cancel.clone(),
            MmapOptions::for_path(dir.path().join("unhealthy-release.dat")).build(),
        )
        .unwrap();
        resource.write_at(0, b"payload").unwrap();
        if cancelled {
            cancel.cancel();
        } else {
            resource.fail_in_place("release refused".to_owned());
        }

        let result = resource.release_backing_in_place(Some(7));

        if cancelled {
            assert!(matches!(result, Err(StorageError::Cancelled)));
        } else {
            assert!(
                matches!(result, Err(StorageError::Failed(reason)) if reason == "release refused")
            );
        }
    }

    #[kithara::test]
    #[case::sized(Some(5))]
    #[case::unknown(None)]
    fn readwrite_transition_retires_committed_mapping(#[case] final_len: Option<u64>) {
        let dir = TempDir::new().unwrap();
        let (mut driver, _) = MmapDriver::open(
            MmapOptions::for_path(dir.path().join("readwrite.dat"))
                .mode(OpenMode::ReadWrite)
                .build(),
        )
        .unwrap();
        let path = driver.config.path.clone();
        driver.write_at(0, b"first", false).unwrap();
        driver.commit(Some(5)).unwrap();
        let (second, _) = MmapDriver::open(MmapOptions::for_path(path.clone()).build()).unwrap();
        second.reactivate().unwrap();
        second.write_at(0, b"other", false).unwrap();
        let reader = driver.committed.load();
        let old = Arc::downgrade(reader.as_ref().unwrap());
        driver.write_at(1, b"ext", true).unwrap();
        let mut bytes = [0; 5];
        assert_eq!(&*reader.as_ref().unwrap().as_slice(0, 5).unwrap(), b"first");
        driver.read_at(0, &mut bytes, 5).unwrap();
        assert_eq!(&bytes, b"fextt");
        drop(reader);
        assert!(
            old.upgrade().is_some(),
            "transition left reader to close mapping"
        );
        let staging = PathBuf::from(driver.mmap.lock().as_readable().unwrap().path());
        driver.config.path = dir.path().join("missing").join("readwrite.dat");
        assert!(driver.commit(final_len).is_err());
        assert!(driver.commit(final_len).is_err());
        assert_eq!(fs::read(&path).unwrap(), b"first");
        driver.config.path = path.clone();
        let blocker = MemoryMappedFile::open_rw(staging).unwrap();
        assert!(driver.commit(final_len).is_err());
        assert!(driver.commit(final_len).is_err());
        assert_eq!(fs::read(&path).unwrap(), b"first");
        drop(blocker);
        platform::release_snapshot_for_replace(&second);
        driver.commit(final_len).unwrap();
        assert!(old.upgrade().is_none(), "next writer must close mapping");
        assert_eq!(fs::read(&path).unwrap(), b"fextt");
        assert_eq!(driver.read_committed(0, &mut bytes).unwrap(), Some(5));
        assert_eq!(&bytes, b"fextt");
        drop(driver);
        second.commit(None).unwrap();
        assert_eq!(fs::metadata(&path).unwrap().len(), 64 * 1024);
        second.reactivate().unwrap();
        drop(second);
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    fn create_resource_growing_by(dir: &TempDir, initial: u64, factor: u64) -> MmapResource {
        Resource::open(
            CancelToken::never(),
            MmapOptions::for_path(dir.path().join("test.dat"))
                .initial_len(initial)
                .growth_factor(factor)
                .build(),
        )
        .expect("BUG: open test resource with hard-coded params must succeed")
    }

    #[kithara::test(timeout(Quick))]
    fn a_growth_factor_of_one_grows_to_exactly_the_write() {
        let started = WallInstant::now();
        tracing::info!(operation = "begin", elapsed = ?started.elapsed());
        let dir = TempDir::new().unwrap();
        tracing::info!(operation = "directory_created", elapsed = ?started.elapsed());
        let res = create_resource_growing_by(&dir, 64, 1);
        tracing::info!(operation = "mapping_opened", elapsed = ?started.elapsed());

        res.write_at(0, &[7u8; 100]).unwrap();
        tracing::info!(operation = "mapping_grown_and_written", elapsed = ?started.elapsed());

        assert_eq!(
            fs::metadata(dir.path().join("test.dat")).unwrap().len(),
            100
        );
        tracing::info!(operation = "length_checked", elapsed = ?started.elapsed());
        drop(res);
        tracing::info!(operation = "mapping_closed", elapsed = ?started.elapsed());
        drop(dir);
        tracing::info!(operation = "directory_removed", elapsed = ?started.elapsed());
    }

    #[kithara::test(timeout(Quick))]
    fn the_default_growth_factor_overshoots_the_write() {
        let dir = TempDir::new().unwrap();
        let res: MmapResource = Resource::open(
            CancelToken::never(),
            MmapOptions::for_path(dir.path().join("test.dat"))
                .initial_len(64)
                .build(),
        )
        .expect("BUG: open test resource with hard-coded params must succeed");

        res.write_at(0, &[7u8; 100]).unwrap();

        assert_eq!(
            fs::metadata(dir.path().join("test.dat")).unwrap().len(),
            128
        );
    }

    #[kithara::test(timeout(Quick))]
    fn backing_release_preserves_bytes_without_publishing_readiness() {
        let started = WallInstant::now();
        tracing::info!(operation = "begin", elapsed = ?started.elapsed());
        let dir = TempDir::new().unwrap();
        tracing::info!(operation = "directory_created", elapsed = ?started.elapsed());
        let res = create_resource_with_size(&dir, Some(64 * 1024));
        tracing::info!(operation = "mapping_opened", elapsed = ?started.elapsed());
        res.write_at(0, b"payload").unwrap();
        tracing::info!(operation = "mapping_written", elapsed = ?started.elapsed());

        res.release_backing_in_place(Some(7)).unwrap();
        tracing::info!(operation = "backing_released", elapsed = ?started.elapsed());

        assert_eq!(res.status(), ResourceStatus::Active);
        let bytes = fs::read(dir.path().join("test.dat")).unwrap();
        assert_eq!(&bytes[..7], b"payload");
        drop(bytes);
        tracing::info!(operation = "status_and_bytes_checked", elapsed = ?started.elapsed());
        drop(res);
        tracing::info!(operation = "resource_dropped", elapsed = ?started.elapsed());
        drop(dir);
        tracing::info!(operation = "directory_removed", elapsed = ?started.elapsed());
    }

    /// A re-download starts a fresh generation in a rewrite temp file. It
    /// carries the same payload as the first one, so it must start from the
    /// same reservation. Otherwise the rewrite re-maps its way back up from
    /// the default while the original never had to.
    #[kithara::test(timeout(Quick))]
    fn rewrite_generation_reuses_the_original_reservation() {
        let dir = TempDir::new().unwrap();
        let reservation = 1024 * 1024;
        let res = create_resource_with_size(&dir, Some(reservation));
        res.write_at(0, b"first").unwrap();
        let res = res.commit(Some(5)).unwrap();

        let writer = res.reactivate().unwrap();
        assert_eq!(writer.read_inflight_at(reservation, &mut [0]).unwrap(), 0);

        assert_eq!(
            writer.read_inflight_at(reservation - 1, &mut [0]).unwrap(),
            1,
            "the rewrite generation must be reserved like the first one"
        );
    }

    #[kithara::test(timeout(Quick))]
    fn test_status_transitions() {
        let dir = TempDir::new().unwrap();
        let res = create_resource(&dir);

        assert_eq!(res.status(), ResourceStatus::Active);

        res.write_at(0, b"data").unwrap();
        assert_eq!(res.status(), ResourceStatus::Active);

        let res = res.commit(Some(4)).unwrap();
        assert_eq!(
            res.status(),
            ResourceStatus::Committed { final_len: Some(4) }
        );
    }

    #[kithara::test(timeout(Quick))]
    fn test_status_failed() {
        let dir = TempDir::new().unwrap();
        let res = create_resource(&dir);
        let reader = res.reader();

        res.fail("boom".to_string());
        assert_eq!(reader.status(), ResourceStatus::Failed("boom".to_string()));
    }
}
