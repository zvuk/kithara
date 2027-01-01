#![forbid(unsafe_code)]

use std::{fmt::Debug, io::ErrorKind, ops::Range, path::Path};

use kithara_bufpool::ByteBuffer;
use kithara_platform::{CancelToken, sync::Arc};
use kithara_storage::{ResourceStatus, StorageError, StorageResult, WaitOutcome};

/// A clone-able raw-byte write handle, decoupled from the non-`Clone` commit
/// owner. A streaming raw-write closure holds one to write *pre-processing*
/// (for example ciphertext) bytes into backing storage. The [`WriteSide`]
/// writer keeps sole ownership of [`commit`](WriteSide::commit). Writes land
/// on the same generation the writer will commit.
#[derive(Clone, derive_more::Debug)]
#[debug("RawWriteHandle")]
pub struct RawWriteHandle(RawWriteFn);

/// Shared raw-byte write closure backing a [`RawWriteHandle`].
type RawWriteFn = Arc<dyn Fn(u64, &[u8]) -> StorageResult<()> + Send + Sync>;

impl RawWriteHandle {
    /// Build a handle from a raw write closure.
    pub fn new<F>(f: F) -> Self
    where
        F: Fn(u64, &[u8]) -> StorageResult<()> + Send + Sync + 'static,
    {
        Self(Arc::new(f))
    }

    /// Write `data` at `offset` to the backing storage.
    ///
    /// # Errors
    /// Propagates the backing write error.
    pub fn write_at(&self, offset: u64, data: &[u8]) -> StorageResult<()> {
        (self.0)(offset, data)
    }
}

/// Outcome of opening a resource through the [`Assets`](crate::Assets) stack.
///
/// The type carries the phase, not a runtime flag. `Pending` returns a
/// write-only [`WriteSide`] handle that must [`commit`](WriteSide::commit)
/// before reads. `Ready` returns a read-only [`ReadSide`] handle. Callers
/// pattern-match; there is no runtime `is_readable()` probe.
#[derive(Debug)]
#[non_exhaustive]
pub enum AcquisitionResult<A, R> {
    /// Resource is pending - the writer must `commit` to make it readable.
    Pending(A),
    /// Resource is readable now.
    Ready(R),
    /// Another party owns the in-flight writer; the reader views its generation.
    Joined(R),
}

impl<A, R> AcquisitionResult<A, R> {
    /// `true` when the resource is already readable.
    #[must_use]
    pub const fn is_ready(&self) -> bool {
        matches!(self, Self::Ready(_))
    }
}

/// Cloneable committed read view; writing or committing requires [`WriteSide`].
pub trait ReadSide: Clone + Send + Sync + Debug + 'static {
    /// The writer phase produced by [`reactivate`](Self::reactivate).
    type Writer: WriteSide<Reader = Self>;

    /// Whether `range` is fully readable.
    fn contains_range(&self, range: Range<u64>) -> bool;

    /// Whether the resource committed with zero length.
    fn is_empty(&self) -> bool {
        self.len() == Some(0)
    }

    /// Committed length, if known.
    fn len(&self) -> Option<u64>;

    /// Check the committed length and the current size of any disk backing.
    ///
    /// # Errors
    /// Returns an error if the backing metadata cannot be read.
    fn has_exact_length(&self, expected: u64) -> StorageResult<bool> {
        if self.len() != Some(expected) {
            return Ok(false);
        }
        let Some(path) = self.path() else {
            return Ok(true);
        };
        match path.symlink_metadata() {
            Ok(meta) => Ok(meta.is_file() && meta.len() == expected),
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error.into()),
        }
    }

    /// First gap in available data starting at `from`, up to `limit`.
    fn next_gap(&self, from: u64, limit: u64) -> Option<Range<u64>>;

    /// Backing file path, if any.
    fn path(&self) -> Option<&Path>;

    /// Consume this reader and reopen the backing resource for writing, minting
    /// a **fresh** generation (a new readiness gate). Other clones of this
    /// reader keep their own generation and are never poisoned.
    ///
    /// # Errors
    /// Propagates the backing reactivate error.
    fn reactivate(self) -> StorageResult<Self::Writer>;

    /// Read already-readable bytes at `offset`.
    ///
    /// # Errors
    /// [`StorageError::NotReadable`](kithara_storage::StorageError::NotReadable)
    /// while a shared in-flight generation has not committed; otherwise the
    /// backing read error.
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> StorageResult<usize>;

    /// Read **raw** bytes from the active working storage, bypassing both the
    /// processing gate and any committed snapshot. This is the writer's own
    /// in-flight read-back. A replacement pending generation keeps the prior
    /// snapshot published for concurrent [`read_at`](Self::read_at) callers.
    /// On-commit processing (decrypt) reads here to transform the new
    /// generation, not the stale snapshot. Mint it from the writer through
    /// [`WriteSide::reader`]; external consumers use [`read_at`](Self::read_at).
    ///
    /// # Errors
    /// Propagates the backing read error.
    fn read_inflight_at(&self, offset: u64, buf: &mut [u8]) -> StorageResult<usize>;

    /// Read the entire resource into a caller buffer; returns bytes read.
    ///
    /// # Errors
    /// Returns error if the resource is cancelled, failed, or the read fails.
    fn read_into(&self, buf: &mut ByteBuffer) -> StorageResult<usize> {
        buf.clear();
        let Some(len) = self.len() else {
            let mut probe = [0u8; 1];
            let _ = self.read_at(0, &mut probe)?;
            return Ok(0);
        };
        if len == 0 {
            return Ok(0);
        }
        let len_usize = usize::try_from(len).map_err(|error| {
            StorageError::Failed(format!(
                "resource read: len {len} does not fit usize: {error}"
            ))
        })?;
        buf.ensure_len(len_usize).map_err(|error| {
            StorageError::Failed(format!("resource read buffer growth failed: {error}"))
        })?;
        let n = self.read_at(0, buf)?;
        buf.truncate(n);
        Ok(n)
    }

    /// Current runtime lifecycle status of the backing resource.
    fn status(&self) -> ResourceStatus;

    /// Wait until `range` is available (and, for processed resources, processed).
    ///
    /// # Errors
    /// Propagates the backing wait error.
    fn wait_range(&self, range: Range<u64>) -> StorageResult<WaitOutcome>;

    /// Wait until `range` is available, interrupting only this wait when
    /// `cancel` fires.
    ///
    /// # Errors
    /// Propagates the backing wait error, including per-wait cancellation.
    fn wait_range_with_cancel(
        &self,
        range: Range<u64>,
        cancel: &CancelToken,
    ) -> StorageResult<WaitOutcome>;
}

