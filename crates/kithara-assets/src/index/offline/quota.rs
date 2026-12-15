use std::collections::BTreeMap;

use super::core::{OfflinePinRecord, OfflineState};
use crate::{error::AssetsError, index::AvailabilityIndex, layout::ResourceKey};

/// Transient quota calculation over one snapshot of each protected root.
/// Stored bytes are charged once; identical resource sets share their largest
/// outstanding reservation. Unscoped outstanding reservations remain independent.
struct RootBudget {
    present: BTreeMap<String, u64>,
    pending: BTreeMap<Vec<String>, u128>,
    unscoped: u128,
}

impl RootBudget {
    fn add(&mut self, record: &OfflinePinRecord) {
        let mut resources = record.required_resources.clone();
        resources.sort_unstable();
        resources.dedup();
        if resources.is_empty() {
            let covered: u128 = self.present.values().map(|bytes| u128::from(*bytes)).sum();
            self.unscoped += u128::from(record.state.reserved_bytes()).saturating_sub(covered);
            return;
        }
        let covered: u128 = resources
            .iter()
            .filter_map(|path| self.present.get(path))
            .map(|bytes| u128::from(*bytes))
            .sum();
        let pending = u128::from(record.state.reserved_bytes()).saturating_sub(covered);
        self.pending
            .entry(resources)
            .and_modify(|held| *held = (*held).max(pending))
            .or_insert(pending);
    }

    fn charged(&self) -> u128 {
        self.present
            .values()
            .map(|bytes| u128::from(*bytes))
            .chain(self.pending.values().copied())
            .sum::<u128>()
            + self.unscoped
    }
}

fn reserve_record(
    roots: &mut BTreeMap<String, RootBudget>,
    record: &OfflinePinRecord,
    availability: &AvailabilityIndex,
) {
    roots
        .entry(record.asset_root.clone())
        .or_insert_with(|| RootBudget {
            present: availability.offline_resource_bytes(&record.asset_root),
            pending: BTreeMap::new(),
            unscoped: 0,
        })
        .add(record);
}

pub(super) fn quota_block(
    state: &OfflineState,
    quota: Option<u64>,
    next: &OfflinePinRecord,
    availability: &AvailabilityIndex,
) -> Option<AssetsError> {
    let quota = quota?;
    let mut roots = BTreeMap::new();
    for record in state
        .entries
        .values()
        .filter(|record| record.key != next.key)
    {
        reserve_record(&mut roots, record, availability);
    }
    let retained: u128 = roots.values().map(RootBudget::charged).sum();
    reserve_record(&mut roots, next, availability);
    let required: u128 = roots.values().map(RootBudget::charged).sum();
    quota_error(required, retained, quota)
}

fn quota_error(required: u128, retained: u128, quota: u64) -> Option<AssetsError> {
    if required <= u128::from(quota) {
        return None;
    }
    Some(AssetsError::OfflineQuotaExceeded {
        required: u64::try_from(required.saturating_sub(retained)).unwrap_or(u64::MAX),
        available: quota.saturating_sub(u64::try_from(retained).unwrap_or(u64::MAX)),
        quota,
    })
}

/// Apply one proposed resource extent to the same frozen root snapshots.
pub(super) fn growth_block(
    state: &OfflineState,
    quota: u64,
    key: &ResourceKey,
    bytes: u64,
    availability: &AvailabilityIndex,
) -> Option<AssetsError> {
    let root_name = key.asset_root()?;
    let path = key.rel_path()?;
    let mut roots = BTreeMap::new();
    for record in state.entries.values() {
        reserve_record(&mut roots, record, availability);
    }
    let retained = roots.values().map(RootBudget::charged).sum();
    let root = roots.get_mut(root_name)?;
    root.present.insert(path.to_owned(), bytes);
    root.pending.clear();
    root.unscoped = 0;
    for record in state
        .entries
        .values()
        .filter(|record| record.asset_root == root_name)
    {
        root.add(record);
    }
    let required = roots.values().map(RootBudget::charged).sum();
    quota_error(required, retained, quota)
}
