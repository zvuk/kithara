#![forbid(unsafe_code)]

use std::collections::{HashMap, HashSet};

use super::core::EvictConfig;

#[derive(Clone, Debug, Default)]
pub(super) struct LruState {
    by_root: HashMap<String, LruEntry>,
    clock: u64,
}

impl LruState {
    pub(super) fn eviction_candidates(
        &self,
        cfg: &EvictConfig,
        pinned: &HashSet<String>,
        offline_excluded: &HashSet<String>,
    ) -> Vec<String> {
        let max_assets = cfg.max_assets;
        let max_bytes = cfg.max_bytes;

        if max_assets.is_none() && max_bytes.is_none() {
            return Vec::new();
        }

        let (total_assets, total_bytes) = self.streaming_usage(offline_excluded);

        if max_assets.is_none_or(|max| total_assets <= max)
            && max_bytes.is_none_or(|max| total_bytes <= max)
        {
            return Vec::new();
        }

        let mut candidates: Vec<_> = self.by_root.iter().collect();
        candidates.sort_by_key(|(_, e)| e.last_touch);

        let within_limits = |assets: usize, bytes: u64| {
            max_assets.is_none_or(|max| assets <= max) && max_bytes.is_none_or(|max| bytes <= max)
        };

        candidates
            .into_iter()
            .filter(|(root, _)| !pinned.contains(*root) && !offline_excluded.contains(*root))
            .scan(
                (total_assets, total_bytes, false),
                |(assets, bytes, done), (root, entry)| {
                    if *done {
                        return None;
                    }
                    *assets = assets.saturating_sub(1);
                    *bytes = bytes.saturating_sub(entry.bytes.unwrap_or(0));
                    *done = within_limits(*assets, *bytes);
                    Some(root.clone())
                },
            )
            .collect()
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(super) fn roots(&self) -> Vec<String> {
        self.by_root.keys().cloned().collect()
    }

    pub(super) fn streaming_usage(&self, offline_excluded: &HashSet<String>) -> (usize, u64) {
        let mut total_assets = 0usize;
        let mut total_bytes = 0u64;
        for (root, entry) in &self.by_root {
            if offline_excluded.contains(root) {
                continue;
            }
            total_assets += 1;
            total_bytes = total_bytes.saturating_add(entry.bytes.unwrap_or(0));
        }
        (total_assets, total_bytes)
    }

    pub(super) fn total_bytes(&self) -> u64 {
        self.by_root.values().filter_map(|e| e.bytes).sum()
    }

    pub(super) fn touch(&mut self, asset_root: &str, bytes_hint: Option<u64>) -> bool {
        self.clock = self.clock.saturating_add(1);

        if let Some(e) = self.by_root.get_mut(asset_root) {
            e.last_touch = self.clock;
            if bytes_hint.is_some() {
                e.bytes = bytes_hint;
            }
            false
        } else {
            self.by_root.insert(
                asset_root.to_string(),
                LruEntry {
                    last_touch: self.clock,
                    bytes: bytes_hint,
                },
            );
            true
        }
    }

    /// Returns `true` if the entry exists and `bytes` changed.
    /// Does NOT touch the clock - recency stays exactly where it was.
    pub(super) fn update_bytes(&mut self, asset_root: &str, bytes: u64) -> bool {
        let Some(entry) = self.by_root.get_mut(asset_root) else {
            return false;
        };
        if entry.bytes == Some(bytes) {
            return false;
        }
        entry.bytes = Some(bytes);
        true
    }

    delegate::delegate! {
        to self.by_root {
            pub(super) fn contains_key(&self, key: &str) -> bool;
            pub(super) fn len(&self) -> usize;
            #[expr($.is_some())]
            pub(super) fn remove(&mut self, asset_root: &str) -> bool;
        }
    }
}

#[derive(Clone, Debug)]
struct LruEntry {
    bytes: Option<u64>,
    last_touch: u64,
}

#[cfg(not(target_arch = "wasm32"))]
mod native {
    use std::collections::{BTreeMap, HashMap};

    use super::{LruEntry, LruState};
    use crate::index::schema::{LruEntryFile, LruIndexFile};

    impl From<&LruState> for LruIndexFile {
        fn from(state: &LruState) -> Self {
            let mut entries = BTreeMap::new();
            for (root, entry) in &state.by_root {
                entries.insert(
                    root.clone(),
                    LruEntryFile {
                        last_touch: entry.last_touch,
                        bytes: entry.bytes,
                    },
                );
            }
            Self {
                entries,
                version: 1,
                clock: state.clock,
            }
        }
    }

    impl From<LruIndexFile> for LruState {
        fn from(file: LruIndexFile) -> Self {
            let mut by_root = HashMap::new();
            for (root, entry) in file.entries {
                by_root.insert(
                    root,
                    LruEntry {
                        last_touch: entry.last_touch,
                        bytes: entry.bytes,
                    },
                );
            }

            Self {
                by_root,
                clock: file.clock,
            }
        }
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use std::collections::HashSet;

    use kithara_test_utils::kithara;

    use super::{EvictConfig, LruState};

    #[kithara::test(timeout(Quick))]
    fn update_bytes_keeps_clock_unchanged() {
        let mut state = LruState::default();
        state.touch("A", Some(10));
        state.touch("B", Some(20));
        let clock_before = state.clock;
        let changed = state.update_bytes("A", 999);
        assert!(changed);
        assert_eq!(
            state.clock, clock_before,
            "update_bytes must not bump the LRU clock"
        );
    }

    #[kithara::test(timeout(Quick))]
    fn offline_roots_are_outside_streaming_pressure() {
        let mut state = LruState::default();
        state.touch("offline", Some(100));
        state.touch("stream", Some(4));
        let cfg = EvictConfig {
            max_assets: Some(1),
            max_bytes: Some(10),
        };
        let mut offline = HashSet::new();
        offline.insert("offline".to_string());

        assert!(
            state
                .eviction_candidates(&cfg, &HashSet::new(), &offline)
                .is_empty(),
            "offline bytes and asset count must not push the streaming entry out"
        );
    }
}
