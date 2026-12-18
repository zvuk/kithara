use std::path::Path;

use kithara::assets::{AssetStore, StorageBackend};
use kithara_integration_tests::bufpool_ext::{Pools, TestPools};

pub(crate) fn memory_store(pools: Pools) -> AssetStore<TestPools> {
    AssetStore::builder(pools)
        .backend(StorageBackend::Memory)
        .build()
}

pub(crate) fn disk_store(pools: Pools, root: &Path) -> AssetStore<TestPools> {
    AssetStore::builder(pools)
        .backend(StorageBackend::Disk {
            root: root.to_path_buf(),
        })
        .build()
}
