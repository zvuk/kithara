use std::{any::Any, fmt};

use kithara_assets::{AssetReader, ResourceKey, ResourceLease, WriterHandle};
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
pub struct FileReservation<S: HasPool<u8> + Send + Sync + 'static>(Arc<Mutex<ReservedFile<S>>>);

struct ReservedFile<S: HasPool<u8> + Send + Sync + 'static> {
    /// Storage identity the claimed session lives under.
    key: ResourceKey,
    coord: Arc<FileCoord>,
    /// The file bus of the session this reservation claims.
    bus: EventBus,
    attachment: Option<FileAttachment<S>>,
}

impl<S: HasPool<u8> + Send + Sync + 'static> FileReservation<S> {
    pub(crate) fn new(
        key: ResourceKey,
        coord: Arc<FileCoord>,
        bus: EventBus,
        attachment: FileAttachment<S>,
    ) -> Self {
        Self(Arc::new(Mutex::new(ReservedFile {
            key,
            coord,
            bus,
            attachment: Some(attachment),
        })))
    }

    /// Opaque session context attached when the pending file session was created.
    #[must_use]
    pub fn context(&self) -> Option<Arc<dyn Any + Send + Sync>> {
        self.0
            .lock()
            .attachment
            .as_ref()
            .and_then(|(_, lease, _)| lease.context())
    }

    /// Fails the reserved session the way its own first fetch fails: `reason`
    /// and its typed cause reach every lease sharing the resource, and the
    /// file bus carries the failure once.
    pub fn fail(&self, reason: FileIoError) {
        let reserved = self.0.lock();
        let Some((_, _, Some(writer))) = &reserved.attachment else {
            return;
        };
        crate::session::fail_epoch(&writer.epoch(), &reserved.bus, reason);
    }

    /// Whether this reservation owns the network producer role.
    #[must_use]
    pub fn is_writer(&self) -> bool {
        self.0
            .lock()
            .attachment
            .as_ref()
            .is_some_and(|(_, _, writer)| writer.is_some())
    }

    pub(crate) fn take(&self) -> Option<ClaimedFile<S>> {
        let mut reserved = self.0.lock();
        let attachment = reserved.attachment.take()?;
        Some(ClaimedFile {
            key: reserved.key.clone(),
            coord: Arc::clone(&reserved.coord),
            attachment,
        })
    }
}

/// Dropping a reservation that still holds a writer fails the writer's epoch
/// so HLS, detection failure and cancellation terminate any joined file
/// readers instead of leaving them waiting for unproduced bytes.
impl<S: HasPool<u8> + Send + Sync + 'static> Drop for ReservedFile<S> {
    fn drop(&mut self) {
        if let Some((_, _, Some(writer))) = &self.attachment
            && let Some(Err(error)) = writer
                .epoch()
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
