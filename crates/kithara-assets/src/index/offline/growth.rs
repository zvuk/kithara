use std::{io::Error, ops::Range};

use kithara_storage::{StorageError, StorageResult};

use super::{core::OfflinePinIndex, quota::growth_block};
use crate::{error::AssetsError, index::AvailabilityIndex, layout::ResourceKey};

/// The byte extent a write or commit would make available.
pub(crate) enum WriteChange {
    Write(Range<u64>),
    Commit(Option<u64>),
}

impl WriteChange {
    fn projected_bytes(
        &self,
        key: &ResourceKey,
        availability: &AvailabilityIndex,
    ) -> StorageResult<u64> {
        match self {
            Self::Write(range) => {
                let mut ranges = availability.available_ranges(key);
                if !range.is_empty() {
                    ranges.insert(range.clone());
                }
                Ok(ranges.iter().map(|range| range.end - range.start).sum())
            }
            Self::Commit(Some(len)) => Ok(*len),
            Self::Commit(None) => Err(StorageError::Failed(
                "offline quota requires an explicit committed length".to_owned(),
            )),
        }
    }
}

impl OfflinePinIndex {
    /// Serialize protected payload growth with pin admission and publication.
    /// The operation records availability before releasing the publication lock.
    pub(crate) fn with_write_permit<T>(
        &self,
        key: &ResourceKey,
        change: &WriteChange,
        quota: Option<u64>,
        availability: &AvailabilityIndex,
        operation: impl FnOnce() -> StorageResult<T>,
    ) -> StorageResult<T> {
        let publication = self.inner.publication_guard();
        {
            let state = self.inner.state.lock();
            if let Some(reason) = state.corrupt.clone() {
                return Err(Error::other(AssetsError::CorruptOfflineManifest { reason }).into());
            }
            if let Some(quota) = quota
                && state
                    .entries
                    .values()
                    .any(|record| Some(record.asset_root.as_str()) == key.asset_root())
            {
                let bytes = change.projected_bytes(key, availability)?;
                if let Some(error) = growth_block(&state, quota, key, bytes, availability) {
                    return Err(Error::other(error).into());
                }
            }
        }
        let result = operation();
        drop(publication);
        result
    }
}
