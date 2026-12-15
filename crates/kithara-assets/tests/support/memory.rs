use kithara_assets::{AssetStore, StorageBackend};
use kithara_test_utils::bufpool::{TestPools, pools};

pub(crate) fn memory_store() -> AssetStore<TestPools> {
    AssetStore::builder(pools())
        .backend(StorageBackend::Memory)
        .build()
}
