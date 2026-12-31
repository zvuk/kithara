#![forbid(unsafe_code)]

use std::{
    any::Any, future::Future, num::NonZeroUsize, ops::Range, path::Path, sync::atomic::AtomicU64,
};

use kithara_bufpool::HasPool;
use kithara_platform::{
    sync::Arc,
    tokio::{sync, sync::mpsc::UnboundedSender},
};
use kithara_storage::StorageError;
use rangemap::RangeSet;

use super::{AssetReader, MemStore, ResourceAcquisition};
#[cfg(test)]
use crate::decorator::Capabilities;
use crate::{
    decorator::{Assets, EvictionRouter, EvictionSubscription, ProcessCtx},
    error::{AssetsError, AssetsResult},
    index::{
        AvailabilityIndex, DemandEntry, OfflinePinKey, OfflinePinRecord, PendingResourceIndex,
        RemoveResource, ResourceTransactionIndex, pending_resource::ResourceAttachment,
    },
    layout::{AssetLayoutRegistry, AssetScope, AssetSource, ResourceKey},
    resource::{AcquisitionResult, AssetResourceState, RequestIdentity},
    store::AssetStoreConfig,
};

macro_rules! delegate_to_store {
    ($self:expr, $method:ident $(, $arg:expr)*) => {
        match &$self.inner.backend {
            #[cfg(not(target_arch = "wasm32"))]
            StoreBackendInner::Disk { store, .. } => store.$method($($arg),*),
            StoreBackendInner::Memory { store } => store.$method($($arg),*),
        }
    };
}

#[derive_where::derive_where(Clone; S: HasPool<u8> + Send + Sync + 'static)]
#[derive(derive_more::Debug, kithara_config::ConfigOwner)]
#[config_owner(AssetStoreConfig<S>, inner.config)]
pub struct AssetStore<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    #[debug(skip)]
    inner: Arc<AssetStoreInner<S>>,
}

pub(super) struct AssetStoreInner<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    pub(super) config: Arc<AssetStoreConfig<S>>,
    pub(super) layouts: AssetLayoutRegistry,
    pub(super) availability: AvailabilityIndex,
    pub(super) eviction: EvictionRouter,
    pub(super) pending_resources: PendingResourceIndex<S>,
    pub(super) transactions: ResourceTransactionIndex,
    pub(super) backend: StoreBackendInner<S>,
}

pub(super) enum StoreBackendInner<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    #[cfg(not(target_arch = "wasm32"))]
    Disk {
        store: super::disk::DiskStore<S>,
        offline: super::disk::OfflineRuntime,
        base: Option<Arc<crate::backend::DiskAssetStore>>,
    },
    Memory {
        store: MemStore<S>,
    },
}

impl<S> AssetStoreInner<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    fn make_room(&self, root: Option<&str>, bytes: u64) -> AssetsResult<bool> {
        match &self.backend {
            #[cfg(not(target_arch = "wasm32"))]
            StoreBackendInner::Disk { offline, store, .. } => {
                offline.make_room(&self.config, store, root, bytes)
            }
            StoreBackendInner::Memory { .. } => {
                let _ = (root, bytes);
                Ok(false)
            }
        }
    }
}

