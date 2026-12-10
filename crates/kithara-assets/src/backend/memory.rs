#![forbid(unsafe_code)]

use std::{
    io::{Error as IoError, ErrorKind},
    path::Path,
    sync::Weak,
};

use dashmap::DashMap;
use kithara_bufpool::{HasPool, PoolRegion};
use kithara_platform::{CancelToken, sync::Arc};
use kithara_storage::{
    AvailabilityObserver, MemOptions, MemResource, Resource, ResourceStatus, StorageResource,
};

use super::AssetDeleter;
use crate::{
    decorator::{Assets, Capabilities},
    error::{AssetsError, AssetsResult},
    index::{AvailabilityIndex, PinDurability, ScopedAvailabilityObserver},
    layout::ResourceKey,
    resource::{AcquisitionResult, AssetResourceState, BaseReader, BaseWriter, RequestIdentity},
    store::{AssetStoreConfig, AssetStoreConfigOwnerAccess, StorageBackend},
};

/// Composite cache key for mem-backed active resources.
///
/// Identity is part of the key so distinct request identities under the same resource
/// key yield distinct inflight handles. The `ResourceKey` already carries the asset
/// namespace.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(crate) struct MemCacheKey {
    identity: Option<RequestIdentity>,
    key: ResourceKey,
}

impl MemCacheKey {
    fn new(key: &ResourceKey, identity: Option<&RequestIdentity>) -> Self {
        Self {
            key: key.clone(),
            identity: identity.cloned(),
        }
    }
}

/// In-memory [`Assets`] implementation.
///
/// Shares existing [`MemResource`] instances for the same composite key
/// (`asset_root`, `ResourceKey`, `RequestIdentity`) via an internal weak
/// cache. Distinct `asset_roots` stay isolated by construction.
#[derive_where::derive_where(Clone)]
#[derive(derive_more::Debug, kithara_config::ConfigOwner)]
#[config_owner(AssetStoreConfig<S>, config)]
pub struct MemAssetStore<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    /// Weak cache of active resources to ensure sharing.
    #[debug("{:?}", self.active_resources.len())]
    active_resources: Arc<DashMap<MemCacheKey, Weak<StorageResource>>>,
    /// Single canonical removal channel. Synchronises in-memory
    /// `active_resources` clearing with the [`AvailabilityIndex`].
    /// See [`AssetDeleter`].
    #[debug(skip)]
    deleter: Arc<dyn AssetDeleter>,
    availability: AvailabilityIndex,
    #[debug(skip)]
    cancel: CancelToken,
    #[debug(skip)]
    config: Arc<AssetStoreConfig<S>>,
}

#[derive(Debug)]
pub(crate) struct MemAssetDeleter {
    active_resources: Arc<DashMap<MemCacheKey, Weak<StorageResource>>>,
    availability: AvailabilityIndex,
    lru: crate::index::LruIndex,
    pins: crate::index::PinsIndex,
}

impl MemAssetDeleter {
    pub(crate) const fn new(
        availability: AvailabilityIndex,
        pins: crate::index::PinsIndex,
        lru: crate::index::LruIndex,
        active_resources: Arc<DashMap<MemCacheKey, Weak<StorageResource>>>,
    ) -> Self {
        Self {
            active_resources,
            availability,
            lru,
            pins,
        }
    }
}

impl AssetDeleter for MemAssetDeleter {
    fn delete_asset(&self, asset_root: &str) -> AssetsResult<()> {
        self.active_resources
            .retain(|k, _| k.key.asset_root() != Some(asset_root));
        self.availability.clear_root(asset_root);
        let pins_result = self
            .pins
            .remove(asset_root, PinDurability::Durable)
            .map(|_| ());
        let lru_result = self.lru.remove(asset_root);
        pins_result.and(lru_result)
    }

