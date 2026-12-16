#![forbid(unsafe_code)]

use std::{error::Error as StdError, io::Error as IoError};

use dashmap::mapref::entry::Entry;
use kithara_platform::sync::Arc;
use kithara_storage::StorageError;

use super::{PendingResource, SessionPhase};
use crate::{
    error::{AssetsError, AssetsResult},
    layout::ResourceKey,
};

pub(crate) type RemoveResource = Arc<dyn Fn(&ResourceKey) -> AssetsResult<()> + Send + Sync>;

/// Typed source retained when a pending acquisition cannot remove its resource.
#[derive(Clone, Debug, derive_more::Display)]
#[doc(hidden)]
#[display("pending resource cleanup failed for {key:?}: {source}")]
pub struct PendingResourceCleanupError {
    source: Arc<AssetsError>,
    key: ResourceKey,
}

impl PendingResourceCleanupError {
    pub(super) fn new(key: ResourceKey, source: AssetsError) -> Self {
        Self {
            key,
            source: Arc::new(source),
        }
    }

    /// Resource whose terminal cleanup failed.
    #[must_use]
    pub const fn key(&self) -> &ResourceKey {
        &self.key
    }
}

impl From<&PendingResourceCleanupError> for AssetsError {
    fn from(error: &PendingResourceCleanupError) -> Self {
        Self::Storage(StorageError::Io(IoError::other(error.clone())))
    }
}

impl StdError for PendingResourceCleanupError {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        Some(self.source.as_ref())
    }
}

impl<S> PendingResource<S> {
    /// End the session: release its handles, remove the backing resource, and
    /// wake whoever still waits on it. The caller holds the session's slot
    /// entry and must not hold its state lock.
    pub(in crate::index) fn finish(
        &self,
        key: &ResourceKey,
        entry: Entry<'_, ResourceKey, Arc<Self>>,
    ) {
        let mut state = self.state.lock();
        state.phase = SessionPhase::Finishing;
        let writer = state.writer.take();
        let reader = state.reader.take();
        let wakers = state.terminal_wakers();
        drop(state);

        drop(writer);
        drop(reader);
        match (self.remove)(key) {
            Ok(()) => {
                if let Entry::Occupied(occupied) = entry {
                    occupied.remove();
                }
            }
            Err(source) => {
                let error = self.record_cleanup_failure(key, source);
                drop(entry);
                tracing::warn!(
                    %error,
                    key = ?key,
                    "pending resource cleanup failed"
                );
            }
        }
        self.writer_cancel.cancel();
        for waker in wakers {
            waker.wake();
        }
    }

    /// Whether a writer left this session and no successor attached since.
    pub(in crate::index) fn is_retained(&self) -> bool {
        let state = self.state.lock();
        state.retained && state.entries.is_empty() && matches!(state.phase, SessionPhase::Active)
    }

    pub(super) fn record_cleanup_failure(
        &self,
        key: &ResourceKey,
        source: AssetsError,
    ) -> AssetsError {
        let failure = PendingResourceCleanupError::new(key.clone(), source);
        let public = AssetsError::from(&failure);
        self.state.lock().phase = SessionPhase::CleanupFailed(failure);
        public
    }
}