impl<S> AssetStore<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    /// Open a resource explicitly for mutation.
    ///
    /// # Errors
    /// Returns `AssetsError` if the resource cannot be opened.
    pub fn acquire_resource(
        &self,
        key: &ResourceKey,
        identity: Option<&RequestIdentity>,
    ) -> AssetsResult<ResourceAcquisition<S>> {
        self.acquire_resource_with_ctx(key, identity, None)
    }

    /// Open a resource with processing context for an explicit write path.
    ///
    /// # Errors
    /// Returns `AssetsError` if the resource cannot be opened.
    pub fn acquire_resource_with_ctx(
        &self,
        key: &ResourceKey,
        identity: Option<&RequestIdentity>,
        ctx: Option<ProcessCtx>,
    ) -> AssetsResult<ResourceAcquisition<S>> {
        #[cfg(not(target_arch = "wasm32"))]
        if let StoreBackendInner::Disk { offline, .. } = &self.inner.backend
            && !offline.pins.is_persisted()
        {
            return Err(std::io::Error::other("disk pin index unavailable").into());
        }
        delegate_to_store!(self, acquire_resource_with_ctx, key, identity, ctx)
    }

    /// Join or create the canonical pending resource acquisition for `key`.
    ///
    /// # Errors
    ///
    /// Returns an error when the resource cannot be opened or a retired
    /// session could not finish removing its backing resource.
    #[doc(hidden)]
    pub fn attach_pending_resource(
        &self,
        key: &ResourceKey,
        read_pos: Arc<AtomicU64>,
        look_ahead: Option<u64>,
    ) -> AssetsResult<AcquisitionResult<ResourceAttachment<S>, AssetReader<S>>> {
        self.attach_pending_resource_with_context(key, read_pos, look_ahead, None)
    }

    /// Join or create the canonical pending resource acquisition for `key`,
    /// attaching `context` when this call creates the pending session.
    ///
    /// # Errors
    ///
    /// Returns an error when the resource cannot be opened or a retired
    /// session could not finish removing its backing resource.
    #[doc(hidden)]
    pub fn attach_pending_resource_with_context(
        &self,
        key: &ResourceKey,
        read_pos: Arc<AtomicU64>,
        look_ahead: Option<u64>,
        context: Option<Arc<dyn Any + Send + Sync>>,
    ) -> AssetsResult<AcquisitionResult<ResourceAttachment<S>, AssetReader<S>>> {
        let entry = Arc::new(DemandEntry::new(read_pos, look_ahead));
        let weak = Arc::downgrade(&self.inner);
        let remove: RemoveResource = Arc::new(move |key| {
            let Some(inner) = weak.upgrade() else {
                return Err(AssetsError::Storage(StorageError::Failed(
                    "asset store closed before session cleanup".to_string(),
                )));
            };
            let store = Self { inner };
            store.remove_resource(key)
        });
        self.inner
            .pending_resources
            .attach_pending_resource_with_context(key, entry, self.clone(), remove, context, || {
                self.acquire_resource(key, None)
            })
    }

    #[cfg(test)]
    pub(super) fn capabilities(&self) -> Capabilities {
        delegate_to_store!(self, capabilities)
    }

    /// Persist the in-memory byte-availability aggregate snapshot to
    /// disk. For an in-memory store this is a no-op.
    ///
    /// Callers can checkpoint at any point they want a consistent
    /// aggregate on disk. The disk backend also checkpoints itself when its
    /// final owner drops, after outstanding resource handles release it.
    ///
    /// # Errors
    ///
    /// Returns `AssetsError` if the persistent index resource cannot
    /// be opened or the atomic write fails.
    pub fn checkpoint(&self) -> AssetsResult<()> {
        match &self.inner.backend {
            #[cfg(not(target_arch = "wasm32"))]
            StoreBackendInner::Disk { base, .. } => {
                base.as_ref().map_or(Ok(()), |base| base.checkpoint())
            }
            StoreBackendInner::Memory { .. } => Ok(()),
        }
    }

    pub(crate) fn delete_asset(&self, asset_root: &str) -> AssetsResult<()> {
        delegate_to_store!(self, delete_asset, asset_root)
    }

    /// Return the fixed handle-cache capacity for an ephemeral memory store.
    /// Durable stores return `None` because handle displacement does not remove
    /// their committed bytes.
    #[must_use]
    pub fn ephemeral_cache_capacity(&self) -> Option<NonZeroUsize> {
        match &self.inner.backend {
            #[cfg(not(target_arch = "wasm32"))]
            StoreBackendInner::Disk { .. } => None,
            StoreBackendInner::Memory { store } => Some(store.cache_capacity()),
        }
    }

    /// Delete selected persisted roots. Exclude active leases in `select`.
    /// # Errors
    /// Returns an error when a selected root cannot be deleted.
    pub fn evict_assets<F>(&self, select: F) -> AssetsResult<()>
    where
        F: Fn(&str) -> bool,
    {
        let roots: Vec<String> = self
            .inner
            .availability
            .roots()
            .into_iter()
            .filter(|root| select(root))
            .collect();
        for root in roots {
            self.delete_asset(&root)?;
        }
        Ok(())
    }

    /// Invalidate a missing resource only if no shared writer or readable generation owns it.
    /// Returns whether the stale resource and its availability voucher were removed.
    ///
    /// # Errors
    /// Returns an error for absolute keys or when inspection or removal fails.
    pub fn invalidate_unopenable(&self, key: &ResourceKey) -> AssetsResult<bool> {
        delegate_to_store!(self, invalidate_unopenable, key)
    }

    /// Retire an unreadable disk hit. A cold miss and an active writer stay intact.
    ///
    /// # Errors
    /// Returns an error if inspection or removal fails.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn invalidate_damaged_file(&self, key: &ResourceKey) -> AssetsResult<bool> {
        let StoreBackendInner::Disk {
            base: Some(disk), ..
        } = &self.inner.backend
        else {
            return Ok(false);
        };
        if key.is_absolute() {
            return Err(AssetsError::InvalidKey);
        }
        if self.final_len(key).is_none() && !disk.has_backing(key)? {
            return Ok(false);
        }
        self.invalidate_unopenable(key)
    }

    #[must_use]
    pub fn is_same(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.inner, &other.inner)
    }

    /// Evict other unleased roots to admit extra bytes and the resource root.
    /// This does not reserve capacity. Serialize admission and writes per store.
    /// # Errors
    /// Returns an error for an absolute key or a failed eviction.
    pub fn make_room(&self, key: &ResourceKey, bytes: u64) -> AssetsResult<bool> {
        let root = key.asset_root().ok_or(AssetsError::InvalidKey)?;
        self.inner.make_room(Some(root), bytes)
    }

    pub(super) fn new_handle(inner: AssetStoreInner<S>) -> Self {
        Self {
            inner: Arc::new(inner),
        }
    }

    /// Open a resource by key (no processing context).
    ///
    /// # Errors
    /// Returns `AssetsError` if the resource cannot be opened.
    pub fn open_resource(
        &self,
        key: &ResourceKey,
        identity: Option<&RequestIdentity>,
    ) -> AssetsResult<AssetReader<S>> {
        delegate_to_store!(self, open_resource, key, identity)
    }

    pub(crate) fn refresh_recency(&self, root: &str) -> AssetsResult<()> {
        match &self.inner.backend {
            #[cfg(not(target_arch = "wasm32"))]
            StoreBackendInner::Disk { offline, .. } => {
                offline.lru.touch(root, None)?;
            }
            StoreBackendInner::Memory { .. } => {
                let _ = root;
            }
        }
        Ok(())
    }

    /// Remove a single resource from the store. The concrete store dispatches
    /// through the canonical asset deleter channel. That channel atomically
    /// clears the matching [`AvailabilityIndex`](crate::index) entry, so this
    /// method must not invalidate the index again.
    ///
    /// # Errors
    /// Returns `AssetsError` if the backing resource cannot be removed.
    pub fn remove_resource(&self, key: &ResourceKey) -> AssetsResult<()> {
        if key.is_absolute() {
            return Err(AssetsError::InvalidKey);
        }
        delegate_to_store!(self, remove_resource, key)
    }

    /// Inspect the current resource state.
    ///
    /// # Errors
    /// Returns `AssetsError` if the key is invalid or the backend cannot inspect.
    pub fn resource_state(&self, key: &ResourceKey) -> AssetsResult<AssetResourceState> {
        delegate_to_store!(self, resource_state, key)
    }

    #[must_use]
    pub fn root_dir(&self) -> &Path {
        delegate_to_store!(self, root_dir)
    }

    /// Bind `source` to the layout registered for marker `T`.
    ///
    /// # Errors
    /// Returns an error when the source or layout-owned root is invalid.
    pub fn scope<T: 'static>(&self, source: &AssetSource) -> AssetsResult<AssetScope<S>> {
        let layout = Arc::clone(self.inner.layouts.layout::<T>());
        AssetScope::new(self.clone(), source, layout)
    }

    /// Subscribe to evictions under `asset_root`.
    ///
    /// When a [`ResourceKey`] under `asset_root` is invalidated, the evicted key is sent on `tx`.
    /// Every subscriber for that root receives the key. The returned
    /// [`EvictionSubscription`] guard deregisters only its own subscription on drop.
    pub fn subscribe_eviction(
        &self,
        asset_root: Arc<str>,
        tx: UnboundedSender<ResourceKey>,
    ) -> EvictionSubscription {
        self.inner.eviction.subscribe(asset_root, tx)
    }

    /// Serialize a closure per key across clones of this store. The closure
    /// must re-read state inside; separate stores are not coordinated. Waiting
    /// and running operations release the transaction when cancelled.
    /// Transactions are not reentrant: an operation must not open the same
    /// key again through this store.
    pub async fn with_resource_transaction<T, F, Fut>(&self, key: &ResourceKey, operation: F) -> T
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = T>,
    {
        self.inner.transactions.run(key, operation).await
    }

    delegate::delegate! {
        to self.inner.availability {
            #[must_use]
            pub fn available_ranges(&self, key: &ResourceKey) -> RangeSet<u64>;
            /// Return `true` when every byte in `range` is already present for
            /// the resource, or when the range is empty. Aggregate-only: no
            /// locks, no filesystem.
            #[must_use]
            pub fn contains_range(&self, key: &ResourceKey, range: Range<u64>) -> bool;
            #[must_use]
            pub fn final_len(&self, key: &ResourceKey) -> Option<u64>;
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl<S> AssetStore<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    /// Releases this handle without waiting for other store or resource owners.
    ///
    /// The returned watch disconnects after the final disk backend owner has
    /// checkpointed and released its fields. Await `changed()` only after the
    /// caller has released any other handles it owns. Memory stores disconnect
    /// immediately. No value is sent through this completion watch.
    #[must_use]
    pub fn close(self) -> sync::watch::Receiver<()> {
        let finished = match &self.inner.backend {
            StoreBackendInner::Disk { base, .. } => base.as_ref().map(|base| base.released()),
            StoreBackendInner::Memory { .. } => None,
        };
        drop(self);
        finished.unwrap_or_else(|| sync::watch::channel(()).1)
    }

    /// Why the offline manifest was left untouched, when open could not read it.
    ///
    /// Open itself stays infallible. Mutations fail with `CorruptOfflineManifest`
    /// and do not replace the file.
    #[must_use]
    pub fn offline_manifest_error(&self) -> Option<String> {
        match &self.inner.backend {
            StoreBackendInner::Disk { offline, .. } => offline.index.corruption(),
            StoreBackendInner::Memory { .. } => None,
        }
    }

    #[must_use]
    pub fn offline_pin(&self, key: &OfflinePinKey) -> Option<OfflinePinRecord> {
        match &self.inner.backend {
            StoreBackendInner::Disk { offline, .. } => offline
                .index
                .get(key)
                .map(|record| self.offline_view(record)),
            StoreBackendInner::Memory { .. } => {
                let _ = key;
                None
            }
        }
    }

    #[must_use]
    pub fn offline_pins(&self) -> Vec<OfflinePinRecord> {
        match &self.inner.backend {
            StoreBackendInner::Disk { offline, .. } => offline
                .index
                .list()
                .into_iter()
                .map(|record| self.offline_view(record))
                .collect(),
            StoreBackendInner::Memory { .. } => Vec::new(),
        }
    }

    fn offline_view(&self, mut record: OfflinePinRecord) -> OfflinePinRecord {
        if let crate::OfflinePinState::Downloading { bytes, .. } = &mut record.state {
            *bytes = self
                .inner
                .availability
                .offline_bytes(&record.asset_root, &record.required_resources);
        }
        record
    }

    /// Insert or replace a durable offline pin.
    ///
    /// Memory stores refuse the operation. A failed durable publish leaves the
    /// previous manifest unchanged, both on disk and in memory.
    ///
    /// # Errors
    ///
    /// `UnsupportedBackend` on a memory store. `OfflineQuotaExceeded` when the
    /// reservation does not fit. `CorruptOfflineManifest` when the manifest
    /// file cannot be trusted. `InvalidKey` when completion's required payloads
    /// are absent or uncommitted. `Io` when checkpointing or publication fails.
    pub fn pin_offline(&self, record: OfflinePinRecord) -> AssetsResult<()> {
        match &self.inner.backend {
            StoreBackendInner::Disk { offline, .. } => offline.index.pin(
                record,
                self.inner.config.offline_quota_bytes,
                &self.inner.availability,
            ),
            StoreBackendInner::Memory { .. } => {
                let _ = record;
                Err(AssetsError::UnsupportedBackend)
            }
        }
    }

    /// Remove a durable offline pin and return an unleased root to streaming eviction.
    ///
    /// An active playback lease still protects the root. Missing keys succeed.
    ///
    /// # Errors
    ///
    /// `UnsupportedBackend` on a memory store. Manifest errors match [`Self::pin_offline`].
    pub fn unpin_offline(&self, key: &OfflinePinKey) -> AssetsResult<()> {
        match &self.inner.backend {
            StoreBackendInner::Disk { offline, .. } => self.unpin_released(offline, key),
            StoreBackendInner::Memory { .. } => Err(AssetsError::UnsupportedBackend),
        }
    }

    fn unpin_released(
        &self,
        offline: &super::disk::OfflineRuntime,
        key: &OfflinePinKey,
    ) -> AssetsResult<()> {
        let Some(removed) = offline.index.unpin(key)? else {
            return Ok(());
        };
        if offline.index.pins_root(&removed.asset_root) {
            return Ok(());
        }
        let bytes = self
            .inner
            .availability
            .offline_resource_bytes(&removed.asset_root)
            .into_values()
            .fold(0, u64::saturating_add);
        if let Err(error) = offline.lru.touch(&removed.asset_root, Some(bytes)) {
            tracing::warn!(
                asset_root = %removed.asset_root,
                %error,
                "offline unpin could not restore the root to the streaming index"
            );
        }
        let pinned = offline.pins.snapshot();
        if pinned.contains(&removed.asset_root) {
            return Ok(());
        }
        if let Err(error) = self.inner.make_room(None, 0) {
            tracing::debug!(%error, "eviction after offline unpin failed");
        }
        Ok(())
    }

    /// Advance an existing offline pin, including a growing unknown total.
    ///
    /// # Errors
    ///
    /// `InvalidKey` when the pin is absent. Other errors match [`Self::pin_offline`].
    pub fn update_offline(&self, record: OfflinePinRecord) -> AssetsResult<()> {
        match &self.inner.backend {
            StoreBackendInner::Disk { offline, .. } => offline.index.update(
                record,
                self.inner.config.offline_quota_bytes,
                &self.inner.availability,
            ),
            StoreBackendInner::Memory { .. } => {
                let _ = record;
                Err(AssetsError::UnsupportedBackend)
            }
        }
    }
}

#[cfg(target_arch = "wasm32")]
impl<S> AssetStore<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    #[must_use]
    pub fn offline_manifest_error(&self) -> Option<String> {
        None
    }

    #[must_use]
    pub fn offline_pin(&self, _key: &OfflinePinKey) -> Option<OfflinePinRecord> {
        None
    }

    #[must_use]
    pub fn offline_pins(&self) -> Vec<OfflinePinRecord> {
        Vec::new()
    }

    /// Insert or replace a durable offline pin.
    ///
    /// # Errors
    ///
    /// Always `UnsupportedBackend`. Wasm stores have no durable manifest.
    pub fn pin_offline(&self, record: OfflinePinRecord) -> AssetsResult<()> {
        let _ = record;
        Err(AssetsError::UnsupportedBackend)
    }

    /// Remove a durable offline pin.
    ///
    /// # Errors
    ///
    /// Always `UnsupportedBackend`. Wasm stores have no durable manifest.
    pub fn unpin_offline(&self, _key: &OfflinePinKey) -> AssetsResult<()> {
        Err(AssetsError::UnsupportedBackend)
    }

    /// Advance an existing offline pin.
    ///
    /// # Errors
    ///
    /// Always `UnsupportedBackend`. Wasm stores have no durable manifest.
    pub fn update_offline(&self, record: OfflinePinRecord) -> AssetsResult<()> {
        let _ = record;
        Err(AssetsError::UnsupportedBackend)
    }
}

