#![forbid(unsafe_code)]

use std::sync::atomic::{AtomicUsize, Ordering};

use axum::{Router, routing::get};
use bytes::Bytes;
use kithara_assets::{
    AcquisitionResult, AssetResource, AssetResourceState, AssetScope, AssetSource, AssetStore,
    ResourceKey, StorageBackend, WriteSide,
};
use kithara_download::{Downloader, DownloaderConfig, Peer};
use kithara_net::{HttpClient, NetOptions};
use kithara_platform::{
    CancelToken,
    sync::{Arc, Notify},
    tokio::task::spawn,
};
use kithara_test_utils::{TestHttpServer, kithara};
use tempfile::tempdir;
use url::Url;

use super::PlaylistCache;
use crate::HlsError;

const VALID_MASTER: &[u8] = b"#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=128000\naudio.m3u8\n";

type TestAssetScope = AssetScope<crate::test_pools::TestPools>;
type TestAssetStore = AssetStore<crate::test_pools::TestPools>;
type TestPlaylistCache = PlaylistCache<crate::test_pools::TestPools>;

struct MockPeer {
    cancel: CancelToken,
}

impl kithara_abr::Abr for MockPeer {
    fn cancel(&self) -> CancelToken {
        self.cancel.clone()
    }
}

impl Peer for MockPeer {}

async fn playlist_server(body: Bytes) -> (TestHttpServer, Arc<AtomicUsize>) {
    let requests = Arc::new(AtomicUsize::new(0));
    let handler_requests = Arc::clone(&requests);
    let app = Router::new().route(
        "/master.m3u8",
        get(move || {
            let body = body.clone();
            let requests = Arc::clone(&handler_requests);
            async move {
                requests.fetch_add(1, Ordering::SeqCst);
                body
            }
        }),
    );
    (TestHttpServer::new(app).await, requests)
}

async fn gated_playlist_server(
    body: Bytes,
) -> (TestHttpServer, Arc<AtomicUsize>, Arc<Notify>, Arc<Notify>) {
    let requests = Arc::new(AtomicUsize::new(0));
    let first_seen = Arc::new(Notify::default());
    let release = Arc::new(Notify::default());
    let handler_requests = Arc::clone(&requests);
    let handler_first_seen = Arc::clone(&first_seen);
    let handler_release = Arc::clone(&release);
    let app = Router::new().route(
        "/master.m3u8",
        get(move || {
            let body = body.clone();
            let requests = Arc::clone(&handler_requests);
            let first_seen = Arc::clone(&handler_first_seen);
            let release = Arc::clone(&handler_release);
            async move {
                if requests.fetch_add(1, Ordering::SeqCst) == 0 {
                    first_seen.notify_one();
                    release.notified().await;
                }
                body
            }
        }),
    );
    (
        TestHttpServer::new(app).await,
        requests,
        first_seen,
        release,
    )
}

fn test_cache(scope: TestAssetScope) -> TestPlaylistCache {
    let downloader = Downloader::new(
        DownloaderConfig::for_client(HttpClient::new(
            NetOptions::default(),
            crate::test_pools::pools(),
            CancelToken::never(),
        ))
        .runtime(kithara_platform::tokio::runtime::Handle::current())
        .build(),
    );
    let handle = downloader.register(
        Arc::new(MockPeer {
            cancel: CancelToken::never(),
        }),
        None,
    );
    PlaylistCache::new(scope, handle, crate::test_pools::pools())
}

fn test_scope(store: &TestAssetStore, url: &Url, discriminator: &str) -> TestAssetScope {
    store
        .scope::<kithara_hls::Hls<crate::test_pools::TestPools>>(&AssetSource::Remote {
            url: url.clone(),
            discriminator: Some(discriminator.to_owned()),
        })
        .expect("test asset scope")
}

fn commit(scope: &TestAssetScope, key: &ResourceKey, bytes: &[u8]) {
    let AcquisitionResult::Pending(writer) =
        scope.store().acquire_resource(key, None).expect("acquire")
    else {
        panic!("resource must be missing before test commit");
    };
    writer.write_at(0, bytes).expect("write");
    writer.commit(Some(bytes.len() as u64)).expect("commit");
}

fn commit_vod_media(scope: &TestAssetScope, master_url: &Url) {
    let url = master_url.join("audio.m3u8").expect("media URL");
    let body = b"#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXTINF:1.0,\ns0.aac\n#EXT-X-ENDLIST\n";
    assert!(
        crate::parse_media_playlist(url.clone(), body)
            .expect("VOD metadata")
            .has_end_list
    );
    let key = scope.key(&AssetResource::Url(url)).expect("media key");
    commit(scope, &key, body);
}

