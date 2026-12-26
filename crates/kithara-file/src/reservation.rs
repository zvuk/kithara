use std::{any::Any, fmt};

use kithara_assets::{AssetReader, ResourceKey, ResourceLease, WriterEpoch, WriterHandle};
use kithara_bufpool::HasPool;
use kithara_events::EventBus;
use kithara_platform::sync::{Arc, Mutex};

use crate::{FileIoError, coord::FileCoord};

pub(crate) type FileAttachment<S> = (AssetReader<S>, ResourceLease<S>, Option<WriterHandle<S>>);

/// The session a reservation transfers to the file stream that takes it.
pub(crate) struct ClaimedFile<S: HasPool<u8> + Send + Sync + 'static> {
    /// Storage identity the session was claimed under.
    pub(crate) key: ResourceKey,
    pub(crate) coord: Arc<FileCoord>,
    pub(crate) attachment: FileAttachment<S>,
}

/// One-shot transfer of a file session claimed before protocol detection.
/// Clones share the same attachment and never duplicate writer ownership.
#[derive_where::derive_where(Clone; S: HasPool<u8> + Send + Sync + 'static)]
pub struct FileReservation<S: HasPool<u8> + Send + Sync + 'static>(Arc<ReservedFile<S>>);

struct ReservedFile<S: HasPool<u8> + Send + Sync + 'static> {
    /// Storage identity the claimed session lives under.
    key: ResourceKey,
    coord: Arc<FileCoord>,
    /// The file bus of the session this reservation claims.
    bus: EventBus,
    attachment: Mutex<Option<FileAttachment<S>>>,
}

impl<S: HasPool<u8> + Send + Sync + 'static> FileReservation<S> {
    pub(crate) fn new(
        key: ResourceKey,
        coord: Arc<FileCoord>,
        bus: EventBus,
        attachment: FileAttachment<S>,
    ) -> Self {
        Self(Arc::new(ReservedFile {
            key,
            coord,
            bus,
            attachment: Mutex::new(Some(attachment)),
        }))
    }

    /// Opaque session context attached when the pending file session was created.
    #[must_use]
    pub fn context(&self) -> Option<Arc<dyn Any + Send + Sync>> {
        self.0
            .attachment
            .lock()
            .as_ref()
            .and_then(|(_, lease, _)| lease.context())
    }

    /// Fails the reserved session like its first fetch fails. `reason` and its
    /// typed cause reach every lease, and the bus emits once.
    pub fn fail(&self, reason: FileIoError) {
        if let Some(epoch) = self.0.writer_epoch() {
            crate::session::fail_epoch(&epoch, &self.0.bus, reason);
        }
    }

    /// Whether this reservation owns the network producer role.
    #[must_use]
    pub fn is_writer(&self) -> bool {
        self.0
            .attachment
            .lock()
            .as_ref()
            .is_some_and(|(_, _, writer)| writer.is_some())
    }

    pub(crate) fn take(&self) -> Option<ClaimedFile<S>> {
        let reserved = &self.0;
        let attachment = reserved.attachment.lock().take()?;
        Some(ClaimedFile {
            key: reserved.key.clone(),
            coord: Arc::clone(&reserved.coord),
            attachment,
        })
    }
}

impl<S: HasPool<u8> + Send + Sync + 'static> ReservedFile<S> {
    fn writer_epoch(&self) -> Option<WriterEpoch<S>> {
        self.attachment
            .lock()
            .as_ref()
            .and_then(|(_, _, writer)| writer.as_ref().map(WriterHandle::epoch))
    }
}

/// Dropping a reservation with a live writer fails its epoch. HLS, detection
/// failure, and cancellation then stop joined readers instead of stalling.
impl<S: HasPool<u8> + Send + Sync + 'static> Drop for ReservedFile<S> {
    fn drop(&mut self) {
        if let Some(epoch) = self.writer_epoch()
            && let Some(Err(error)) = epoch
                .fail("file protocol detection did not select a file".to_owned())
                .current()
        {
            tracing::warn!(%error, "failed to release protocol detection reservation");
        }
    }
}

impl<S: HasPool<u8> + Send + Sync + 'static> fmt::Debug for FileReservation<S> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("FileReservation")
            .finish_non_exhaustive()
    }
}