#[cfg(test)]
mod tests {
    use kithara_test_utils::kithara;

    use crate::{AssetStore, StorageBackend};

    #[kithara::test(native, flash(false), cfg(not(target_arch = "wasm32")))]
    fn mismatched_voucher_charges_the_file_across_reopens() {
        use std::fs;

        use rkyv::rancor::Error;

        use crate::{AcquisitionResult, ResourceKey, WriteSide, index::schema::AvailabilityFile};

        let dir = tempfile::tempdir().expect("store");
        let open = || {
            AssetStore::builder(crate::test_pools::pools())
                .backend(StorageBackend::Disk {
                    root: dir.path().into(),
                })
                .max_bytes(108)
                .build()
        };
        let key = ResourceKey::relative("first", "page");
        let store = open();
        let AcquisitionResult::Pending(writer) =
            store.acquire_resource(&key, None).expect("acquire")
        else {
            panic!("expected a writer");
        };
        writer.write_at(0, &[1; 108]).expect("write");
        drop(writer.commit(Some(108)).expect("commit"));
        store.checkpoint().expect("checkpoint");
        drop(store);
        let manifest = dir.path().join("_index/availability.bin");
        let bytes = fs::read(&manifest).expect("manifest");
        let mut snapshot = rkyv::from_bytes::<AvailabilityFile, Error>(&bytes).expect("decode");
        snapshot
            .assets
            .get_mut("first")
            .expect("root")
            .resources
            .get_mut("page")
            .expect("page")
            .final_len = Some(109);
        fs::write(
            manifest,
            rkyv::to_bytes::<Error>(&snapshot).expect("encode"),
        )
        .expect("replace");
        let store = open();
        assert_eq!(store.final_len(&key), None);
        assert!(!store.contains_range(&key, 0..108));
        assert!(store.open_resource(&key, None).is_err());
        assert!(
            !store
                .make_room(&ResourceKey::relative("first", "other"), 1)
                .expect("same root")
        );
        store.checkpoint().expect("checkpoint");
        drop(store);
        let store = open();
        assert_eq!(store.final_len(&key), None);
        assert!(!store.make_room(&key, 1).expect("still charged"));
        assert!(dir.path().join("first/page").is_file());
        assert!(
            store
                .make_room(&ResourceKey::relative("second", "page"), 108)
                .expect("admit")
        );
        assert!(!dir.path().join("first/page").exists());
    }

