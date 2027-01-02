#![forbid(unsafe_code)]

use std::{
    collections::{BTreeMap, HashMap},
    ops::Range,
    path::PathBuf,
};

use arc_swap::ArcSwap;
use dashmap::DashMap;
use kithara_platform::sync::{Arc, Mutex, Retired};
use kithara_storage::AvailabilityObserver;
use rangemap::RangeSet;

use crate::{
    consts,
    index::persistence::{IndexCell, IndexState},
    layout::{ResourceKey, ResourceKeyKind},
};

/// Byte-level availability state for a single resource.
#[derive(Clone, Debug, Default)]
pub(crate) struct Availability {
    pub(crate) final_len: Option<u64>,
    pub(crate) ranges: RangeSet<u64>,
    pub(crate) committed: bool,
    /// Physical bytes without a readable commit. Never expose them as ranges.
    pub(super) unverified_bytes: Option<u64>,
    /// Set when a writer leaves: the next discard of the uncommitted resource
    /// keeps `ranges` instead of clearing them, unless a write lands first.
    retained: bool,
}

impl Availability {
    fn clear_uncommitted(&mut self) -> bool {
        if self.committed {
            return false;
        }
        if self.retained {
            self.retained = false;
            return false;
        }
        if self.ranges.is_empty() {
            return false;
        }
        self.ranges.clear();
        true
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(super) fn unverified(bytes: u64) -> Self {
        Self {
            unverified_bytes: Some(bytes),
            ..Self::default()
        }
    }

    fn contains(&self, range: &Range<u64>) -> bool {
        if range.start >= range.end {
            return true;
        }
        self.ranges.gaps(range).next().is_none()
    }

    fn present_bytes(&self) -> u64 {
        self.ranges
            .iter()
            .map(|range| range.end - range.start)
            .fold(0u64, u64::saturating_add)
    }

    fn insert(&mut self, range: Range<u64>) -> bool {
        if range.start >= range.end {
            return false;
        }
        self.retained = false;
        if self.contains(&range) {
            return false;
        }
        self.ranges.insert(range);
        true
    }

    pub(super) fn mark_committed(&mut self, final_len: u64) -> bool {
        let mut ranges = RangeSet::new();
        if final_len > 0 {
            ranges.insert(0..final_len);
        }
        if self.committed && self.final_len == Some(final_len) && self.ranges == ranges {
            return false;
        }
        self.unverified_bytes = None;
        self.committed = true;
        self.final_len = Some(final_len);
        self.ranges = ranges;
        true
    }

    /// Keep the run of bytes contiguous from `0`, no further than
    /// `written_offset`, and let the discard of the writer that leaves keep it.
    fn retain_prefix(&mut self, written_offset: u64) -> bool {
        if self.committed {
            return false;
        }
        if written_offset == 0 {
            self.ranges.clear();
            self.retained = false;
            return true;
        }
        let end = self
            .ranges
            .gaps(&(0..written_offset))
            .next()
            .map_or(written_offset, |gap| gap.start);
        self.ranges.remove(end..u64::MAX);
        self.retained = true;
        true
    }
}

/// Opaque handle to the aggregate byte availability index.
#[derive(Clone)]
pub(crate) struct AvailabilityIndex {
    pub(super) inner: Arc<IndexCell<InnerIndex>>,
}

/// One resource's availability, readable without blocking.
///
/// The decode produce path calls `contains_range` from the audio thread
/// (`phase_at`), where locking violates real-time bounds. Under contention,
/// `parking_lot` parks or yields and stalls audio on downloads. Readers get a
/// snapshot; writers publish a new one. Racing readers see a slightly older
/// state, equivalent to asking moments earlier.
pub(super) type Entry = Arc<ArcSwap<Availability>>;

/// Immutable snapshot tree: `asset_root` -> `RelativePath` -> [`Entry`].
///
/// Structural changes (a new resource, a deletion) publish a rebuilt tree;
/// range updates swap only the resource's own [`Entry`]. Both happen on
/// download and deletion paths, never on the audio thread. Racing readers
/// must never be the last owner of a displaced generation. Writers keep
/// displaced values in [`Retired`] lists until quiesced. A shared [`Entry`]
/// drops with its last tree on the writer. Readers access entries only through
/// a tree guard and drop the snapshot guard first.
pub(super) type AssetTree = HashMap<String, Arc<HashMap<String, Entry>>>;

pub(super) struct InnerIndex {
    /// Maps `asset_root` -> `RelativePath` -> `Availability`
    pub(super) assets: ArcSwap<AssetTree>,
    /// Committed files still awaiting their durability barrier. The flush
    /// forces these down before writing the snapshot, so a resource is
    /// never named in the manifest ahead of its own bytes.
    pub(super) pending_durability: DashMap<PathBuf, ResourceKey>,
    /// Resource snapshots displaced by range updates, held until quiesced.
    retired_snapshots: Mutex<Retired<Availability>>,
    /// Trees displaced by structural edits, held until quiesced.
    retired_trees: Mutex<Retired<AssetTree>>,
}

impl AvailabilityIndex {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn available_ranges(&self, key: &ResourceKey) -> RangeSet<u64> {
        let (root, path) = Self::resolve_refs(key);
        self.entry(root, path)
            .map_or_else(RangeSet::new, |entry| entry.load().ranges.clone())
    }

