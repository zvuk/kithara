use serde_json::Value;

/// Measured bytes; `None` means unmeasured (never treat as zero).
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct Accounting {
    pub(crate) configured_target_bytes: Option<u64>,
    pub(crate) physical_bytes: Option<u64>,
    pub(crate) logical_bytes: Option<u64>,
    pub(crate) protected_bytes: Option<u64>,
    pub(crate) reclaimable_bytes: Option<u64>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct StoreAccounting {
    pub(crate) scope: String,
    pub(crate) accounting: Accounting,
}

/// Projects `kache stats --json`; errored stores contribute no logical sum.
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

    #[test]
    fn values_the_observation_never_reported_stay_unknown() {
        let accounting = store_accounting(&json!({"disk": {}, "gc": {}, "stores": []}));

        assert_eq!(accounting, Accounting::default());
    }

    #[test]
    fn a_store_reporting_no_blob_sizes_keeps_the_logical_sum_unknown() {
        let accounting = store_accounting(&json!({"disk": {}, "stores": [{"blob_stats": {}}]}));

        assert_eq!(accounting.logical_bytes, None);
    }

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

    #[test]
    fn reclaimable_bytes_stay_unknown_alongside_unknown_protected_bytes() {
        let accounting = store_accounting(&json!({"disk": {"store_bytes": 100}}));

        assert_eq!(accounting.physical_bytes, Some(100));
        assert_eq!(accounting.reclaimable_bytes, None);
    }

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