    #[kithara::test(native, flash(false), cfg(not(target_arch = "wasm32")))]
    fn failed_recovery_cannot_advertise_offline_playback() {
        use std::fs;

        use crate::{
            AcquisitionResult, OfflinePinKey, OfflinePinRecord, OfflinePinState, ResourceKey,
            WriteSide,
        };

        let dir = tempfile::tempdir().expect("store");
        let open = || {
            AssetStore::builder(crate::test_pools::pools())
                .backend(StorageBackend::Disk {
                    root: dir.path().into(),
                })
                .max_bytes(4)
                .build()
        };
        let store = open();
        let resource = ResourceKey::relative("track", "page");
        let AcquisitionResult::Pending(writer) =
            store.acquire_resource(&resource, None).expect("acquire")
        else {
            panic!("expected a writer");
        };
        writer.write_at(0, b"data").expect("write");
        drop(writer.commit(Some(4)).expect("commit"));
        let record = OfflinePinRecord {
            key: OfflinePinKey {
                source_identity: "track".into(),
                variant: None,
            },
            asset_root: "track".into(),
            state: OfflinePinState::AvailableOffline { bytes: 4 },
            required_resources: vec!["page".into()],
        };
        store.pin_offline(record.clone()).expect("pin");
        drop(store);
        let manifest = dir.path().join("_index/availability.bin");
        let saved = fs::read(&manifest).expect("snapshot");
        fs::write(&manifest, b"broken").expect("damage");
        let store = open();
        assert!(store.offline_manifest_error().is_some());
        assert!(store.open_resource(&resource, None).is_err());
        let row = store.offline_pin(&record.key).expect("pin");
        assert!(matches!(&row.state, OfflinePinState::Failed { .. }));
        assert_eq!(store.offline_pins(), vec![row]);
        drop(store);
        fs::write(manifest, saved).expect("restore");
        let store = open();
        assert!(store.offline_manifest_error().is_none());
        assert_eq!(store.offline_pin(&record.key), Some(record.clone()));
        assert!(store.open_resource(&resource, None).is_ok());
    }