    /// Count stored bytes even when a file has no valid commit.
    pub(crate) fn charged_bytes(&self, root: &str) -> u64 {
        let tree = self.inner.state.assets.load();
        let Some(asset) = tree.get(root) else {
            return 0;
        };
        asset
            .values()
            .map(|entry| {
                let state = entry.load();
                state.final_len.or(state.unverified_bytes).unwrap_or(0)
            })
            .fold(0, u64::saturating_add)
    }

    /// Drop every per-resource entry recorded under `asset_root`.
    ///
    /// Used by deletion paths that wipe an entire asset directory at
    /// once (`DiskAssetStore::delete_asset`, `MemAssetStore::delete_asset`,
    /// the LRU evictor's `delete_asset_dir`). Without this, stale
    /// `final_len` / `ranges` stay on the index map. `contains_range` then
    /// returns `true` for deleted bytes, causing the HLS hang pinned by
    /// `red_test_delete_asset_strands_availability_index`.
    pub(crate) fn clear_root(&self, asset_root: &str) {
        let mut removed = false;
        self.edit_tree(|tree| removed = tree.remove(asset_root).is_some());
        if removed {
            self.inner.mark_dirty();
        }
    }

    /// Drop uncommitted ranges when an active writer ends without committing.
    /// Committed entries stay intact because canonical backing stays readable
    /// on disk even if a rewrite drops. The prefix left for a successor stays
    /// too.
    pub(crate) fn clear_uncommitted(&self, key: &ResourceKey) {
        let (root, path) = Self::resolve_refs(key);
        let Some(entry) = self.entry(root, path) else {
            return;
        };
        let _ = self.update(&entry, Availability::clear_uncommitted);
    }

    /// Called from the decode produce path (`phase_at` cascade): reads the
    /// snapshots through guards only, since writers retire what they displace.
    pub(crate) fn contains_range(&self, key: &ResourceKey, range: Range<u64>) -> bool {
        if range.start >= range.end {
            return true;
        }
        let (root, path) = Self::resolve_refs(key);
        let tree = self.inner.state.assets.load();
        tree.get(root)
            .and_then(|asset| asset.get(path))
            .is_some_and(|entry| entry.load().contains(&range))
    }

    /// Publish a structural change to the snapshot tree and retire the tree
    /// it displaced.
    ///
    /// Rebuilds under [`ArcSwap::rcu`]: readers keep loading complete trees
    /// throughout, and a racing edit re-runs against the tree that won. The
    /// closure must so be idempotent - every caller here is (map
    /// inserts and removals).
    pub(super) fn edit_tree(&self, mut edit: impl FnMut(&mut AssetTree)) {
        let displaced = self.inner.state.assets.rcu(|tree| {
            let mut next = AssetTree::clone(tree);
            edit(&mut next);
            next
        });
        self.inner.state.retired_trees.lock().retire(displaced);
    }

    fn entry(&self, asset_root: &str, path: &str) -> Option<Entry> {
        self.inner
            .state
            .assets
            .load()
            .get(asset_root)
            .and_then(|asset| asset.get(path))
            .cloned()
    }

    /// Lock-free like [`Self::contains_range`]: guards only, never ownership.
    pub(crate) fn final_len(&self, key: &ResourceKey) -> Option<u64> {
        let (root, path) = Self::resolve_refs(key);
        let tree = self.inner.state.assets.load();
        tree.get(root)
            .and_then(|asset| asset.get(path))
            .and_then(|entry| entry.load().final_len)
    }

