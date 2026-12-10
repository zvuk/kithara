//! Host capacity accounting: what the configured targets actually cost.
//!
//! A target is a logical budget and the volume pays physical bytes. A
//! content-addressed store keeps each blob once while every entry claims it,
//! a sparse or cloned file is larger in every listing than it is on disk, and
//! the same blocks can be counted under two paths. So the two views are
//! measured apart and never inferred from one another: a logical target
//! proves no physical capacity. A value no measurement reported stays unknown
//! rather than reading as zero, and the bytes active work holds stay counted
//! against every ceiling instead of being excused from it.

use serde_json::Value;

/// One measured budget or store, in bytes, as its owner measured it.
///
/// Unknown stays unknown: a field is `None` when no measurement reported it,
/// and it must not be read as zero. `reclaimable_bytes` is what eviction may
/// still free from the physical bytes, so it is unknown whenever either side
/// of that subtraction is.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct Accounting {
    /// What the host profile lets this hold, when one names it.
    pub(crate) configured_target_bytes: Option<u64>,
    /// What the volume pays for it after blob sharing and holes.
    pub(crate) physical_bytes: Option<u64>,
    /// What its entries claim without that sharing.
    pub(crate) logical_bytes: Option<u64>,
    /// What active work holds and eviction keeps.
    pub(crate) protected_bytes: Option<u64>,
    /// What eviction may still free from it.
    pub(crate) reclaimable_bytes: Option<u64>,
}

/// One local compiler store's accounting, named by the cache scope it keeps.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct StoreAccounting {
    pub(crate) scope: String,
    pub(crate) accounting: Accounting,
}

/// Project one `kache stats --json` observation of a local store.
///
/// The limit and the physical usage are the store's own numbers. The logical
/// sum is what its entries claim before blob sharing, and the protected bytes
/// are what its latest collection held. Every value the observation leaves
/// out stays unknown, and a store the observation reports as errored
/// contributes no logical sum at all.
pub(crate) fn store_accounting(stats: &Value) -> Accounting {
    let physical = stats["disk"]["store_bytes"].as_u64();
    let protected = stats["gc"]["bytes_held"].as_u64();
    let logical = stats["stores"].as_array().and_then(|stores| {
        let sizes = stores
            .iter()
            .filter(|store| store["error"].is_null())
            .map(|store| store["blob_stats"]["total_logical_size"].as_u64())
            .collect::<Option<Vec<u64>>>()?;
        (!sizes.is_empty()).then(|| sizes.into_iter().fold(0_u64, u64::saturating_add))
    });
    Accounting {
        configured_target_bytes: stats["disk"]["store_limit_bytes"].as_u64(),
        physical_bytes: physical,
        logical_bytes: logical,
        protected_bytes: protected,
        reclaimable_bytes: match (physical, protected) {
            (Some(physical), Some(protected)) => Some(physical.saturating_sub(protected)),
            _ => None,
        },
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    /// Unknown is not zero. A zero would read as "this measures nothing"
    /// everywhere the accounting is recorded, while the truth is that no
    /// measurement reported it.
    #[test]
    fn values_the_observation_never_reported_stay_unknown() {
        let accounting = store_accounting(&json!({"disk": {}, "gc": {}, "stores": []}));

        assert_eq!(accounting, Accounting::default());
    }

    /// The logical sum is what the entries claim before blob sharing. A store
    /// that reported no blob sizes is not a store whose entries claim nothing.
    #[test]
    fn a_store_reporting_no_blob_sizes_keeps_the_logical_sum_unknown() {
        let accounting = store_accounting(&json!({"disk": {}, "stores": [{"blob_stats": {}}]}));

        assert_eq!(accounting.logical_bytes, None);
    }

    /// The store states its target, the physical bytes it pays, and the
    /// bytes active work holds; what eviction may free is the rest of the
    /// physical bytes, and the logical sum stays its own number so no reader
    /// mistakes one for capacity.
    #[test]
    fn reclaimable_bytes_keep_the_bytes_active_work_holds() {
        let accounting = store_accounting(&json!({
            "disk": {"store_bytes": 100, "store_limit_bytes": 500},
            "gc": {"bytes_held": 30},
            "stores": [{"error": null, "blob_stats": {"total_logical_size": 130}}],
        }));

        assert_eq!(accounting.configured_target_bytes, Some(500));
        assert_eq!(accounting.physical_bytes, Some(100));
        assert_eq!(accounting.logical_bytes, Some(130));
        assert_eq!(accounting.protected_bytes, Some(30));
        assert_eq!(accounting.reclaimable_bytes, Some(70));
    }

    /// What eviction may free cannot be known from physical bytes alone: the
    /// protected share it subtracts has to be measured too.
    #[test]
    fn reclaimable_bytes_stay_unknown_alongside_unknown_protected_bytes() {
        let accounting = store_accounting(&json!({"disk": {"store_bytes": 100}}));

        assert_eq!(accounting.physical_bytes, Some(100));
        assert_eq!(accounting.reclaimable_bytes, None);
    }

    /// A store the observation reports as errored speaks for nothing, so its
    /// logical sum is unknown even though another store's would have summed.
    #[test]
    fn a_store_that_errored_contributes_no_logical_sum() {
        let accounting = store_accounting(&json!({
            "disk": {"store_bytes": 100, "store_limit_bytes": 500},
            "gc": {"bytes_held": 30},
            "stores": [{"error": "locked", "blob_stats": {"total_logical_size": 130}}],
        }));

        assert_eq!(accounting.logical_bytes, None);
        assert_eq!(accounting.reclaimable_bytes, Some(70));
    }
}