    #[kithara::test(native, flash(false), cfg(not(target_arch = "wasm32")))]
    fn stale_eviction_candidate_cannot_unlink_a_pending_writer() {
        use crate::{AcquisitionResult, ReadSide, ResourceKey, WriteSide, index::EvictConfig};

        let store = AssetStore::builder(crate::test_pools::pools()).build();
        let super::StoreBackendInner::Disk { offline, .. } = &store.inner.backend else {
            panic!("disk store required");
        };
        let key = ResourceKey::relative("track", "page");
        offline.lru.touch("track", None).expect("register");
        let limits = EvictConfig {
            max_assets: Some(0),
            max_bytes: None,
        };
        let candidates = offline.lru.eviction_candidates(
            &limits,
            &offline.pins.snapshot(),
            &offline.index.pinned_roots(),
        );
        let [root] = candidates.as_slice() else {
            panic!("expected one eviction candidate");
        };
        let AcquisitionResult::Pending(writer) =
            store.acquire_resource(&key, None).expect("acquire")
        else {
            panic!("expected a writer");
        };
        writer.write_at(0, b"data").expect("write");
        let evict = || {
            offline
                .pins
                .evict_unpinned(root, || store.delete_asset(root))
                .expect("evict")
        };
        assert!(!evict());
        let reader = writer.commit(Some(4)).expect("commit");
        let mut bytes = [0; 4];
        assert_eq!(reader.read_at(0, &mut bytes).expect("read"), 4);
        assert_eq!(&bytes, b"data");
        assert!(!evict());
        drop(reader);
        assert!(evict());
        assert_eq!(store.final_len(&key), None);
    }

