#![forbid(unsafe_code)]

use std::collections::{BTreeMap, HashSet};

use kithara_platform::sync::{Arc, Mutex};

use crate::{
    consts::MISSING_OFFLINE_PAYLOAD,
    error::{AssetsError, AssetsResult},
    index::{
        AvailabilityIndex,
        persistence::{FlushHub, Flushable, IndexCell, IndexState},
    },
};

/// Durable identity of one user offline pin.
///
/// `source_identity` is the canonical layout identity. `variant` selects a
/// quality rendition when several share that identity. Playback leases in
/// `PinsIndex` are a different set.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct OfflinePinKey {
    pub source_identity: String,
    pub variant: Option<String>,
}

/// Lifecycle of one durable offline pin.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OfflinePinState {
    Downloading { bytes: u64, total: Option<u64> },
    AvailableOffline { bytes: u64 },
    Failed { reason: String },
}

impl OfflinePinState {
    /// Bytes reserved against `offline_quota_bytes`.
    ///
    /// A known `total` reserves that target. An unknown total reserves the
    /// committed `bytes`, which the download manager advances before writing
    /// more. Failed pins retain their verified stored-byte accounting.
    pub(crate) fn reserved_bytes(&self) -> u64 {
        match self {
            Self::Downloading { bytes, total } => total.unwrap_or(*bytes).max(*bytes),
            Self::AvailableOffline { bytes } => *bytes,
            Self::Failed { .. } => 0,
        }
    }
}

/// One durable offline pin and the asset root it protects.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OfflinePinRecord {
    pub key: OfflinePinKey,
    pub asset_root: String,
    pub state: OfflinePinState,
    pub required_resources: Vec<String>,
}

#[derive(Clone, Debug, Default)]
pub(super) struct OfflineState {
    pub(super) corrupt: Option<String>,
    pub(super) entries: BTreeMap<OfflinePinKey, OfflinePinRecord>,
}

impl IndexState for Mutex<OfflineState> {
    const NAME: &'static str = "offline_pins";
}

/// Durable offline-pin manifest. Ephemeral on the memory backend.
///
/// Mutations publish under the index publication lock and roll the in-memory
/// map back if that publish fails, so callers never observe a pin the disk
/// does not hold.
#[derive(Clone)]
pub(crate) struct OfflinePinIndex {
    pub(super) inner: Arc<IndexCell<Mutex<OfflineState>>>,
}

impl std::fmt::Debug for OfflinePinIndex {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OfflinePinIndex")
            .field("len", &self.inner.state.lock().entries.len())
            .field("corrupt", &self.inner.state.lock().corrupt.is_some())
            .finish()
    }
}

impl OfflinePinIndex {
    pub(crate) fn ephemeral() -> Self {
        Self {
            inner: Arc::new(IndexCell::new(Mutex::new(OfflineState::default()))),
        }
    }

    pub(crate) fn attach_to(&self, hub: &Arc<FlushHub>) {
        self.inner.attach_to(hub);
    }

    pub(crate) fn corruption(&self) -> Option<String> {
        let _guard = self.inner.publication_guard();
        self.inner.state.lock().corrupt.clone()
    }

    pub(crate) fn get(&self, key: &OfflinePinKey) -> Option<OfflinePinRecord> {
        let _guard = self.inner.publication_guard();
        self.inner.state.lock().entries.get(key).cloned()
    }

    pub(crate) fn list(&self) -> Vec<OfflinePinRecord> {
        let _guard = self.inner.publication_guard();
        self.inner.state.lock().entries.values().cloned().collect()
    }

    pub(crate) fn pinned_roots(&self) -> HashSet<String> {
        let _guard = self.inner.publication_guard();
        self.inner
            .state
            .lock()
            .entries
            .values()
            .map(|record| record.asset_root.clone())
            .collect()
    }

    pub(crate) fn pins_root(&self, asset_root: &str) -> bool {
        let _guard = self.inner.publication_guard();
        self.root_is_pinned(asset_root)
    }

    /// Insert or replace `record`, refusing when the offline quota would overflow.
    ///
    /// # Errors
    ///
    /// `CorruptOfflineManifest` when the on-disk manifest could not be read.
    /// `OfflineQuotaExceeded` when the reservation does not fit.
    /// `Io` when the durable publish fails; the previous map stays in memory.
    pub(crate) fn pin(
        &self,
        record: OfflinePinRecord,
        quota: Option<u64>,
        availability: &AvailabilityIndex,
    ) -> AssetsResult<()> {
        self.upsert(record, quota, true, availability)
    }

    /// Replace an existing pin. Unknown totals grow through this call before
    /// the download manager writes the next range.
    ///
    /// # Errors
    ///
    /// `InvalidKey` when `record.key` is not pinned. Other errors match [`Self::pin`].
    pub(crate) fn update(
        &self,
        record: OfflinePinRecord,
        quota: Option<u64>,
        availability: &AvailabilityIndex,
    ) -> AssetsResult<()> {
        self.upsert(record, quota, false, availability)
    }

    /// Remove a pin. `Ok(None)` when it was already absent.
    ///
    /// # Errors
    ///
    /// See [`Self::pin`]. A failed publish leaves the pin in place.
    pub(crate) fn unpin(&self, key: &OfflinePinKey) -> AssetsResult<Option<OfflinePinRecord>> {
        let mut removed = None;
        self.commit(|state| {
            removed = state.entries.remove(key);
            Ok(removed.is_some())
        })?;
        Ok(removed)
    }