    fn remove_resource(&self, key: &ResourceKey) -> AssetsResult<()> {
        if key.is_absolute() {
            return Err(AssetsError::InvalidKey);
        }
        self.active_resources.retain(|k, _| k.key != *key);
        self.availability.remove(key);
        Ok(())
    }
}

/// Setup for [`MemAssetStore::with_availability_and_deleter`]: the `cancel`
/// token, optional `mem_resource_capacity`, the shared `availability` index,
/// the `active_resources` map, and the canonical `deleter`.
pub(crate) struct MemStoreSetup<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    pub(crate) active_resources: Arc<DashMap<MemCacheKey, Weak<StorageResource>>>,
    pub(crate) deleter: Arc<dyn AssetDeleter>,
    pub(crate) availability: AvailabilityIndex,
    pub(crate) cancel: CancelToken,
    pub(crate) config: Arc<AssetStoreConfig<S>>,
}

impl<S> MemAssetStore<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    /// Create a new in-memory asset store with its own unshared
    /// [`AvailabilityIndex`].
    #[must_use]
    pub fn new(
        cancel: CancelToken,
        mem_resource_capacity: Option<usize>,
        pools: PoolRegion<S>,
    ) -> Self {
        Self::with_availability(
            cancel,
            mem_resource_capacity,
            AvailabilityIndex::new(),
            pools,
        )
    }

    fn scoped_observer(&self, key: &ResourceKey) -> Arc<dyn AvailabilityObserver> {
        ScopedAvailabilityObserver::new(key.clone(), self.availability.clone())
    }

    /// Like [`MemAssetStore::new`] but shares the given aggregate
    /// availability handle.
    pub(crate) fn with_availability(
        cancel: CancelToken,
        mem_resource_capacity: Option<usize>,
        availability: AvailabilityIndex,
        pools: PoolRegion<S>,
    ) -> Self {
        let active_resources = Arc::new(DashMap::new());
        let pins = crate::index::PinsIndex::ephemeral();
        let lru = crate::index::LruIndex::ephemeral();
        let deleter: Arc<dyn AssetDeleter> = Arc::new(MemAssetDeleter::new(
            availability.clone(),
            pins,
            lru,
            Arc::clone(&active_resources),
        ));
        let config = Arc::new(
            AssetStoreConfig::for_pools(pools)
                .backend(StorageBackend::Memory)
                .cancel(cancel.clone())
                .maybe_mem_resource_capacity(mem_resource_capacity)
                .into_config(),
        );
        Self::with_availability_and_deleter(MemStoreSetup {
            active_resources,
            deleter,
            availability,
            cancel,
            config,
        })
    }

    /// Like [`Self::with_availability`] but accepts a pre-built
    /// [`AssetDeleter`] so the production builder can share the same
    /// deleter instance with the LRU evictor (`EvictAssets`).
    pub(crate) fn with_availability_and_deleter(setup: MemStoreSetup<S>) -> Self {
        let MemStoreSetup {
            active_resources,
            deleter,
            availability,
            config,
            cancel,
        } = setup;
        Self {
            active_resources,
            deleter,
            availability,
            cancel,
            config,
        }
    }
}