    #[kithara::test(native, flash(false), cfg(not(target_arch = "wasm32")))]
    fn automatic_eviction_forgets_every_cached_reader_of_the_root() {
        use crate::{AcquisitionResult, ResourceKey, WriteSide};

        let store = AssetStore::builder(crate::test_pools::pools())
            .max_bytes(12)
            .build();
        let cold = ResourceKey::relative("cold", "track.bin");
        let commit = |key: &ResourceKey, data: &[u8]| {
            let AcquisitionResult::Pending(writer) =
                store.acquire_resource(key, None).expect("acquire")
            else {
                panic!("new generation requires a writer");
            };
            writer.write_at(0, data).expect("write");
            drop(
                writer
                    .commit(Some(u64::try_from(data.len()).expect("length")))
                    .expect("commit"),
            );
        };
        commit(&cold, b"cold");
        drop(store.open_resource(&cold, None).expect("cached"));
        for name in ["one", "two"] {
            commit(&ResourceKey::relative("hot", name), b"12345");
        }
        assert_eq!(store.final_len(&cold), None);
        assert!(store.open_resource(&cold, None).is_err());
        commit(&cold, b"new");
    }

    #[kithara::test(native, flash(false), cfg(not(target_arch = "wasm32")))]
    fn admission_excludes_offline_bytes_and_clears_evicted_readers() {
        use crate::{
            AcquisitionResult, OfflinePinKey, OfflinePinRecord, OfflinePinState, ResourceKey,
            WriteSide,
        };

        let store = AssetStore::builder(crate::test_pools::pools())
            .max_assets(1)
            .max_bytes(4)
            .build();
        let [offline, cold, next] =
            ["offline", "cold", "next"].map(|root| ResourceKey::relative(root, "track.bin"));
        let commit = |key: &ResourceKey| {
            let AcquisitionResult::Pending(writer) =
                store.acquire_resource(key, None).expect("acquire")
            else {
                panic!("new generation requires a writer");
            };
            writer.write_at(0, b"data").expect("write");
            drop(writer.commit(Some(4)).expect("commit"));
        };
        commit(&offline);
        store
            .pin_offline(OfflinePinRecord {
                key: OfflinePinKey {
                    source_identity: "offline".into(),
                    variant: None,
                },
                asset_root: "offline".into(),
                state: OfflinePinState::AvailableOffline { bytes: 4 },
                required_resources: vec!["track.bin".into()],
            })
            .expect("pin");
        assert!(store.make_room(&cold, 4).expect("admit cold"));
        commit(&cold);
        drop(store.open_resource(&cold, None).expect("open"));
        assert!(store.make_room(&next, 4).expect("evict cold"));
        assert_eq!(store.final_len(&offline), Some(4));
        assert_eq!(store.final_len(&cold), None);
        commit(&cold);
    }

