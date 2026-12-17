use std::path::Path;

use kithara_assets::{AssetStore, StorageBackend};
use kithara_test_utils::bufpool::{TestPools, pools};

pub(crate) fn disk_store(root: &Path) -> AssetStore<TestPools> {
    AssetStore::builder(pools())
        .backend(StorageBackend::Disk { root: root.into() })
        .build()
}