impl<S> Assets for MemAssetStore<S>
where
    S: HasPool<u8> + Send + Sync + 'static,
{
    type ActiveRes = BaseWriter;
    type Context = ();
    type ReadyRes = BaseReader;

    fn acquire_resource_with_ctx(
        &self,
        key: &ResourceKey,
        identity: Option<&RequestIdentity>,
        _ctx: Option<Self::Context>,
    ) -> AssetsResult<AcquisitionResult<BaseWriter, BaseReader>> {
        if let Some(path) = key.as_absolute_path() {
            return platform::open_absolute_resource(path, &self.cancel)
                .map(AcquisitionResult::Ready);
        }

        if key.rel_path().is_some_and(str::is_empty) {
            return Err(AssetsError::InvalidKey);
        }

        let cache_key = MemCacheKey::new(key, identity);
        if let Some(weak) = self.active_resources.get(&cache_key)
            && let Some(res) = weak.upgrade()
        {
            let storage = (*res).clone();
            if matches!(storage.status(), ResourceStatus::Committed { .. }) {
                return Ok(AcquisitionResult::Ready(BaseReader::new(storage)));
            }
            return Ok(AcquisitionResult::Pending(BaseWriter::new(storage)));
        }

        let options = MemOptions::builder()
            .buffer(self.config.pools.get::<u8>())
            .maybe_capacity(
                self.mem_resource_capacity()
                    .filter(|capacity| *capacity > 0),
            )
            .build();
        let mem: MemResource = Resource::open_with_observer(
            self.cancel.clone(),
            options,
            Some(self.scoped_observer(key)),
        )
        .map_err(AssetsError::Storage)?;

        let shared = Arc::new(StorageResource::from(mem));
        self.active_resources
            .insert(cache_key, Arc::downgrade(&shared));

        Ok(AcquisitionResult::Pending(BaseWriter::new(
            (*shared).clone(),
        )))
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities::empty()
    }

    fn open_resource_with_ctx(
        &self,
        key: &ResourceKey,
        identity: Option<&RequestIdentity>,
        _ctx: Option<Self::Context>,
    ) -> AssetsResult<BaseReader> {
        if let Some(path) = key.as_absolute_path() {
            return platform::open_absolute_resource(path, &self.cancel);
        }

        if key.rel_path().is_some_and(str::is_empty) {
            return Err(AssetsError::InvalidKey);
        }

        let cache_key = MemCacheKey::new(key, identity);
        if let Some(weak) = self.active_resources.get(&cache_key)
            && let Some(res) = weak.upgrade()
        {
            return Ok(BaseReader::new((*res).clone()));
        }

        Err(IoError::new(ErrorKind::NotFound, "resource missing").into())
    }

    fn resource_state(&self, key: &ResourceKey) -> AssetsResult<AssetResourceState> {
        if let Some(path) = key.as_absolute_path() {
            return platform::absolute_resource_state(path);
        }

        if key.rel_path().is_some_and(str::is_empty) {
            return Err(AssetsError::InvalidKey);
        }

        Ok(AssetResourceState::Missing)
    }

    fn root_dir(&self) -> &Path {
        Path::new("")
    }

    delegate::delegate! {
        to self.deleter {
            fn delete_asset(&self, asset_root: &str) -> AssetsResult<()>;
            fn remove_resource(&self, key: &ResourceKey) -> AssetsResult<()>;
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
mod platform {
    use std::{fs, io::ErrorKind, path::Path};

    use kithara_platform::CancelToken;

    use crate::{
        error::AssetsResult,
        resource::{AssetResourceState, BaseReader},
    };

    pub(super) fn open_absolute_resource(
        path: &Path,
        cancel: &CancelToken,
    ) -> AssetsResult<BaseReader> {
        Ok(BaseReader::open_read_only_file(path, cancel)?)
    }

    pub(super) fn absolute_resource_state(path: &Path) -> AssetsResult<AssetResourceState> {
        match fs::metadata(path) {
            Ok(metadata) => Ok(AssetResourceState::Committed {
                final_len: Some(metadata.len()),
            }),
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(AssetResourceState::Missing),
            Err(error) => Err(error.into()),
        }
    }
}

#[cfg(target_arch = "wasm32")]
mod platform {
    use std::path::Path;

    use kithara_platform::CancelToken;

    use crate::{
        error::{AssetsError, AssetsResult},
        resource::{AssetResourceState, BaseReader},
    };

    pub(super) fn open_absolute_resource(_: &Path, _: &CancelToken) -> AssetsResult<BaseReader> {
        Err(AssetsError::InvalidKey)
    }

    pub(super) fn absolute_resource_state(_: &Path) -> AssetsResult<AssetResourceState> {
        Err(AssetsError::InvalidKey)
    }
}

#[cfg(test)]
mod tests {
    use kithara_platform::time::Duration;
    use kithara_test_utils::kithara;

    use super::*;
    use crate::resource::{AcquisitionResult, ReadSide, WriteSide};

    fn make_mem_store() -> MemAssetStore<crate::test_pools::TestPools> {
        MemAssetStore::new(CancelToken::never(), None, crate::test_pools::pools())
    }

    fn pending(acq: AcquisitionResult<BaseWriter, BaseReader>) -> BaseWriter {
        match acq {
            AcquisitionResult::Pending(w) => w,
            AcquisitionResult::Ready(_) | AcquisitionResult::Joined(_) => {
                panic!("expected a fresh Pending writer")
            }
        }
    }

    #[kithara::test(timeout(Duration::from_secs(5)))]
    fn acquire_creates_mem_resource() {
        let store = make_mem_store();
        let key = ResourceKey::relative("test_asset", "seg_0.m4s");

        let writer = pending(store.acquire_resource(&key, None).unwrap());
        assert!(
            writer.reader().path().is_none(),
            "mem-backed resource has no on-disk path"
        );
    }

    #[kithara::test(timeout(Duration::from_secs(5)))]
    fn write_commit_read_roundtrip() {
        let store = make_mem_store();
        let key = ResourceKey::relative("test_asset", "seg_0.m4s");

        let writer = pending(store.acquire_resource(&key, None).unwrap());
        writer.write_at(0, b"segment data").unwrap();
        let reader = writer.commit(Some(12)).unwrap();

        let mut buf = [0u8; 12];
        let n = reader.read_at(0, &mut buf).unwrap();
        assert_eq!(n, 12);
        assert_eq!(&buf, b"segment data");
    }

    #[kithara::test(timeout(Duration::from_secs(5)))]
    fn no_path_for_mem_resources() {
        let store = make_mem_store();
        let key = ResourceKey::relative("test_asset", "seg_0.m4s");

        let writer = pending(store.acquire_resource(&key, None).unwrap());
        assert!(writer.reader().path().is_none());
    }

    #[kithara::test]
    fn mem_store_capabilities() {
        let store = make_mem_store();
        let caps = store.capabilities();
        assert!(!caps.contains(Capabilities::EVICT));
        assert!(!caps.contains(Capabilities::LEASE));
    }

    #[cfg(not(target_arch = "wasm32"))]
    mod native {
        use kithara_test_utils::kithara;

        use super::{Assets, AssetsError, ResourceKey, make_mem_store};

        #[kithara::test]
        fn direct_store_cannot_remove_absolute_resource() {
            let dir = tempfile::tempdir().unwrap();
            let file_path = dir.path().join("local_audio.mp3");
            std::fs::write(&file_path, b"fake audio data").unwrap();
            let store = make_mem_store();
            let key = ResourceKey::absolute(&file_path).expect("absolute test path");

            assert!(matches!(
                store.remove_resource(&key),
                Err(AssetsError::InvalidKey)
            ));
            assert_eq!(std::fs::read(file_path).unwrap(), b"fake audio data");
        }
    }

    #[cfg(target_arch = "wasm32")]
    mod wasm {
        use kithara_test_utils::kithara;

        use super::{Assets, AssetsError, ResourceKey, make_mem_store};

        #[kithara::test]
        fn absolute_resources_are_rejected_without_a_filesystem() {
            let store = make_mem_store();
            let key = ResourceKey::absolute("/local_audio.mp3").expect("absolute test path");

            assert!(matches!(
                store.acquire_resource(&key, None),
                Err(AssetsError::InvalidKey)
            ));
            assert!(matches!(
                store.open_resource(&key, None),
                Err(AssetsError::InvalidKey)
            ));
            assert!(matches!(
                store.resource_state(&key),
                Err(AssetsError::InvalidKey)
            ));
        }
    }
}