    #[kithara::test]
    fn clone_shares_one_inner_identity() {
        let store = AssetStore::builder(crate::test_pools::pools())
            .backend(StorageBackend::Memory)
            .build();
        let clone = store.clone();
        let other = AssetStore::builder(crate::test_pools::pools())
            .backend(StorageBackend::Memory)
            .build();

        assert!(store.is_same(&clone));
        assert!(!store.is_same(&other));
    }

    #[kithara::test(native, flash(false), cfg(not(target_arch = "wasm32")))]
    fn close_notifies_after_store_and_resource_owners_release() {
        use crate::{AcquisitionResult, ResourceKey, WriteSide};

        let dir = tempfile::tempdir().expect("cache directory");
        let store = AssetStore::builder(crate::test_pools::pools())
            .backend(StorageBackend::Disk {
                root: dir.path().into(),
            })
            .build();
        let other = store.clone();
        let key = ResourceKey::relative("close-test", "segment.bin");
        let AcquisitionResult::Pending(writer) =
            store.acquire_resource(&key, None).expect("writer")
        else {
            panic!("a new resource has a writer");
        };
        let finished = store.close();
        assert!(
            finished.has_changed().is_ok(),
            "close returns with another owner live"
        );
        drop(other);
        assert!(
            finished.has_changed().is_ok(),
            "the writer still owns the backend"
        );
        writer.write_at(0, b"persisted").expect("write");
        drop(writer.commit(Some(9)).expect("commit"));
        assert!(
            finished.has_changed().is_err(),
            "last release finishes the checkpoint"
        );
        assert_eq!(
            std::fs::read(dir.path().join("close-test/segment.bin")).expect("committed bytes"),
            b"persisted"
        );
        std::fs::remove_dir_all(dir.path()).expect("closed cache is removable");
        assert!(!dir.path().exists());
    }