    /// Align hydrated records with committed availability. A failed publish
    /// restores the hydrated records.
    ///
    /// # Errors
    ///
    /// See [`Self::pin`].
    pub(crate) fn reconcile(&self, availability: &AvailabilityIndex) -> AssetsResult<()> {
        self.commit(|state| {
            let mut changed = false;
            for record in state.entries.values_mut() {
                let next = reconciled(record, availability);
                if next != record.state {
                    record.state = next;
                    changed = true;
                }
            }
            Ok(changed)
        })
    }

    /// Run `delete` only when `asset_root` is not offline-pinned.
    ///
    /// The publication lock is held across the check and `delete`, so a pin
    /// that is mid-publish cannot lose its root to a stale eviction snapshot.
    ///
    /// # Errors
    ///
    /// Returns the error from `delete`. A protected root returns `Ok(())`.
    pub(crate) fn with_deletion_permit(
        &self,
        asset_root: &str,
        delete: impl FnOnce() -> AssetsResult<()>,
    ) -> AssetsResult<()> {
        let _guard = self.inner.publication_guard();
        if let Some(reason) = self.inner.state.lock().corrupt.clone() {
            return Err(AssetsError::CorruptOfflineManifest { reason });
        }
        if self.root_is_pinned(asset_root) {
            return Ok(());
        }
        delete()
    }

    /// Keep recovery safe and observable when its durable publication fails.
    pub(crate) fn recovery_failed(&self, availability: &AvailabilityIndex, reason: String) {
        let _guard = self.inner.publication_guard();
        let mut state = self.inner.state.lock();
        state.corrupt = Some(reason);
        for record in state.entries.values_mut() {
            record.state = reconciled(record, availability);
        }
    }

    fn root_is_pinned(&self, asset_root: &str) -> bool {
        self.inner
            .state
            .lock()
            .entries
            .values()
            .any(|record| record.asset_root == asset_root)
    }

    fn upsert(
        &self,
        record: OfflinePinRecord,
        quota: Option<u64>,
        create: bool,
        availability: &AvailabilityIndex,
    ) -> AssetsResult<()> {
        validate_record(&record)?;
        self.commit(|state| {
            let old = state.entries.get(&record.key).cloned();
            if !create && old.is_none() {
                return Err(AssetsError::InvalidKey);
            }
            if let Some(error) = quota_block(state, quota, &record, availability) {
                return Err(error);
            }
            let changed = old.as_ref() != Some(&record);
            state.entries.insert(record.key.clone(), record);
            Ok(changed)
        })
    }

    fn commit(
        &self,
        change: impl FnOnce(&mut OfflineState) -> AssetsResult<bool>,
    ) -> AssetsResult<()> {
        let _guard = self.inner.publication_guard();
        let previous = {
            let mut state = self.inner.state.lock();
            if let Some(reason) = state.corrupt.clone() {
                drop(state);
                return Err(AssetsError::CorruptOfflineManifest { reason });
            }
            let previous = state.clone();
            match change(&mut state) {
                Ok(true) => previous,
                Ok(false) => {
                    drop(state);
                    return Ok(());
                }
                Err(error) => {
                    *state = previous;
                    drop(state);
                    return Err(error);
                }
            }
        };
        if let Err(error) = publish_durable(&self.inner) {
            *self.inner.state.lock() = previous;
            return Err(error);
        }
        Ok(())
    }
}

fn publish_durable(cell: &IndexCell<Mutex<OfflineState>>) -> AssetsResult<()> {
    Flushable::flush_durable(cell)
}

fn quota_block(
    state: &OfflineState,
    quota: Option<u64>,
    next: &OfflinePinRecord,
    availability: &AvailabilityIndex,
) -> Option<AssetsError> {
    let quota = quota?;
    let reservation = |record: &OfflinePinRecord| {
        record
            .state
            .reserved_bytes()
            .max(availability.offline_bytes(&record.asset_root, &[]))
    };
    let retained = state
        .entries
        .values()
        .filter(|record| record.key != next.key)
        .map(reservation)
        .fold(0u64, u64::saturating_add);
    let new_bytes = reservation(next);
    if new_bytes <= quota.saturating_sub(retained) && retained <= quota {
        return None;
    }
    Some(AssetsError::OfflineQuotaExceeded {
        required: new_bytes,
        available: quota.saturating_sub(retained),
        quota,
    })
}

pub(super) fn validate_record(record: &OfflinePinRecord) -> AssetsResult<()> {
    crate::layout::validate_root(&record.asset_root)?;
    for path in &record.required_resources {
        crate::layout::validate_path(path)?;
    }
    Ok(())
}

fn reconciled(record: &OfflinePinRecord, availability: &AvailabilityIndex) -> OfflinePinState {
    match &record.state {
        OfflinePinState::AvailableOffline { bytes } => {
            if availability.offline_payload_missing(&record.asset_root, &record.required_resources)
            {
                OfflinePinState::Failed {
                    reason: MISSING_OFFLINE_PAYLOAD.to_string(),
                }
            } else {
                OfflinePinState::AvailableOffline { bytes: *bytes }
            }
        }
        OfflinePinState::Downloading { total, .. } => OfflinePinState::Downloading {
            bytes: availability
                .verified_committed_bytes(&record.asset_root, &record.required_resources),
            total: *total,
        },
        OfflinePinState::Failed { reason } => OfflinePinState::Failed {
            reason: reason.clone(),
        },
    }
}
