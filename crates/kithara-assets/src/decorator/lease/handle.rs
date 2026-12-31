use std::{
    fmt::{self, Debug},
    fs,
    ops::Range,
    path::Path,
};

use kithara_platform::CancelToken;
use kithara_storage::{ResourceStatus, StorageResult, WaitOutcome};

use super::{cleanup::WriterCleanup, layer::LeaseBinding};
use crate::{
    decorator::{CachedReader, CachedWriter},
    layout::ResourceKey,
    resource::{AssetResourceState, DiscardCoverage, RawWriteHandle, ReadSide, WriteSide},
};

/// Writer (Pending) phase of a leased resource. Pins the asset while alive,
/// records bytes + updates the live mirror on `commit`, and removes the partial
/// resource if dropped without committing.
pub struct LeaseWriter<W, L> {
    inner: W,
    cleanup: WriterCleanup<L>,
}

impl<W: WriteSide, L> LeaseWriter<W, L> {
    pub(super) fn new(inner: W, lease: L, binding: LeaseBinding) -> Self {
        Self {
            inner,
            cleanup: WriterCleanup::new(lease, binding),
        }
    }

    /// Transfer abandoned-writer cleanup to a higher-level lifecycle owner.
    pub(crate) const fn transfer_cleanup(&mut self) {
        self.cleanup.disarm();
    }
}

/// Reader (Ready) phase of a leased resource. Pins the asset while any clone is
/// alive; read-only. Carries the lease wiring so
/// [`reactivate`](ReadSide::reactivate) can rebuild a full writer.
#[derive_where::derive_where(Clone; R: ReadSide, L: Clone)]
pub struct LeaseReader<R, L> {
    lease: L,
    binding: LeaseBinding,
    inner: R,
}

impl<R: ReadSide, L> LeaseReader<R, L> {
    pub(super) fn new(inner: R, lease: L, binding: LeaseBinding) -> Self {
        Self {
            lease,
            binding,
            inner,
        }
    }
}

impl<W: WriteSide, L> Debug for LeaseWriter<W, L> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LeaseWriter")
            .field("inner", &self.inner)
            .field("key", &self.cleanup.binding.resource_key)
            .finish_non_exhaustive()
    }
}

impl<R: ReadSide, L> Debug for LeaseReader<R, L> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LeaseReader")
            .field("inner", &self.inner)
            .field("key", &self.binding.resource_key)
            .finish_non_exhaustive()
    }
}

impl<R, L> LeaseReader<CachedReader<R>, L>
where
    R: ReadSide,
{
    /// Pin the underlying cached resource so it is never evicted.
    pub fn retain(self) -> Self {
        self.inner.set_retained();
        self
    }

    delegate::delegate! {
        to self.inner {
            /// Wait until the writer this reader joined lets go of the
            /// resource, committed or not; a reader that joined no writer
            /// returns at once. Call again afterwards: the store then hands
            /// out the stored resource or a fresh writer.
            pub async fn writer_released(&self);
        }
    }
}

impl<W, L> LeaseWriter<CachedWriter<W>, L>
where
    W: WriteSide,
{
    /// Pin the underlying cached resource so it is never evicted.
    pub fn retain(self) -> Self {
        self.inner.set_retained();
        self
    }
}

impl<W: DiscardCoverage, L> DiscardCoverage for LeaseWriter<W, L> {
    fn discard_coverage(&self) {
        self.inner.discard_coverage();
        let binding = &self.cleanup.binding;
        if let Some(key) = &binding.resource_key {
            binding.availability.retain_prefix(key, 0);
        }
    }
}

impl<W, L> WriteSide for LeaseWriter<W, L>
where
    W: WriteSide,
    L: Send + Sync + Clone + 'static,
{
    type Reader = LeaseReader<W::Reader, L>;

    /// Sweeping here would delete partial bytes that are still owned by the successor.
    fn abandon(mut self) {
        self.inner.abandon();
        self.cleanup.disarm();
    }

    fn commit(mut self, final_len: Option<u64>) -> StorageResult<LeaseReader<W::Reader, L>> {
        let reader_inner = self.inner.commit(final_len)?;
        let binding = &self.cleanup.binding;
        if let Some(live) = &binding.live {
            live.set(AssetResourceState::from(reader_inner.status()));
        }
        if let Some(recorder) = &binding.byte_recorder
            && let Some(asset_root) = binding
                .resource_key
                .as_ref()
                .and_then(ResourceKey::asset_root)
            && let Some(path) = reader_inner.path()
            && let Ok(metadata) = fs::metadata(path)
            && metadata.is_file()
        {
            recorder.record_bytes(asset_root, binding.availability.charged_bytes(asset_root));
        }
        binding
            .events
            .publish_committed(binding.resource_key.as_ref(), final_len);
        self.cleanup.disarm();
        Ok(LeaseReader::new(
            reader_inner,
            self.cleanup.lease.clone(),
            self.cleanup.binding.clone(),
        ))
    }

    /// Explicit failure stays observable through `resource_state`; only silent abandonment removes
    /// a partial resource.
    fn fail(mut self, reason: String) {
        self.inner.fail(reason.clone());
        let binding = &self.cleanup.binding;
        if let Some(live) = &binding.live {
            live.set(AssetResourceState::Failed(reason.clone()));
        }
        binding
            .events
            .publish_failed(binding.resource_key.as_ref(), &reason);
        self.cleanup.disarm();
    }

    /// The prefix stays recorded for the successor that resumes the resource.
    fn leave(mut self, written_offset: u64) {
        let binding = &self.cleanup.binding;
        if let Some(key) = &binding.resource_key {
            binding.availability.retain_prefix(key, written_offset);
        }
        self.inner.leave(written_offset);
        self.cleanup.disarm();
    }

    fn reader(&self) -> LeaseReader<W::Reader, L> {
        LeaseReader::new(
            self.inner.reader(),
            self.cleanup.lease.clone(),
            self.cleanup.binding.clone(),
        )
    }

    delegate::delegate! {
        to self.inner {
            fn raw_write_handle(&self) -> RawWriteHandle;
            fn write_at(&self, offset: u64, data: &[u8]) -> StorageResult<()>;
        }
    }
}

impl<R, L> ReadSide for LeaseReader<R, L>
where
    R: ReadSide,
    L: Send + Sync + Clone + 'static,
{
    type Writer = LeaseWriter<R::Writer, L>;

    fn reactivate(self) -> StorageResult<LeaseWriter<R::Writer, L>> {
        let writer_inner = self.inner.reactivate()?;
        if let Some(live) = &self.binding.live {
            live.set(AssetResourceState::Active);
        }
        Ok(LeaseWriter::new(writer_inner, self.lease, self.binding))
    }

    delegate::delegate! {
        to self.inner {
            fn read_at(&self, offset: u64, buf: &mut [u8]) -> StorageResult<usize>;
            fn read_inflight_at(&self, offset: u64, buf: &mut [u8]) -> StorageResult<usize>;
            fn wait_range(&self, range: Range<u64>) -> StorageResult<WaitOutcome>;
            fn wait_range_with_cancel(
                &self,
                range: Range<u64>,
                cancel: &CancelToken,
            ) -> StorageResult<WaitOutcome>;
            fn path(&self) -> Option<&Path>;
            fn len(&self) -> Option<u64>;
            fn status(&self) -> ResourceStatus;
            fn contains_range(&self, range: Range<u64>) -> bool;
            fn next_gap(&self, from: u64, limit: u64) -> Option<Range<u64>>;
        }
    }
}
