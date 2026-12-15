pub(super) use kithara_assets::mock::xor_processor;
use kithara_assets::{
    AcquisitionResult, AssetLayout, AssetLayoutRegistry, AssetResource, AssetScope, AssetSource,
    AssetStore, ReadSide, StorageBackend, WriteSide,
};
use kithara_platform::sync::Arc;
use kithara_test_utils::{
    TestTempDir,
    bufpool::{TestPools, pools},
};
use url::Url;

const RESOURCE_NAMESPACE: &str = "test-resource";

#[derive(Debug)]
pub(super) struct LiteralLayout;

impl AssetLayout for LiteralLayout {
    fn path(&self, resource: &AssetResource) -> String {
        let AssetResource::Named { namespace, name } = resource else {
            panic!("literal test layout requires a named resource")
        };
        assert_eq!(namespace, RESOURCE_NAMESPACE);
        name.clone()
    }

    fn root(&self, source: &AssetSource) -> String {
        let AssetSource::Remote {
            discriminator: Some(root),
            ..
        } = source
        else {
            panic!("literal test layout requires an explicit root")
        };
        root.clone()
    }
}

pub(super) fn literal_layouts() -> AssetLayoutRegistry {
    AssetLayoutRegistry::new(Arc::new(LiteralLayout))
}

pub(super) fn source(asset_root: &str) -> AssetSource {
    AssetSource::Remote {
        url: Url::parse("https://cache.test/source").expect("valid test URL"),
        discriminator: Some(asset_root.to_string()),
    }
}

pub(super) fn resource(path: impl Into<String>) -> AssetResource {
    AssetResource::Named {
        namespace: RESOURCE_NAMESPACE.to_string(),
        name: path.into(),
    }
}

pub(super) fn pending<W: WriteSide>(acquisition: AcquisitionResult<W, W::Reader>) -> W {
    let AcquisitionResult::Pending(writer) = acquisition else {
        panic!("expected a Pending writer")
    };
    writer
}

pub(super) fn write_commit<W: WriteSide>(
    acquisition: AcquisitionResult<W, W::Reader>,
    data: &[u8],
) {
    let writer = pending(acquisition);
    writer.write_at(0, data).expect("write_at");
    drop(
        writer
            .commit(Some(data.len() as u64))
            .expect("commit resource"),
    );
}

pub(super) fn memory_store() -> AssetStore<TestPools> {
    AssetStore::builder(pools())
        .backend(StorageBackend::Memory)
        .layouts(literal_layouts())
        .build()
}

pub(super) fn memory_store_cached(capacity: usize) -> AssetStore<TestPools> {
    AssetStore::builder(pools())
        .backend(StorageBackend::Memory)
        .cache_capacity(
            std::num::NonZeroUsize::new(capacity).expect("cache capacity must be non-zero"),
        )
        .layouts(literal_layouts())
        .build()
}

pub(super) fn disk_store(temp_dir: &TestTempDir) -> AssetStore<TestPools> {
    AssetStore::builder(pools())
        .backend(platform::test_backend(temp_dir))
        .layouts(literal_layouts())
        .build()
}

pub(super) fn asset_scope(temp_dir: &TestTempDir, asset_root: &str) -> AssetScope<TestPools> {
    disk_store(temp_dir)
        .scope::<LiteralLayout>(&source(asset_root))
        .expect("scope")
}

#[cfg(not(target_arch = "wasm32"))]
pub(super) fn asset_scope_limited(
    temp_dir: &TestTempDir,
    asset_root: &str,
    max_assets: Option<usize>,
) -> AssetScope<TestPools> {
    AssetStore::builder(pools())
        .backend(platform::test_backend(temp_dir))
        .maybe_max_assets(max_assets)
        .layouts(literal_layouts())
        .build()
        .scope::<LiteralLayout>(&source(asset_root))
        .expect("scope")
}

#[cfg(not(target_arch = "wasm32"))]
pub(super) fn asset_scope_bytes(
    temp_dir: &TestTempDir,
    asset_root: &str,
    max_bytes: Option<u64>,
    cancel: kithara_platform::CancelToken,
) -> AssetScope<TestPools> {
    AssetStore::builder(pools())
        .backend(platform::test_backend(temp_dir))
        .maybe_max_bytes(max_bytes)
        .cancel(cancel)
        .layouts(literal_layouts())
        .build()
        .scope::<LiteralLayout>(&source(asset_root))
        .expect("scope")
}

/// Reads up to `len` bytes from `reader` at `offset`.
pub(super) fn read_bytes<R: ReadSide>(reader: &R, offset: u64, len: usize) -> Vec<u8> {
    let mut buf = pools()
        .get_with_len::<u8>(len)
        .expect("read buffer fits the test pool budget");
    let read = reader.read_at(offset, &mut buf).unwrap_or(0);
    buf[..read].to_vec()
}

/// Native tests keep their bytes on disk under the test's temp dir.
#[cfg(not(target_arch = "wasm32"))]
pub(super) mod platform {
    use std::{collections::HashSet, fs, path::Path};

    use kithara_assets::{
        AssetResourceState, AssetStore, Assets, AssetsResult, ResourceKey, StorageBackend,
        index::{PinDurability, PinsIndex as InnerPinsIndex},
    };
    use kithara_test_utils::{
        TestTempDir,
        bufpool::{TestPools, pools},
    };

    pub(crate) fn test_backend(temp_dir: &TestTempDir) -> StorageBackend {
        StorageBackend::Disk {
            root: temp_dir.path().into(),
        }
    }

    pub(crate) fn asset_dir_exists(root: &Path, asset_root: &str) -> bool {
        root.join(asset_root).exists()
    }

    /// `true` when `key` resolves to a committed resource.
    pub(crate) fn has_committed_resource(store: &AssetStore<TestPools>, key: &ResourceKey) -> bool {
        matches!(
            store.resource_state(key),
            Ok(AssetResourceState::Committed { .. })
        )
    }

    /// Disk-backed pins index at `<root_dir>/_index/pins.bin` of `assets`, with
    /// whole-set `load` / `store`.
    pub(crate) struct PinsIndex {
        inner: InnerPinsIndex,
    }

    impl PinsIndex {
        pub(crate) fn load(&self) -> HashSet<String> {
            self.inner.snapshot()
        }

        pub(crate) fn open<A: Assets>(assets: &A) -> Self {
            let path = assets.root_dir().join("_index").join("pins.bin");
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).expect("create the pins index directory");
            }
            Self {
                inner: InnerPinsIndex::with_persist_at(path, pools().get::<u8>()),
            }
        }

        pub(crate) fn store(&self, pins: &HashSet<String>) -> AssetsResult<()> {
            let current = self.inner.snapshot();
            for outdated in current.difference(pins) {
                self.inner.remove(outdated, PinDurability::Durable)?;
            }
            for added in pins.difference(&current) {
                self.inner.add(added, PinDurability::Durable)?;
            }
            self.inner.flush()
        }
    }
}

/// Wasm has no filesystem: tests keep their bytes in memory.
#[cfg(target_arch = "wasm32")]
pub(super) mod platform {
    use kithara_assets::StorageBackend;
    use kithara_test_utils::TestTempDir;

    pub(crate) fn test_backend(_: &TestTempDir) -> StorageBackend {
        StorageBackend::Memory
    }
}
