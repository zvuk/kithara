#![forbid(unsafe_code)]

use std::{
    error::Error as StdError,
    sync::atomic::AtomicBool,
    task::{Context, Poll},
};

use kithara::{
    abr::Abr,
    assets::{AssetStore, StorageBackend},
    download::{Downloader, DownloaderConfig, FetchCmd, Peer},
    hls::{Hls, HlsConfig},
    net::NetOptions,
    platform::{
        CancelToken,
        sync::Arc,
        time::{self, Duration},
    },
    stream::Stream,
};
use kithara_integration_tests::{
    CreatedHls,
    bufpool_ext::{TestPools, pools},
    hls_server::test_pattern_hls,
    waits::wait_thread_count_quiesced,
};
use kithara_test_utils::{TestTempDir, temp_dir};

/// A peer that behaves like `HlsPeer`: `poll_next` never returns
/// `Ready(None)` — always `Pending`.
struct ImmortalPeer {
    cancel: CancelToken,
    _polled: AtomicBool,
}

impl ImmortalPeer {
    fn new() -> Self {
        Self {
            cancel: CancelToken::never(),
            _polled: AtomicBool::new(false),
        }
    }
}

impl Abr for ImmortalPeer {
    fn cancel(&self) -> CancelToken {
        self.cancel.clone()
    }
}

impl Peer for ImmortalPeer {
    fn poll_next(&self, _cx: &mut Context<'_>, _budget: usize) -> Poll<Option<Vec<FetchCmd>>> {
        Poll::Pending
    }
}

/// Registry-level RED test.
///
/// After dropping the `PeerHandle`, the registered `Arc<dyn Peer>`
/// should eventually be released by the Downloader. If it isn't, the
/// strong count never drops to 1.
#[kithara::test(native, tokio, timeout(Long), hang_timeout_secs(3))]
async fn red_registry_never_unregisters_pending_peer() -> Result<(), Box<dyn StdError + Send + Sync>>
{
    let cancel = CancelToken::never();
    let downloader = Downloader::new(
        DownloaderConfig::for_client(kithara_integration_tests::TestServerHelper::shared_client(
            NetOptions::default(),
            CancelToken::never(),
        ))
        .runtime(kithara::platform::tokio::runtime::Handle::current())
        .cancel(cancel.clone())
        .build(),
    );

    let peer: Arc<ImmortalPeer> = Arc::new(ImmortalPeer::new());
    let peer_dyn: Arc<dyn Peer> = peer.clone();
    let handle = downloader.register(peer_dyn.clone(), None);
    drop(peer_dyn);

    assert!(
        Arc::strong_count(&peer) >= 2,
        "expected at least 2 strong refs (local + registry), got {}",
        Arc::strong_count(&peer)
    );

    drop(handle);

    for _ in 0..20 {
        time::sleep(Duration::from_millis(50)).await;
        if Arc::strong_count(&peer) == 1 {
            break;
        }
    }

    let final_refs = Arc::strong_count(&peer);
    assert_eq!(
        final_refs, 1,
        "Registry leaked peer: strong_count={} after dropping PeerHandle (expected 1 — only local clone)",
        final_refs
    );

    cancel.cancel();
    Ok(())
}

/// HLS-side RED test — exercises the same defect through a real
/// `Stream::<Hls<TestPools>>`. After the source is dropped, the `HlsPeer` should
/// be released. This test creates many streams against a single
/// shared Downloader and asserts that the OS thread count does not
/// grow proportionally.
#[kithara::test(
    native,
    tokio,
    timeout(Heavy),
    hang_timeout_secs(10),
    flash(false),
    ignore(flash, "real-clock CPU work; runs in real-clock lane")
)]
async fn red_hls_source_drop_leaks_peer(
    #[future(awt)] test_pattern_hls: CreatedHls,
    temp_dir: TestTempDir,
) -> Result<(), Box<dyn StdError + Send + Sync>> {
    const SETTLE_BUDGET: Duration = Duration::from_secs(5);
    const ITERATIONS: usize = 10;

    let hls = test_pattern_hls;
    let url = hls.master_url();
    let pools = pools();

    let downloader = Downloader::new(
        DownloaderConfig::for_client(kithara_integration_tests::TestServerHelper::shared_client(
            NetOptions::default(),
            CancelToken::never(),
        ))
        .runtime(kithara::platform::tokio::runtime::Handle::current())
        .cancel(CancelToken::never())
        .build(),
    );

    {
        let store = AssetStore::builder(pools.clone())
            .backend(StorageBackend::Disk {
                root: temp_dir.path().to_path_buf(),
            })
            .build();
        let stream = Stream::<Hls<TestPools>>::new(
            HlsConfig::for_url(url.clone())
                .store(store)
                .pools(pools.clone())
                .cancel(CancelToken::never())
                .downloader(downloader.clone())
                .build(),
        )
        .await?;
        drop(stream);
    }

    let threads_baseline = wait_thread_count_quiesced(SETTLE_BUDGET).await;

    for i in 0..ITERATIONS {
        let store = AssetStore::builder(pools.clone())
            .backend(StorageBackend::Disk {
                root: temp_dir.path().to_path_buf(),
            })
            .build();
        let stream = Stream::<Hls<TestPools>>::new(
            HlsConfig::for_url(url.clone())
                .store(store)
                .pools(pools.clone())
                .cancel(CancelToken::never())
                .downloader(downloader.clone())
                .build(),
        )
        .await?;
        drop(stream);
        let threads = wait_thread_count_quiesced(SETTLE_BUDGET).await;
        tracing::info!(iter = i, threads, "post-drop");
    }

    let threads_after = wait_thread_count_quiesced(SETTLE_BUDGET).await;
    let growth = threads_after.saturating_sub(threads_baseline);

    assert!(
        growth < 2,
        "OS thread count grew by {} over {} iterations (baseline={}, after={}). \
         Growth indicates peers/tasks aren't being cleaned up on HlsSource drop.",
        growth,
        ITERATIONS,
        threads_baseline,
        threads_after,
    );

    Ok(())
}