    fn insert_or_get_entry(&self, asset_root: &str, path: &str) -> Entry {
        if let Some(entry) = self.entry(asset_root, path) {
            return entry;
        }
        let fresh = Entry::default();
        let mut winner = Arc::clone(&fresh);
        self.edit_tree(|tree| {
            let asset = tree.entry(asset_root.to_owned()).or_default();
            winner = asset.get(path).cloned().unwrap_or_else(|| {
                let mut next = HashMap::clone(asset);
                next.insert(path.to_owned(), Arc::clone(&fresh));
                *asset = Arc::new(next);
                Arc::clone(&fresh)
            });
        });
        winner
    }

    pub(crate) fn record_commit(&self, key: &ResourceKey, final_len: u64) {
        if self.update_commit(key, final_len) {
            self.inner.mark_dirty();
        }
    }

    /// Enqueue a published file before recording its committed availability.
    /// The entry guard covers enqueue and availability publication. A flush
    /// removes its cohort before any barrier, so later obligations for the
    /// same path remain queued.
    fn record_file_commit(&self, key: &ResourceKey, path: PathBuf, final_len: u64) {
        let pending = self
            .inner
            .state
            .pending_durability
            .entry(path)
            .or_insert_with(|| key.clone());
        self.update_commit(key, final_len);
        drop(pending);
        self.inner.mark_dirty();
    }

    /// Keep uncommitted ranges live; only committed changes dirty the manifest.
    pub(crate) fn record_write(&self, key: &ResourceKey, range: Range<u64>) {
        if range.start >= range.end {
            return;
        }
        let (root, path) = Self::resolve_refs(key);
        let entry = self.insert_or_get_entry(root, path);
        if self.update(&entry, |next| next.insert(range.clone()) && next.committed) {
            self.inner.mark_dirty();
        }
    }

    pub(crate) fn remove(&self, key: &ResourceKey) {
        let (root, path) = Self::resolve_refs(key);
        let mut removed = false;
        self.edit_tree(|tree| {
            removed = false;
            if let Some(asset) = tree.get_mut(root)
                && asset.contains_key(path)
            {
                let mut next = HashMap::clone(asset);
                next.remove(path);
                *asset = Arc::new(next);
                removed = true;
            }
        });
        if removed {
            self.inner.mark_dirty();
        }
    }

    pub(super) fn resolve_refs(key: &ResourceKey) -> (&str, &str) {
        match key.kind() {
            ResourceKeyKind::Relative {
                asset_root,
                rel_path,
            } => (asset_root, rel_path),
            ResourceKeyKind::Absolute(path) => (consts::ABSOLUTE_ROOT, path.to_str().unwrap_or("")),
        }
    }

    /// `true` when a required resource is absent or not committed.
    ///
    /// An empty `required` list has nothing missing.
    pub(crate) fn offline_payload_missing(&self, asset_root: &str, required: &[String]) -> bool {
        if required.is_empty() {
            return false;
        }
        let tree = self.inner.state.assets.load();
        let Some(asset) = tree.get(asset_root) else {
            return true;
        };
        required.iter().any(|rel| {
            !asset
                .get(rel.as_str())
                .is_some_and(|entry| entry.load().committed)
        })
    }

    /// Sum of committed final lengths for `required`, or every committed
    /// resource under `asset_root` when `required` is empty.
    pub(crate) fn verified_committed_bytes(&self, asset_root: &str, required: &[String]) -> u64 {
        let tree = self.inner.state.assets.load();
        let Some(asset) = tree.get(asset_root) else {
            return 0;
        };
        let bytes = |rel: &str| -> u64 {
            asset.get(rel).map_or(0, |entry| {
                let avail = entry.load();
                if avail.committed {
                    avail.final_len.unwrap_or(0)
                } else {
                    0
                }
            })
        };
        if required.is_empty() {
            asset.keys().map(|rel| bytes(rel)).sum()
        } else {
            required.iter().map(|rel| bytes(rel)).sum()
        }
    }

    /// One coherent byte-count snapshot per resource under an asset root.
    pub(crate) fn offline_resource_bytes(&self, root: &str) -> BTreeMap<String, u64> {
        let tree = self.inner.state.assets.load();
        let Some(asset) = tree.get(root) else {
            return BTreeMap::new();
        };
        asset
            .iter()
            .map(|(path, entry)| {
                let state = entry.load();
                (
                    path.clone(),
                    state
                        .unverified_bytes
                        .unwrap_or_else(|| state.present_bytes()),
                )
            })
            .collect()
    }