#[kithara::test(tokio)]
async fn corrupt_persisted_playlist_is_invalidated_and_refetched_once() {
    let (server, requests) = playlist_server(Bytes::from_static(VALID_MASTER)).await;
    let url = server.url("/master.m3u8");
    let dir = tempdir().expect("tempdir");
    let store = AssetStore::builder(crate::test_pools::pools())
        .backend(StorageBackend::Disk {
            root: dir.path().into(),
        })
        .cancel(CancelToken::never())
        .build();
    let scope = test_scope(&store, &url, "corrupt-playlist");
    let key = scope
        .key(&AssetResource::Url(url.clone()))
        .expect("playlist key");
    let corrupt = b"\x1b\xbf\x01\x00brotli bytes";
    commit(&scope, &key, corrupt);
    assert!(scope.store().contains_range(&key, 0..corrupt.len() as u64));
    store.checkpoint().expect("persist poisoned index");
    drop(scope);
    drop(store);

    let store = AssetStore::builder(crate::test_pools::pools())
        .backend(StorageBackend::Disk {
            root: dir.path().into(),
        })
        .cancel(CancelToken::never())
        .build();
    let scope = test_scope(&store, &url, "corrupt-playlist");
    assert!(scope.store().contains_range(&key, 0..corrupt.len() as u64));
    commit_vod_media(&scope, &url);

    let parsed = test_cache(scope.clone())
        .master_playlist(&key, &url)
        .await
        .expect("corrupt cache must self-heal from the network");

    assert_eq!(parsed.variants.len(), 1);
    assert_eq!(requests.load(Ordering::SeqCst), 1);
    store.checkpoint().expect("persist repaired index");
    drop(scope);
    drop(store);

    let reopened = AssetStore::builder(crate::test_pools::pools())
        .backend(StorageBackend::Disk {
            root: dir.path().into(),
        })
        .cancel(CancelToken::never())
        .build();
    let parsed_again = test_cache(test_scope(&reopened, &url, "corrupt-playlist"))
        .master_playlist(&key, &url)
        .await
        .expect("replacement bytes must be cached and parseable");
    assert_eq!(parsed_again.variants.len(), 1);
    assert_eq!(requests.load(Ordering::SeqCst), 1);
}

#[kithara::test(tokio)]
async fn empty_persisted_playlist_is_invalidated_and_refetched_once() {
    let (server, requests) = playlist_server(Bytes::from_static(VALID_MASTER)).await;
    let url = server.url("/master.m3u8");
    let dir = tempdir().expect("tempdir");
    let store = AssetStore::builder(crate::test_pools::pools())
        .backend(StorageBackend::Disk {
            root: dir.path().into(),
        })
        .cancel(CancelToken::never())
        .build();
    let scope = test_scope(&store, &url, "empty-playlist");
    let key = scope
        .key(&AssetResource::Url(url.clone()))
        .expect("playlist key");
    commit(&scope, &key, b"");
    store.checkpoint().expect("persist empty index entry");
    drop(scope);
    drop(store);

    let store = AssetStore::builder(crate::test_pools::pools())
        .backend(StorageBackend::Disk {
            root: dir.path().into(),
        })
        .cancel(CancelToken::never())
        .build();
    let scope = test_scope(&store, &url, "empty-playlist");
    commit_vod_media(&scope, &url);
    let parsed = test_cache(scope.clone())
        .master_playlist(&key, &url)
        .await
        .expect("empty cache must self-heal from the network");

    assert_eq!(parsed.variants.len(), 1);
    assert_eq!(requests.load(Ordering::SeqCst), 1);
    store.checkpoint().expect("persist repaired index");
    drop(scope);
    drop(store);

    let reopened = AssetStore::builder(crate::test_pools::pools())
        .backend(StorageBackend::Disk {
            root: dir.path().into(),
        })
        .cancel(CancelToken::never())
        .build();
    test_cache(test_scope(&reopened, &url, "empty-playlist"))
        .master_playlist(&key, &url)
        .await
        .expect("replacement bytes must survive reopen");
    assert_eq!(requests.load(Ordering::SeqCst), 1);
}

#[kithara::test(tokio)]
async fn concurrent_caches_share_one_playlist_repair() {
    let (server, requests, first_seen, release) =
        gated_playlist_server(Bytes::from_static(VALID_MASTER)).await;
    let url = server.url("/master.m3u8");
    let store = AssetStore::builder(crate::test_pools::pools())
        .backend(StorageBackend::Memory)
        .cancel(CancelToken::never())
        .build();
    let scope = test_scope(&store, &url, "concurrent-playlist-repair");
    let key = scope
        .key(&AssetResource::Url(url.clone()))
        .expect("playlist key");
    commit(&scope, &key, b"\x1b\xbf\x01\x00cached brotli bytes");
    commit_vod_media(&scope, &url);

    let first_cache = test_cache(scope.clone());
    let second_cache = test_cache(scope);
    let first_key = key.clone();
    let first_url = url.clone();
    let first = spawn(async move { first_cache.master_playlist(&first_key, &first_url).await });
    first_seen.notified().await;

    let mut second = std::pin::pin!(second_cache.master_playlist(&key, &url));
    assert!(
        futures::poll!(second.as_mut()).is_pending(),
        "the second cache waits for the first repair"
    );
    assert_eq!(requests.load(Ordering::SeqCst), 1);
    release.notify_one();

    let first = first.await.expect("first task").expect("first playlist");
    let second = second.await.expect("second playlist");
    assert_eq!(first.variants.len(), 1);
    assert_eq!(second.variants.len(), 1);
    assert_eq!(requests.load(Ordering::SeqCst), 1);
}

