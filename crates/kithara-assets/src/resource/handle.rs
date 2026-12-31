#![forbid(unsafe_code)]

use std::{
    io::{Error as IoError, ErrorKind},
    ops::Range,
    path::Path,
};

use kithara_platform::CancelToken;
use kithara_storage::{ResourceStatus, StorageResource, StorageResult, WaitOutcome};

use super::{
    DiscardCoverage, RawWriteHandle, ReadSide, WriteAdmission, WriteSide, admission::admitted,
};
use crate::index::WriteChange;

/// Base-layer writer over a `kithara_storage::StorageResource`.
///
/// The decrypt-readiness typestate lives one layer up (in `ProcessedWriter` /
/// `ProcessedReader`). This newtype is the **storage** seam: it carries the
/// write capability of a newly created (uncommitted) resource and consumes
/// itself on [`commit`](WriteSide::commit) into a [`BaseReader`]. It is not
/// `Clone` - a single writer owns the write side.
#[derive(Debug)]
pub struct BaseWriter {
    inner: StorageResource,
    admission: Option<WriteAdmission>,
}

/// Base-layer reader over a `kithara_storage::StorageResource`.
///
/// Cheap to clone (the underlying `StorageResource` is `Arc`-backed). Reads see
/// whatever the storage layer has committed; the processed/decrypt gate is
/// applied by `ProcessedReader` above.
#[derive(Clone, Debug)]
pub struct BaseReader {
    inner: StorageResource,
    read_only: bool,
    admission: Option<WriteAdmission>,
}

impl BaseWriter {
    /// Wrap a newly created (uncommitted) storage resource.
    pub(crate) const fn new(inner: StorageResource) -> Self {
        Self {
            inner,
            admission: None,
        }
    }
}

impl BaseReader {
    /// Wrap a committed (or in-flight shared) storage resource for reading.
    pub(crate) const fn new(inner: StorageResource) -> Self {
        Self {
            inner,
            read_only: false,
            admission: None,
        }
    }
}

impl DiscardCoverage for BaseWriter {
    fn discard_coverage(&self) {
        self.inner.discard_coverage();
    }
}

impl WriteSide for BaseWriter {
    type Reader = BaseReader;

    fn commit(self, final_len: Option<u64>) -> StorageResult<BaseReader> {
        admitted(
            self.admission.as_ref(),
            &WriteChange::Commit(final_len),
            || self.inner.commit(final_len),
        )?;
        Ok(BaseReader {
            inner: self.inner,
            read_only: false,
            admission: self.admission,
        })
    }

    /// The storage seam keeps the bytes and waives the failure stamp; the
    /// layers above decide what the availability index retains.
    fn leave(self, _written_offset: u64) {
        self.inner.abandon();
    }

    fn raw_write_handle(&self) -> RawWriteHandle {
        let storage = self.inner.clone();
        let admission = self.admission.clone();
        RawWriteHandle::new(move |offset, data| {
            write_resource(&storage, admission.as_ref(), offset, data)
        })
    }

    fn reader(&self) -> BaseReader {
        BaseReader {
            inner: self.inner.clone(),
            read_only: false,
            admission: self.admission.clone(),
        }
    }

    fn write_at(&self, offset: u64, data: &[u8]) -> StorageResult<()> {
        write_resource(&self.inner, self.admission.as_ref(), offset, data)
    }

    delegate::delegate! {
        to self.inner {
            fn abandon(self);
            fn fail(self, reason: String);
        }
    }
}

impl ReadSide for BaseReader {
    type Writer = BaseWriter;

    fn reactivate(self) -> StorageResult<BaseWriter> {
        if self.read_only {
            return Err(IoError::new(
                ErrorKind::PermissionDenied,
                "read-only resource cannot be reactivated",
            )
            .into());
        }
        self.inner.reactivate()?;
        Ok(BaseWriter {
            inner: self.inner,
            admission: self.admission,
        })
    }

    delegate::delegate! {
        to self.inner {
            fn contains_range(&self, range: Range<u64>) -> bool;
            fn len(&self) -> Option<u64>;
            fn next_gap(&self, from: u64, limit: u64) -> Option<Range<u64>>;
            fn path(&self) -> Option<&Path>;
            fn read_at(&self, offset: u64, buf: &mut [u8]) -> StorageResult<usize>;
            fn read_inflight_at(&self, offset: u64, buf: &mut [u8]) -> StorageResult<usize>;
            fn status(&self) -> ResourceStatus;
            fn wait_range(&self, range: Range<u64>) -> StorageResult<WaitOutcome>;
            fn wait_range_with_cancel(
                &self,
                range: Range<u64>,
                cancel: &CancelToken,
            ) -> StorageResult<WaitOutcome>;
        }
    }
}

/// Keep direct and detached raw writes on the same admission path.
fn write_resource(
    storage: &StorageResource,
    admission: Option<&WriteAdmission>,
    offset: u64,
    data: &[u8],
) -> StorageResult<()> {
    let len =
        u64::try_from(data.len()).map_err(|error| IoError::new(ErrorKind::InvalidInput, error))?;
    let end = offset
        .checked_add(len)
        .ok_or_else(|| IoError::new(ErrorKind::InvalidInput, "write extent overflow"))?;
    admitted(admission, &WriteChange::Write(offset..end), || {
        storage.write_at(offset, data)
    })
}

/// Read-only access to a file in place, which exists only off wasm.
#[cfg(not(target_arch = "wasm32"))]
mod native {
    use std::{fs, path::Path};

    use kithara_platform::CancelToken;
    use kithara_storage::{
        MmapOptions, MmapResource, OpenMode, Resource, StorageResource, StorageResult,
    };

    use super::{BaseReader, BaseWriter, WriteAdmission};

    impl BaseWriter {
        pub(crate) fn with_admission(inner: StorageResource, admission: WriteAdmission) -> Self {
            Self {
                inner,
                admission: Some(admission),
            }
        }
    }

    impl BaseReader {
        pub(crate) fn with_admission(inner: StorageResource, admission: WriteAdmission) -> Self {
            Self {
                inner,
                read_only: false,
                admission: Some(admission),
            }
        }

        pub(crate) fn open_read_only_file(
            path: &Path,
            cancel: &CancelToken,
        ) -> StorageResult<Self> {
            fs::metadata(path)?;
            let mmap: MmapResource = Resource::open(
                cancel.clone(),
                MmapOptions::for_path(path.to_path_buf())
                    .mode(OpenMode::ReadOnly)
                    .build(),
            )?;
            Ok(Self {
                inner: StorageResource::from(mmap),
                read_only: true,
                admission: None,
            })
        }
    }
}