    /// Checked present bytes, including an active transfer's ranges.
    pub(crate) fn offline_bytes(&self, root: &str, required: &[String]) -> u64 {
        let tree = self.inner.state.assets.load();
        let Some(asset) = tree.get(root) else {
            return 0;
        };
        asset
            .iter()
            .filter(|(path, _)| required.is_empty() || required.contains(path))
            .map(|(_, entry)| entry.load().present_bytes())
            .fold(0u64, u64::saturating_add)
    }

    /// Keep the bytes an uncommitted resource has contiguous from `0`, no
    /// further than `written_offset`, for a successor that resumes the
    /// resource from there. Everything past the first gap or the offset is
    /// dropped, and the discard of the writer that leaves keeps what remains.
    pub(crate) fn retain_prefix(&self, key: &ResourceKey, written_offset: u64) {
        let (root, path) = Self::resolve_refs(key);
        let Some(entry) = self.entry(root, path) else {
            return;
        };
        let _ = self.update(&entry, |next| next.retain_prefix(written_offset));
    }

    #[must_use]
    pub(crate) fn roots(&self) -> Vec<String> {
        self.inner.state.assets.load().keys().cloned().collect()
    }

    /// Apply a mutation to one resource's availability, publish the result,
    /// and retire the snapshot it displaced.
    ///
    /// Clone-update-swap under [`ArcSwap::rcu`]: a racing writer makes the
    /// loser re-run against the winner's state, so no update is lost.
    /// Returns what the mutation returned on its winning run.
    fn update(&self, entry: &Entry, mut mutate: impl FnMut(&mut Availability) -> bool) -> bool {
        let mut changed = false;
        let displaced = entry.rcu(|current| {
            let mut next = Availability::clone(current);
            changed = mutate(&mut next);
            next
        });
        self.inner.state.retired_snapshots.lock().retire(displaced);
        changed
    }

    fn update_commit(&self, key: &ResourceKey, final_len: u64) -> bool {
        let (root, path) = Self::resolve_refs(key);
        let entry = self.insert_or_get_entry(root, path);
        self.update(&entry, |next| next.mark_committed(final_len))
    }
}

impl IndexState for InnerIndex {
    const NAME: &'static str = "availability";
}

impl Default for AvailabilityIndex {
    fn default() -> Self {
        Self {
            inner: Arc::new(IndexCell::new(InnerIndex {
                assets: ArcSwap::from_pointee(AssetTree::new()),
                pending_durability: DashMap::new(),
                retired_snapshots: Mutex::new(Retired::default()),
                retired_trees: Mutex::new(Retired::default()),
            })),
        }
    }
}

impl std::fmt::Debug for AvailabilityIndex {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AvailabilityIndex")
            .field("tracked_assets", &self.inner.state.assets.load().len())
            .finish()
    }
}

/// `kithara_storage::AvailabilityObserver` implementation scoped to a
/// single `ResourceKey`.
pub(crate) struct ScopedAvailabilityObserver {
    index: AvailabilityIndex,
    /// Backing file, when the resource has one whose durability the index
    /// must force before naming it in the manifest.
    path: Option<PathBuf>,
    key: ResourceKey,
}

impl ScopedAvailabilityObserver {
    pub(crate) fn new(key: ResourceKey, index: AvailabilityIndex) -> Arc<Self> {
        Arc::new(Self {
            index,
            key,
            path: None,
        })
    }

    /// Observer for a file-backed resource: its commit enqueues the file for
    /// the durability barrier the manifest flush pays on everyone's behalf.
    pub(crate) fn for_file(key: ResourceKey, index: AvailabilityIndex, path: PathBuf) -> Arc<Self> {
        Arc::new(Self {
            index,
            key,
            path: Some(path),
        })
    }
}

impl AvailabilityObserver for ScopedAvailabilityObserver {
    fn on_commit(&self, final_len: u64) {
        match self.path.as_ref() {
            Some(path) => self
                .index
                .record_file_commit(&self.key, path.clone(), final_len),
            None => self.index.record_commit(&self.key, final_len),
        }
    }

    fn on_discard(&self) {
        self.index.clear_uncommitted(&self.key);
    }

