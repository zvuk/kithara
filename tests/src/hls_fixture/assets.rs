#[cfg(not(target_arch = "wasm32"))]
use kithara::assets::StorageBackend;
use kithara::{
    assets::{
        AssetLayout, AssetLayoutRegistry, AssetResource, AssetScope, AssetSource, AssetStore,
        DefaultLayout,
    },
    download::{Downloader, DownloaderConfig, Peer, PeerHandle},
    hls::{Hls, KeyStore, PlaylistCache},
    net::{HttpClient, NetOptions},
    platform::{CancelToken, sync::Arc},
};
#[cfg(not(target_arch = "wasm32"))]
use kithara_test_utils::TestTempDir;
use url::Url;

use crate::bufpool_ext::{Pools, TestPools, pools};

/// Wrapper for test assets with temp directory lifetime management
pub struct TestAssets {
    assets: AssetStore<TestPools>,
    pools: Pools,
    source: AssetSource,
    #[cfg(not(target_arch = "wasm32"))]
    _temp_dir: Arc<TestTempDir>,
}

#[derive(Debug)]
struct TestHlsLayout;

impl AssetLayout for TestHlsLayout {
    fn path(&self, resource: &AssetResource) -> String {
        DefaultLayout.path(resource)
    }

    fn root(&self, source: &AssetSource) -> String {
        let AssetSource::Remote {
            discriminator: Some(root),
            ..
        } = source
        else {
            panic!("test HLS source must carry its literal root")
        };
        root.clone()
    }
}

fn test_source(asset_root: &str) -> AssetSource {
    AssetSource::Remote {
        url: Url::parse("https://cache.test/master.m3u8").expect("valid test URL"),
        discriminator: Some(asset_root.to_string()),
    }
}

fn test_layouts() -> AssetLayoutRegistry {
    AssetLayoutRegistry::default().with::<Hls<TestPools>>(Arc::new(TestHlsLayout))
}

impl TestAssets {
    /// Scope bound to this fixture's `asset_root`, mirroring how
    /// `Hls::create` scopes its per-stream store.
    pub fn scope(&self) -> AssetScope<TestPools> {
        self.assets
            .scope::<Hls<TestPools>>(&self.source)
            .expect("valid test HLS source")
    }

    delegate::delegate! {
        to self {
            #[field(&assets)]
            pub const fn assets(&self) -> &AssetStore<TestPools>;
            #[field(&pools)]
            pub const fn pools(&self) -> &Pools;
        }
    }
}

/// Create test assets with default "test-hls" root
pub fn create_test_assets() -> TestAssets {
    create_test_assets_with_root("test-hls")
}

/// Create test assets with custom asset root.
pub fn create_test_assets_with_root(asset_root: &str) -> TestAssets {
    let pools = pools();
    let builder = AssetStore::builder(pools.clone());

    #[cfg(not(target_arch = "wasm32"))]
    let (builder, temp_dir) = {
        let temp_dir = Arc::new(TestTempDir::new());
        let builder = builder.backend(StorageBackend::Disk {
            root: temp_dir.path().to_path_buf(),
        });
        (builder, temp_dir)
    };

    let assets = builder
        .cancel(CancelToken::never())
        .layouts(test_layouts())
        .build();

    TestAssets {
        assets,
        pools,
        source: test_source(asset_root),
        #[cfg(not(target_arch = "wasm32"))]
        _temp_dir: temp_dir,
    }
}

/// Create a test HTTP client with default options that serves the shared
/// fixture server in memory, so its requests stay on the test clock.
#[cfg(not(target_arch = "wasm32"))]
pub fn create_test_net() -> HttpClient {
    crate::test_server::TestServerHelper::shared_client(NetOptions::default(), CancelToken::never())
}

/// Create test HTTP client with default options
#[cfg(target_arch = "wasm32")]
pub fn create_test_net() -> HttpClient {
    HttpClient::new(NetOptions::default(), pools(), CancelToken::never())
}

/// Create a private test [`Downloader`] with a fresh cancel token.
pub fn create_test_downloader() -> Downloader {
    Downloader::new({
        let config = DownloaderConfig::for_client(create_test_net());
        #[cfg(not(target_arch = "wasm32"))]
        let config = config.runtime(kithara::platform::tokio::runtime::Handle::current());
        config.build()
    })
}

/// Create a private test [`PeerHandle`] through `Downloader::register`.
fn create_test_peer_handle() -> PeerHandle {
    struct TestPeer {
        cancel: CancelToken,
    }

    impl kithara::abr::Abr for TestPeer {
        fn cancel(&self) -> CancelToken {
            self.cancel.clone()
        }
    }

    impl Peer for TestPeer {}
    let cancel = CancelToken::never();
    let client = create_test_net();
    let dl = Downloader::new({
        let config = DownloaderConfig::for_client(client).cancel(cancel.child());
        #[cfg(not(target_arch = "wasm32"))]
        let config = config.runtime(kithara::platform::tokio::runtime::Handle::current());
        config.build()
    });
    dl.register(
        Arc::new(TestPeer {
            cancel: cancel.clone(),
        }),
        None,
    )
}

/// Build a test [`PlaylistCache`] backed by the supplied
/// [`TestAssets`] + a fresh private [`PeerHandle`].
pub fn test_playlist_cache(assets: &TestAssets, _net: HttpClient) -> PlaylistCache<TestPools> {
    PlaylistCache::new(
        assets.scope(),
        create_test_peer_handle(),
        assets.pools().clone(),
    )
}

/// Build a test [`KeyStore`] backed by a fresh [`PeerHandle`] and
/// the supplied [`TestAssets`]. Mirrors the production constructor in
/// `Hls::create` so integration tests exercise the same wiring.
pub fn test_key_store(
    assets: &TestAssets,
    key_registry: Option<kithara::drm::KeyProcessorRegistry>,
) -> KeyStore<TestPools> {
    KeyStore::new(
        create_test_peer_handle(),
        assets.scope(),
        kithara::events::EventBus::new(8),
        None,
        key_registry,
        assets.pools().clone(),
    )
}

/// Fixture: test assets
#[kithara::fixture]
pub fn assets_fixture() -> TestAssets {
    create_test_assets()
}

/// Fixture: test HTTP client
#[kithara::fixture]
pub fn net_fixture() -> HttpClient {
    create_test_net()
}

/// Native-only cache inspection: the on-disk inventory of one HLS asset root.
#[cfg(not(target_arch = "wasm32"))]
mod native {
    use std::{
        io,
        path::{Path, PathBuf},
    };

    use kithara::assets::AssetScope;

    use crate::bufpool_ext::TestPools;

    /// Files persisted below one HLS asset root.
    ///
    /// # Errors
    /// Returns an error when the cache directory cannot be inspected.
    pub fn cached_files(scope: &AssetScope<TestPools>, root: &Path) -> io::Result<Vec<PathBuf>> {
        let root = root.join(scope.asset_root());
        let mut files = Vec::new();
        collect_cached_files(&root, &mut files)?;
        Ok(files)
    }

    fn collect_cached_files(root: &Path, files: &mut Vec<PathBuf>) -> io::Result<()> {
        let entries = match root.read_dir() {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error),
        };
        for entry in entries {
            let entry = entry?;
            let path = entry.path();
            if entry.file_type()?.is_dir() {
                collect_cached_files(&path, files)?;
            } else {
                files.push(path);
            }
        }
        Ok(())
    }
}

#[cfg(not(target_arch = "wasm32"))]
pub use native::cached_files;