pub(crate) trait DiscardCoverage {
    fn discard_coverage(&self);
}

/// Exclusive non-`Clone` writer consumed by commit or failure; it exposes no read methods.
pub trait WriteSide: Send + Sync + Debug + 'static {
    /// The reader phase produced by [`commit`](Self::commit).
    type Reader: ReadSide;

    /// Release the writer without marking the resource failed and without
    /// removing what it wrote.
    ///
    /// Use this when a write was cancelled and a successor is refilling the
    /// same resource. A failure stamp or cleanup sweep would hit that
    /// successor, not this writer. Every other release keeps both; see
    /// [`fail`](Self::fail) and the drop paths.
    fn abandon(self);

    /// Finalize the resource (running any processing) and consume the writer
    /// into a [`ReadSide`] reader.
    ///
    /// # Errors
    /// Propagates processing or backing-commit errors.
    fn commit(self, final_len: Option<u64>) -> StorageResult<Self::Reader>;

    /// Mark the resource failed, waking any waiting reader.
    fn fail(self, reason: String);

    /// Release the writer while keeping the contiguous bytes `[0, written_offset)`
    /// it wrote for a successor that resumes the resource from `written_offset`.
    ///
    /// The bytes stay in storage and in the store's availability index. A later
    /// open finds them, so the successor writes from `written_offset` instead
    /// of `0`. Ranges at or after `written_offset` are dropped. A processed
    /// (encrypted) writer keeps its prefix raw and gated: nothing becomes
    /// readable before a successor commits.
    fn leave(self, written_offset: u64);

    /// A clone-able raw-write handle for streaming pre-processing bytes into
    /// this writer's generation (see [`RawWriteHandle`]). Lets a `'static`
    /// raw-write closure write while the writer keeps sole ownership of
    /// `commit`.
    fn raw_write_handle(&self) -> RawWriteHandle;

    /// A shared read view of this writer's generation. The view is `Clone`;
    /// the writer is not. For a processed (encrypted) writer the view blocks in
    /// [`wait_range`](ReadSide::wait_range) until this writer
    /// [`commit`](Self::commit)s.
    fn reader(&self) -> Self::Reader;

    /// Stream raw (pre-processing) bytes to the backing resource.
    ///
    /// # Errors
    /// Propagates the backing write error.
    fn write_at(&self, offset: u64, data: &[u8]) -> StorageResult<()>;
}

#[cfg(doctest)]
mod contracts {
    /// A committed reader cannot commit a resource.
    ///
    /// ```compile_fail
    /// use kithara_assets::ReadSide;
    /// fn reader_cannot_commit<R: ReadSide>(reader: R) {
    ///     reader.commit(None); // ERROR: `commit` lives on WriteSide, not ReadSide
    /// }
    /// ```
    mod reader_cannot_commit {}

    /// A pending writer cannot read committed bytes.
    ///
    /// ```compile_fail
    /// use kithara_assets::WriteSide;
    /// fn writer_cannot_read<W: WriteSide>(writer: &W, buf: &mut [u8]) {
    ///     writer.read_at(0, buf); // ERROR: `read_at` lives on ReadSide, not WriteSide
    /// }
    /// ```
    mod writer_cannot_read {}
}