    fn on_write(&self, range: Range<u64>) {
        self.index.record_write(&self.key, range);
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use std::sync::atomic::Ordering;

    use kithara_platform::sync::Weak;
    use kithara_test_utils::kithara;
    use tempfile::TempDir;

    use super::*;
    use crate::index::persistence::{Flushable, IndexFile};

    #[kithara::test(timeout(Quick))]
    fn availability_default_is_empty() {
        let a = Availability::default();
        assert!(a.ranges.is_empty());
        assert!(a.final_len.is_none());
        assert!(!a.committed);
        assert!(a.contains(&(0..0)));
        assert!(!a.contains(&(0..1)));
    }

    #[kithara::test(timeout(Quick))]
    fn availability_insert_then_contains() {
        let mut a = Availability::default();
        a.insert(0..100);
        assert!(a.contains(&(0..100)));
        assert!(a.contains(&(10..90)));
        assert!(!a.contains(&(50..150)));
    }

    #[kithara::test(timeout(Quick))]
    fn availability_insert_empty_is_noop() {
        let mut a = Availability::default();
        a.insert(5..5);
        assert!(a.ranges.is_empty());
    }

    #[kithara::test(timeout(Quick))]
    fn availability_contains_rejects_gaps() {
        let mut a = Availability::default();
        a.insert(0..10);
        a.insert(20..30);
        assert!(a.contains(&(0..10)));
        assert!(a.contains(&(20..30)));
        assert!(!a.contains(&(0..20)));
        assert!(!a.contains(&(5..25)));
    }

    #[kithara::test(timeout(Quick))]
    fn availability_mark_committed_covers_full_range() {
        let mut a = Availability::default();
        a.mark_committed(10);
        assert!(a.committed);
        assert_eq!(a.final_len, Some(10));
        assert!(a.contains(&(0..10)));
    }

    #[kithara::test(timeout(Quick))]
    fn availability_mark_committed_zero_len_has_no_range() {
        let mut a = Availability::default();
        a.mark_committed(0);
        assert!(a.committed);
        assert_eq!(a.final_len, Some(0));
        assert!(a.ranges.is_empty());
    }

    #[kithara::test(timeout(Quick))]
    #[case::empty(0)]
    #[case::shorter(3)]
    fn committed_ranges_match_final_length_after_shrink(#[case] final_len: u64) {
        let mut availability = Availability::default();
        availability.mark_committed(7);

        assert!(availability.mark_committed(final_len));

        assert_eq!(availability.final_len, Some(final_len));
        assert!(availability.contains(&(0..final_len)));
        assert!(!availability.contains(&(final_len..7)));
        assert_eq!(availability.ranges.is_empty(), final_len == 0);
        assert!(!availability.mark_committed(final_len));
    }

    #[kithara::test(timeout(Quick))]
    #[case::empty(0)]
    #[case::shorter(3)]
    fn committing_the_same_length_removes_legacy_range_tails(#[case] final_len: u64) {
        let mut availability = Availability::default();
        availability.mark_committed(final_len);
        availability.insert(final_len..7);

        assert!(availability.mark_committed(final_len));

        assert!(!availability.contains(&(final_len..7)));
        assert_eq!(availability.ranges.is_empty(), final_len == 0);
        assert!(!availability.mark_committed(final_len));
    }

    #[kithara::test(timeout(Quick))]
    fn index_per_key_isolation() {
        let idx = AvailabilityIndex::new();
        let k1 = ResourceKey::relative("test_asset", "file1");
        let k2 = ResourceKey::relative("test_asset", "file2");

        idx.record_write(&k1, 0..10);
        idx.record_write(&k2, 20..30);

        assert!(idx.contains_range(&k1, 0..10));
        assert!(!idx.contains_range(&k1, 20..30));
        assert!(idx.contains_range(&k2, 20..30));
        assert!(!idx.contains_range(&k2, 0..10));
    }

    #[kithara::test(timeout(Quick))]
    fn index_new_is_empty() {
        let idx = AvailabilityIndex::new();
        let k = ResourceKey::relative("test_asset", "file1");
        assert!(!idx.contains_range(&k, 0..10));
        assert_eq!(idx.final_len(&k), None);
    }

    #[kithara::test(timeout(Quick))]
    fn index_record_commit_sets_final_len_and_full_range() {
        let idx = AvailabilityIndex::new();
        let k = ResourceKey::relative("test_asset", "file1");

        idx.record_commit(&k, 50);

        assert_eq!(idx.final_len(&k), Some(50));
        assert!(idx.contains_range(&k, 0..50));
    }

    #[kithara::test(timeout(Quick))]
    fn index_record_write_slow_then_fast_path() {
        let idx = AvailabilityIndex::new();
        let k = ResourceKey::relative("test_asset", "file1");

        idx.record_write(&k, 0..10);
        assert!(idx.contains_range(&k, 0..10));

        idx.record_write(&k, 10..20);
        assert!(idx.contains_range(&k, 0..20));
    }

    #[kithara::test(timeout(Quick))]
    fn index_record_write_empty_range_is_noop() {
        let idx = AvailabilityIndex::new();
        let k = ResourceKey::relative("test_asset", "file1");

        idx.record_write(&k, 10..10);
        assert!(!idx.contains_range(&k, 10..11));
    }

    #[kithara::test(timeout(Quick))]
    fn unchanged_records_do_not_dirty_the_index() {
        let idx = AvailabilityIndex::new();
        let k = ResourceKey::relative("test_asset", "file1");

        idx.record_write(&k, 0..10);
        idx.record_commit(&k, 10);
        idx.flush().unwrap();
        assert!(!idx.inner.publication.dirty.load(Ordering::Acquire));

        idx.record_write(&k, 0..10);
        idx.record_commit(&k, 10);

        assert!(!idx.inner.publication.dirty.load(Ordering::Acquire));
    }

    #[kithara::test(timeout(Quick))]
    fn uncommitted_writes_do_not_dirty_the_manifest() {
        let idx = AvailabilityIndex::new();
        let key = ResourceKey::relative("test_asset", "pending");
        idx.record_write(&key, 0..10);
        idx.record_write(&key, 10..20);
        assert!(idx.contains_range(&key, 0..20));
        assert!(!idx.inner.publication.dirty.load(Ordering::Acquire));
        idx.record_commit(&key, 20);
        assert!(idx.inner.publication.dirty.load(Ordering::Acquire));
    }

    #[kithara::test(timeout(Quick))]
    fn flush_source_does_not_clear_a_new_dirty_signal() {
        let idx = AvailabilityIndex::new();
        let k = ResourceKey::relative("test_asset", "file1");

        idx.record_write(&k, 0..10);
        idx.record_commit(&k, 10);
        assert!(idx.inner.publication.dirty.swap(false, Ordering::AcqRel));
        idx.remove(&k);
        Flushable::flush(&*idx.inner).unwrap();

        assert!(idx.inner.publication.dirty.load(Ordering::Acquire));
    }

    #[kithara::test(timeout(Quick))]
    fn index_remove_clears_entry() {
        let idx = AvailabilityIndex::new();
        let k = ResourceKey::relative("test_asset", "file1");

        idx.record_write(&k, 0..10);
        idx.remove(&k);

        assert!(!idx.contains_range(&k, 0..10));
    }

    /// A read never takes ownership of a generation, but long the write
    /// side stays quiet.
    ///
    /// The produce path reads at audio-tick cadence (~94 ticks/s at 48 kHz,
    /// 512 frames). Writes arrive at download cadence, so cached playback runs
    /// thousands of reads between writes. The burst is ten seconds of ticks
    /// over both snapshot reads.
    #[kithara::test(timeout(Long))]
    fn a_read_burst_never_leaks_a_generation() {
        const TICKS_PER_SECOND: usize = 94;
        const BURST: usize = TICKS_PER_SECOND * 10;

        let idx = AvailabilityIndex::new();
        let k = ResourceKey::relative("test_asset", "file1");
        idx.record_commit(&k, 10);
        let tree = idx.inner.state.assets.load_full();
        let snapshot = idx
            .entry("test_asset", "file1")
            .expect("a committed resource has an entry")
            .load_full();
        let tree_owners = Arc::strong_count(&tree);
        let snapshot_owners = Arc::strong_count(&snapshot);

        let resolved = (0..BURST)
            .filter(|_| idx.contains_range(&k, 0..10) && idx.final_len(&k) == Some(10))
            .count();

        assert_eq!(
            resolved, BURST,
            "every read in the burst resolves the resource snapshot"
        );
        assert_eq!(
            Arc::strong_count(&tree),
            tree_owners,
            "{BURST} reads with no intervening write took ownership of the tree"
        );
        assert_eq!(
            Arc::strong_count(&snapshot),
            snapshot_owners,
            "{BURST} reads with no intervening write took ownership of the resource snapshot"
        );
    }

    /// A reader overlapping range writes never owns a displaced snapshot last.
    /// Guard drop leaves it to the writer, and the next write frees it.
    #[kithara::test(timeout(Quick))]
    fn displaced_snapshot_is_freed_by_the_writer() {
        let idx = AvailabilityIndex::new();
        let k = ResourceKey::relative("test_asset", "file1");
        idx.record_write(&k, 0..10);
        let tree = idx.inner.state.assets.load();
        let reader = tree
            .get("test_asset")
            .and_then(|asset| asset.get("file1"))
            .expect("a written resource has an entry")
            .load();
        let displaced: Weak<Availability> = Arc::downgrade(&reader);

        idx.record_write(&k, 10..20);
        idx.record_write(&k, 20..30);
        drop(reader);
        drop(tree);
        assert!(
            displaced.upgrade().is_some(),
            "a reader guard drop never frees the displaced snapshot"
        );

        idx.record_write(&k, 30..40);
        assert!(
            displaced.upgrade().is_none(),
            "the next write frees the quiesced snapshot"
        );
    }

    /// A reader overlapping structural edits never owns a displaced tree last.
    /// Guard drop leaves it to the writer, and the next edit frees it.
    #[kithara::test(timeout(Quick))]
    fn displaced_tree_is_freed_by_the_writer() {
        let idx = AvailabilityIndex::new();
        idx.record_write(&ResourceKey::relative("test_asset", "file1"), 0..10);
        let reader = idx.inner.state.assets.load();
        let displaced: Weak<AssetTree> = Arc::downgrade(&reader);

        idx.record_write(&ResourceKey::relative("test_asset", "file2"), 0..10);
        idx.record_write(&ResourceKey::relative("test_asset", "file3"), 0..10);
        drop(reader);
        assert!(
            displaced.upgrade().is_some(),
            "a reader guard drop never frees the displaced tree"
        );

        idx.record_write(&ResourceKey::relative("test_asset", "file4"), 0..10);
        assert!(
            displaced.upgrade().is_none(),
            "the next edit frees the quiesced tree"
        );
    }

    #[kithara::test(timeout(Quick))]
    fn index_snapshot_and_seed_roundtrip() {
        let dir = TempDir::new().unwrap();
        let file = IndexFile::new(dir.path().join("availability.bin"));
        let pools = crate::test_pools::pools();
        let mut buf = crate::test_pools::byte_buffer(&pools);

        let idx1 = AvailabilityIndex::new();
        let k1 = ResourceKey::relative("test_asset", "file1");
        let k2 = ResourceKey::relative("test_asset", "file2");
        let k3 = ResourceKey::relative("test_asset", "file3");

        // k1: written then committed - a committed range round-trips.
        idx1.record_write(&k1, 0..10);
        idx1.record_commit(&k1, 10);
        // k2: committed through final length - round-trips.
        idx1.record_commit(&k2, 50);
        // k3: written but NEVER committed - the snapshot is a committed-only
        // crash-recovery contract, so an uncommitted partial write must NOT
        // round-trip (it would otherwise resurrect a partial segment whose
        // `.tmp` was never renamed).
        idx1.record_write(&k3, 0..10);
        // k4: written, then left for a successor - retained in memory, but
        // still uncommitted, so a restart must not resurrect its tmp bytes.
        let k4 = ResourceKey::relative("test_asset", "file4");
        idx1.record_write(&k4, 0..10);
        idx1.retain_prefix(&k4, 10);

        idx1.persist_to(&file).unwrap();

        let idx2 = AvailabilityIndex::new();
        idx2.load_from(&file, &mut buf).unwrap();

        assert!(idx2.contains_range(&k1, 0..10));
        assert_eq!(idx2.final_len(&k2), Some(50));
        assert!(
            !idx2.contains_range(&k3, 0..10),
            "uncommitted partial write must not persist into the snapshot"
        );
        assert_eq!(idx2.final_len(&k3), None);
        assert!(
            !idx2.contains_range(&k4, 0..10),
            "a retained prefix must not persist into the snapshot"
        );
        assert_eq!(idx2.final_len(&k4), None);
    }

    #[kithara::test(timeout(Quick))]
    fn schema_empty_resource_loads_empty() {
        let dir = TempDir::new().unwrap();
        let file = IndexFile::new(dir.path().join("availability.bin"));
        let pools = crate::test_pools::pools();
        let mut buf = crate::test_pools::byte_buffer(&pools);

        let idx = AvailabilityIndex::new();
        idx.load_from(&file, &mut buf).unwrap();
        assert!(idx.inner.state.assets.load().is_empty());
    }

    #[kithara::test(timeout(Quick))]
    fn schema_corrupt_payload_loads_empty() {
        let dir = TempDir::new().unwrap();
        let file = IndexFile::new(dir.path().join("availability.bin"));
        let pools = crate::test_pools::pools();
        let mut buf = crate::test_pools::byte_buffer(&pools);
        std::fs::write(dir.path().join("availability.bin"), b"not valid bytes").unwrap();

        let idx = AvailabilityIndex::new();
        idx.load_from(&file, &mut buf).unwrap();
        assert!(idx.inner.state.assets.load().is_empty());
    }

    #[kithara::test]
    fn discard_clears_uncommitted_ranges_but_preserves_committed_entries() {
        let idx = AvailabilityIndex::new();
        let uncommitted = ResourceKey::relative("test_asset", "inflight.m4s");
        let committed = ResourceKey::relative("test_asset", "committed.m4s");

        let u_obs = ScopedAvailabilityObserver::new(uncommitted.clone(), idx.clone());
        u_obs.on_write(0..1024);
        assert!(idx.contains_range(&uncommitted, 0..1024));
        u_obs.on_discard();
        assert!(
            !idx.contains_range(&uncommitted, 0..1),
            "abandoned uncommitted write must not leave stale readable ranges"
        );

        let c_obs = ScopedAvailabilityObserver::new(committed.clone(), idx.clone());
        c_obs.on_commit(2048);
        c_obs.on_discard();
        assert!(
            idx.contains_range(&committed, 0..2048),
            "discarding a reactivated writer must preserve an already-committed entry"
        );
    }

    /// A writer that leaves keeps the prefix it wrote through its own
    /// discard; the discard of whoever writes next is ordinary again.
    #[kithara::test(timeout(Quick))]
    fn a_retained_prefix_survives_the_discard_of_the_writer_that_left() {
        let idx = AvailabilityIndex::new();
        let k = ResourceKey::relative("test_asset", "left.m4s");
        idx.record_write(&k, 0..4096);
        idx.record_write(&k, 4096..8192);

        idx.retain_prefix(&k, 4096);
        assert!(idx.contains_range(&k, 0..4096));
        assert!(
            !idx.contains_range(&k, 4096..4097),
            "ranges past the retained prefix are dropped"
        );
        idx.clear_uncommitted(&k);
        assert!(
            idx.contains_range(&k, 0..4096),
            "the writer that left keeps its prefix recorded"
        );

        idx.record_write(&k, 4096..8192);
        idx.clear_uncommitted(&k);
        assert!(
            !idx.contains_range(&k, 0..1),
            "the discard of a successor that did not leave is ordinary"
        );
    }

    #[kithara::test(timeout(Quick))]
    fn a_retained_prefix_stops_at_a_gap_and_never_claims_unwritten_bytes() {
        let idx = AvailabilityIndex::new();
        let k = ResourceKey::relative("test_asset", "gapped.m4s");
        idx.record_write(&k, 0..1024);
        idx.record_write(&k, 4096..5120);

        idx.retain_prefix(&k, 8192);

        assert!(idx.contains_range(&k, 0..1024));
        assert!(
            !idx.contains_range(&k, 4096..5120),
            "nothing past a gap is retained, however far the caller reached"
        );
        let retained: Vec<(u64, u64)> = idx
            .available_ranges(&k)
            .iter()
            .map(|range| (range.start, range.end))
            .collect();
        assert_eq!(retained, [(0, 1024)]);
        assert_eq!(idx.final_len(&k), None);
    }

    #[kithara::test(timeout(Quick))]
    fn retaining_the_prefix_of_a_committed_resource_changes_nothing() {
        let idx = AvailabilityIndex::new();
        let k = ResourceKey::relative("test_asset", "committed.m4s");
        idx.record_commit(&k, 2048);

        idx.retain_prefix(&k, 1024);

        assert!(idx.contains_range(&k, 0..2048));
        assert_eq!(idx.final_len(&k), Some(2048));
    }

    /// The next write ends the retention: the discard of whoever writes after
    /// the writer that left is ordinary.
    #[kithara::test(timeout(Quick))]
    fn a_write_after_retain_prefix_ends_the_retention() {
        let idx = AvailabilityIndex::new();
        let k = ResourceKey::relative("test_asset", "resumed.m4s");
        idx.record_write(&k, 0..1024);

        idx.retain_prefix(&k, 1024);
        idx.record_write(&k, 1024..2048);
        assert!(idx.contains_range(&k, 0..2048));

        idx.clear_uncommitted(&k);
        assert!(
            !idx.contains_range(&k, 0..1),
            "a successor that writes without leaving discards like any writer"
        );
    }

    #[kithara::test(timeout(Quick))]
    fn retaining_the_prefix_of_an_unwritten_resource_creates_no_entry() {
        let idx = AvailabilityIndex::new();
        let k = ResourceKey::relative("test_asset", "unwritten.m4s");

        idx.retain_prefix(&k, 4096);

        assert!(!idx.contains_range(&k, 0..1));
        assert_eq!(idx.final_len(&k), None);
    }
}
