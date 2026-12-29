#![forbid(unsafe_code)]

use std::path::PathBuf;

use kithara_bufpool::{HasPool, PoolRegion};
use kithara_events::EventBus;
use kithara_platform::{CancelScope, CancelToken, sync::Arc};

use super::{AssetStore, builder::AssetStoreConfig, chain::StoreChain, handle::StoreBackendInner};
use crate::{
    backend::{AssetDeleter, DiskAssetDeleter, DiskAssetStore},
    decorator::{Assets, EvictDeps, EvictionEvents},
    index::{AvailabilityIndex, FlushHub, FlushPolicy, LruIndex, OfflinePinIndex, PinsIndex},
};

/// Fully decorated chain over the disk base store.
pub(super) type DiskStore<S> = StoreChain<DiskAssetStore, S>;

/// Everything [`AssetStore::open`] resolved before it picked the disk
/// branch. Mirrors [`crate::backend::MemStoreSetup`] on the memory side: one bundle so the
/// branch is a function instead of another sixty lines in the builder.
pub(super) struct DiskStoreSetup<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    pub(super) config: Arc<AssetStoreConfig<S>>,
    pub(super) availability: AvailabilityIndex,
    pub(super) cancel: Option<CancelToken>,
    pub(super) event_bus: Option<EventBus>,
    pub(super) flush_hub: Option<Arc<FlushHub>>,
    pub(super) root_dir: PathBuf,
    /// Owns `root_dir` when the builder created it as a throwaway root.
    pub(super) throwaway_root: Option<tempfile::TempDir>,
    pub(super) pools: PoolRegion<S>,
}

/// Evict through the handle cache so deletion invalidates every cached reader.
///
/// Disk bytes survive LRU displacement, so the disk store needs no invalidation hook, unlike memory
/// bytes.
pub(super) fn open_disk_backend<S>(setup: DiskStoreSetup<S>) -> StoreBackendInner<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    let DiskStoreSetup {
        config,
        root_dir,
        cancel,
        flush_hub,
        pools,
        event_bus,
        availability,
        throwaway_root,
    } = setup;
    let cancel = CancelScope::new(cancel).token();
    let hub = flush_hub.unwrap_or_else(|| FlushHub::new(cancel.child(), FlushPolicy::default()));

    let index_dir = root_dir.join("_index");
    let pins = PinsIndex::with_persist_at(index_dir.join("pins.bin"), pools.get::<u8>());
    let lru = LruIndex::with_persist_at(index_dir.join("lru.bin"), pools.get::<u8>());
    let offline_index =
        OfflinePinIndex::with_persist_at(index_dir.join("offline_pins.bin"), pools.get::<u8>());
    pins.attach_to(&hub);
    lru.attach_to(&hub);
    offline_index.attach_to(&hub);

    let manifest = index_dir.join("availability.bin");
    let require_snapshot = (config.max_bytes.is_some() || config.max_assets.is_some())
        && (manifest.try_exists().unwrap_or(true) || lru.total_bytes_best_effort() > 0);
    if pins.is_persisted()
        && lru.is_persisted()
        && availability.enable_persistence(manifest, pools.get::<u8>(), require_snapshot)
        && availability.reconcile_files(&root_dir, config.max_bytes.map(|_| lru.roots()))
    {
        lru.reconcile(&availability);
        availability.attach_to(&hub);
        if offline_index.corruption().is_none()
            && let Err(error) = offline_index.reconcile(&availability)
        {
            tracing::error!(%error, "offline pin reconciliation was not persisted");
            offline_index.recovery_failed(&availability, error.to_string());
        }
    } else {
        cancel.cancel();
        if offline_index.corruption().is_none() {
            offline_index.recovery_failed(&availability, "asset index recovery failed".into());
        }
    }

    let deleter: Arc<dyn AssetDeleter> = Arc::new(DiskAssetDeleter::with_offline(
        root_dir.clone(),
        availability.clone(),
        pins.clone(),
        lru.clone(),
        offline_index.clone(),
    ));

    let disk = Arc::new(DiskAssetStore::with_config(
        root_dir,
        cancel.clone(),
        availability.clone(),
        deleter,
        Arc::clone(&config),
        offline_index.clone(),
        throwaway_root,
    ));
    let base = Arc::clone(&disk);
    let store = AssetStore::<S>::decorate_backend(
        disk,
        EvictDeps {
            lru: lru.clone(),
            config,
            cancel: cancel.clone(),
            events: EvictionEvents::new(event_bus),
            offline: offline_index.clone(),
            pins: pins.clone(),
        },
        availability,
        None,
        false,
    );

    StoreBackendInner::Disk {
        store,
        offline: OfflineRuntime {
            cancel,
            index: offline_index,
            lru,
            pins,
        },
        base: Some(base),
    }
}

/// Shared offline-pin handles the disk store and its deleter both use.
pub(super) struct OfflineRuntime {
    cancel: CancelToken,
    pub(super) index: OfflinePinIndex,
    pub(super) lru: LruIndex,
    pub(super) pins: PinsIndex,
}

impl OfflineRuntime {
    pub(super) fn make_room<S>(
        &self,
        config: &AssetStoreConfig<S>,
        store: &DiskStore<S>,
        root: Option<&str>,
        bytes: u64,
    ) -> crate::AssetsResult<bool>
    where
        S: HasPool<u8> + Send + Sync + 'static,
    {
        if self.cancel.is_cancelled() {
            return Ok(false);
        }
        let mut pinned = self.pins.snapshot();
        let excluded = self.index.pinned_roots();
        let mut assets = 0;
        if let Some(root) = root {
            if excluded.contains(root) {
                return Ok(true);
            }
            pinned.insert(root.to_owned());
            assets = usize::from(!self.lru.contains(root));
        }
        let mut limits = crate::index::EvictConfig {
            max_assets: config.max_assets,
            max_bytes: config.max_bytes,
        };
        if let Some(limit) = limits.max_bytes {
            let Some(remaining) = limit.checked_sub(bytes) else {
                return Ok(false);
            };
            limits.max_bytes = Some(remaining);
        }
        if let Some(limit) = limits.max_assets {
            let Some(remaining) = limit.checked_sub(assets) else {
                return Ok(false);
            };
            limits.max_assets = Some(remaining);
        }
        let candidates = self.lru.eviction_candidates(&limits, &pinned, &excluded);
        if candidates.is_empty() {
            return Ok(self.lru.fits(&limits, &excluded));
        }
        let mut removed = excluded.clone();
        removed.extend(candidates.iter().cloned());
        if !self.lru.fits(&limits, &removed) {
            return Ok(false);
        }
        for candidate in candidates {
            self.pins
                .evict_unpinned(&candidate, || store.delete_asset(&candidate))?;
        }
        Ok(self.lru.fits(&limits, &excluded))
    }
}

/// Unique throwaway disk root used when the builder gets no backend. The
/// disk backend owns this root until its last owner drops.
pub(super) fn fresh_temp_root() -> tempfile::TempDir {
    tempfile::tempdir().expect("BUG: failed to create AssetStore temp dir")
}