    #[kithara::test(native, flash(false), cfg(not(target_arch = "wasm32")))]
    fn close_with_an_unset_backend_keeps_the_root_until_the_writer_finishes() {
        use crate::{AcquisitionResult, ResourceKey, WriteSide};

        let store = AssetStore::builder(crate::test_pools::pools()).build();
        let root = store.root_dir().to_path_buf();
        let other = store.clone();
        let key = ResourceKey::relative("close-test", "segment.bin");
        let AcquisitionResult::Pending(writer) =
            store.acquire_resource(&key, None).expect("writer")
        else {
            panic!("a new resource has a writer");
        };
        let finished = store.close();
        assert!(
            finished.has_changed().is_ok(),
            "close returns with another owner live"
        );
        drop(other);
        assert!(
            finished.has_changed().is_ok(),
            "the writer still owns the backend"
        );
        assert!(root.is_dir(), "a surviving writer keeps the throwaway root");
        writer.write_at(0, b"persisted").expect("write");
        drop(writer.commit(Some(9)).expect("commit"));
        assert!(
            finished.has_changed().is_err(),
            "last release finishes the checkpoint"
        );
        assert!(
            !root.exists(),
            "a throwaway root outlived its last backend owner: {}",
            root.display()
        );
    }

    #[kithara::test(native, flash(false), cfg(not(target_arch = "wasm32")))]
    fn an_unset_backend_root_dies_with_its_last_owner() {
        use crate::{AcquisitionResult, ResourceKey};

        let store = AssetStore::builder(crate::test_pools::pools()).build();
        let root = store.root_dir().to_path_buf();
        assert!(root.is_dir(), "the unset backend resolves to a disk root");
        let clone = store.clone();
        drop(store);
        assert!(root.is_dir(), "a live clone keeps the throwaway root");
        let key = ResourceKey::relative("unset-root", "segment.bin");
        let AcquisitionResult::Pending(writer) =
            clone.acquire_resource(&key, None).expect("writer")
        else {
            panic!("a new resource has a writer");
        };
        drop(clone);
        assert!(
            root.is_dir(),
            "a surviving resource writer keeps the throwaway root"
        );
        drop(writer);
        assert!(
            !root.exists(),
            "a throwaway root outlived its last owner: {}",
            root.display()
        );
    }
}
