use std::path::Path;

use kithara_assets::{AssetStore, FlushHub, StorageBackend};
use kithara_platform::sync::Arc;
use kithara_test_utils::bufpool::{TestPools, pools};

pub(crate) fn disk_store_with_hub(root: &Path, hub: Arc<FlushHub>) -> AssetStore<TestPools> {
    AssetStore::builder(pools())
        .backend(StorageBackend::Disk { root: root.into() })
        .flush_hub(hub)
        .build()
}