#[kithara::test(tokio)]
async fn failed_refetch_does_not_resurrect_poisoned_index() {
    let invalid = Bytes::from_static(b"\x1b\xbf\x01\x00network brotli bytes");
    let (server, requests) = playlist_server(invalid).await;
    let url = server.url("/master.m3u8");
    let dir = tempdir().expect("tempdir");
    let store = AssetStore::builder(crate::test_pools::pools())
        .backend(StorageBackend::Disk {
            root: dir.path().into(),
        })
        .cancel(CancelToken::never())
        .build();
    let scope = test_scope(&store, &url, "failed-playlist-refetch");
    let key = scope
        .key(&AssetResource::Url(url.clone()))
        .expect("playlist key");
    let corrupt = b"\x1b\xbf\x01\x00cached brotli bytes";
    commit(&scope, &key, corrupt);
    store.checkpoint().expect("persist poisoned index");
    drop(scope);
    drop(store);

    let store = AssetStore::builder(crate::test_pools::pools())
        .backend(StorageBackend::Disk {
            root: dir.path().into(),
        })
        .cancel(CancelToken::never())
        .build();
    let scope = test_scope(&store, &url, "failed-playlist-refetch");
    let error = test_cache(scope.clone())
        .master_playlist(&key, &url)
        .await
        .expect_err("invalid replacement must fail parsing");
    assert!(matches!(error, HlsError::PlaylistParse(_)));
    assert_eq!(requests.load(Ordering::SeqCst), 1);
    assert!(matches!(
        scope.store().resource_state(&key).expect("resource state"),
        AssetResourceState::Missing
    ));
    assert!(!scope.store().contains_range(&key, 0..corrupt.len() as u64));
    store.checkpoint().expect("persist invalidation");
    drop(scope);
    drop(store);

    let reopened = AssetStore::builder(crate::test_pools::pools())
        .backend(StorageBackend::Disk {
            root: dir.path().into(),
        })
        .cancel(CancelToken::never())
        .build();
    assert!(matches!(
        reopened.resource_state(&key).expect("reopened state"),
        AssetResourceState::Missing
    ));
    assert!(!reopened.contains_range(&key, 0..corrupt.len() as u64));
}

#[kithara::test(tokio)]
async fn invalid_network_playlist_is_not_cached() {
    let invalid = Bytes::from_static(b"\x1b\xbf\x01\x00brotli bytes");
    let (server, requests) = playlist_server(invalid).await;
    let url = server.url("/master.m3u8");
    let store = AssetStore::builder(crate::test_pools::pools())
        .backend(StorageBackend::Memory)
        .cancel(CancelToken::never())
        .build();
    let scope = test_scope(&store, &url, "invalid-network-playlist");
    let key = scope
        .key(&AssetResource::Url(url.clone()))
        .expect("playlist key");

    let err = test_cache(scope.clone())
        .master_playlist(&key, &url)
        .await
        .expect_err("invalid network playlist must fail parsing");

    assert!(matches!(err, HlsError::PlaylistParse(_)));
    assert_eq!(requests.load(Ordering::SeqCst), 1);
    assert!(matches!(
        scope.store().resource_state(&key).expect("resource state"),
        AssetResourceState::Missing
    ));
}

#[kithara::test(tokio)]
#[case::live(false)]
#[case::vod(true)]
async fn direct_media_is_fetched_once(#[case] finite: bool) {
    let mut body = "#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXTINF:1.0,\ns0.aac\n".to_owned();
    if finite {
        body.push_str("#EXT-X-ENDLIST\n");
    }
    let (server, requests) = playlist_server(Bytes::from(body)).await;
    let url = server.url("/master.m3u8");
    let store = AssetStore::builder(crate::test_pools::pools())
        .backend(StorageBackend::Memory)
        .build();
    let scope = test_scope(&store, &url, "direct-media");
    let key = scope.key(&AssetResource::Url(url.clone())).expect("key");
    let cache = test_cache(scope);
    let master = cache
        .master_playlist(&key, &url)
        .await
        .expect("direct master");
    assert_eq!(master.variants.len(), 1);
    assert_eq!(master.variants[0].uri, url.as_str());
    assert_eq!(
        cache
            .media_playlist(&key, &url, super::VariantId(0))
            .await
            .expect("direct media")
            .has_end_list,
        finite
    );
    assert_eq!(requests.load(Ordering::Acquire), 1);
}
