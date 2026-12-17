use std::{
    num::NonZeroUsize,
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
};

use axum::{Router, routing::get};
use kithara_assets::{AssetStore, StorageBackend};
use kithara_events::EventBus;
use kithara_platform::{
    CancelScope, CancelToken,
    sync::{Arc, Notify},
    time::Duration,
    tokio::task::spawn,
};
use kithara_stream::{SourceError, StreamType};
use kithara_test_utils::{TestHttpServer, kithara};
use url::Url;

use crate::{Hls, HlsConfig, HlsEvent};

struct HlsFixtureCounters {
    master: AtomicUsize,
    media: AtomicUsize,
    key: AtomicUsize,
    segment: AtomicUsize,
}

impl HlsFixtureCounters {
    fn new() -> Self {
        Self {
            master: AtomicUsize::new(0),
            media: AtomicUsize::new(0),
            key: AtomicUsize::new(0),
            segment: AtomicUsize::new(0),
        }
    }
}

fn build_hls_test_config(
    url: Url,
    store: AssetStore<crate::test_pools::TestPools>,
    bus: Option<EventBus>,
) -> HlsConfig<crate::test_pools::TestPools> {
    let downloader = kithara_download::Downloader::new(
        kithara_download::DownloaderConfig::for_client(kithara_net::HttpClient::new(
            kithara_net::NetOptions::default(),
            crate::test_pools::pools(),
            CancelToken::never(),
        ))
        .runtime(kithara_platform::tokio::runtime::Handle::current())
        .build(),
    );
    HlsConfig::for_url(url)
        .downloader(downloader)
        .store(store)
        .maybe_events(bus)
        .pools(crate::test_pools::pools())
        .build()
}

async fn spawn_hls_fixture(
    encrypted: bool,
    key_gate: Option<(Arc<Notify>, Arc<Notify>)>,
) -> (TestHttpServer, Arc<HlsFixtureCounters>) {
    let counters = Arc::new(HlsFixtureCounters::new());
    let master_body = "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-STREAM-INF:BANDWIDTH=128000\nmedia.m3u8\n";
    let media_body = if encrypted {
        "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:2\n#EXT-X-KEY:METHOD=AES-128,URI=\"/key.bin\"\n#EXTINF:2.0,\nseg0.ts\n#EXTINF:1.5,\nseg1.ts\n#EXT-X-ENDLIST\n"
    } else {
        "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:2\n#EXTINF:2.0,\nseg0.ts\n#EXTINF:1.5,\nseg1.ts\n#EXT-X-ENDLIST\n"
    };

    let c_master = Arc::clone(&counters);
    let c_media = Arc::clone(&counters);
    let c_key = Arc::clone(&counters);
    let c_seg0 = Arc::clone(&counters);
    let c_seg1 = Arc::clone(&counters);

    let app = Router::new()
        .route(
            "/master.m3u8",
            get(move || {
                let c = Arc::clone(&c_master);
                async move {
                    c.master.fetch_add(1, Ordering::SeqCst);
                    master_body
                }
            }),
        )
        .route(
            "/media.m3u8",
            get(move || {
                let c = Arc::clone(&c_media);
                async move {
                    c.media.fetch_add(1, Ordering::SeqCst);
                    media_body
                }
            }),
        )
        .route(
            "/key.bin",
            get(move || {
                let c = Arc::clone(&c_key);
                let gate = key_gate.clone();
                async move {
                    c.key.fetch_add(1, Ordering::SeqCst);
                    if let Some((seen, release)) = gate {
                        seen.notify_one();
                        release.notified().await;
                    }
                    vec![0x11_u8; 16]
                }
            }),
        )
        .route(
            "/seg0.ts",
            get(move || {
                let c = Arc::clone(&c_seg0);
                async move {
                    c.segment.fetch_add(1, Ordering::SeqCst);
                    vec![0_u8; 188]
                }
            }),
        )
        .route(
            "/seg1.ts",
            get(move || {
                let c = Arc::clone(&c_seg1);
                async move {
                    c.segment.fetch_add(1, Ordering::SeqCst);
                    vec![0_u8; 188]
                }
            }),
        );
    (TestHttpServer::new(app).await, counters)
}

#[kithara::test(tokio)]
#[case::cleartext(false)]
#[case::aes128(true)]
async fn probe_metadata_resolves_duration_and_protection_without_fetching_keys_or_segments(
    #[case] encrypted: bool,
) {
    let (server, counters) = spawn_hls_fixture(encrypted, None).await;
    let capacity = NonZeroUsize::new(128).expect("test capacity must be non-zero");
    let store = AssetStore::builder(crate::test_pools::pools())
        .backend(StorageBackend::Memory)
        .cache_capacity(capacity)
        .build();
    let config = build_hls_test_config(server.url("/master.m3u8"), store, None);

    let metadata = Hls::<crate::test_pools::TestPools>::probe_metadata(config.clone())
        .await
        .expect("HLS probe_metadata must succeed");

    assert_eq!(metadata.duration(), Some(Duration::from_millis(3500)));
    assert_eq!(metadata.has_protected_content(), encrypted);
    assert_eq!(counters.master.load(Ordering::SeqCst), 1);
    assert_eq!(counters.media.load(Ordering::SeqCst), 1);
    assert_eq!(counters.key.load(Ordering::SeqCst), 0);
    assert_eq!(counters.segment.load(Ordering::SeqCst), 0);

    let _source = Hls::<crate::test_pools::TestPools>::create(config)
        .await
        .expect("HLS create reuses cached playlists");
    assert_eq!(counters.master.load(Ordering::SeqCst), 1);
    assert_eq!(counters.media.load(Ordering::SeqCst), 1);
}

#[kithara::test(tokio)]
async fn hls_create_publishes_playlists_loaded_before_key_prefetch_completes() {
    let key_seen = Arc::new(Notify::default());
    let key_release = Arc::new(Notify::default());
    let (server, _counters) = spawn_hls_fixture(
        true,
        Some((Arc::clone(&key_seen), Arc::clone(&key_release))),
    )
    .await;
    let capacity = NonZeroUsize::new(128).expect("test capacity must be non-zero");
    let store = AssetStore::builder(crate::test_pools::pools())
        .backend(StorageBackend::Memory)
        .cache_capacity(capacity)
        .build();
    let bus = EventBus::new(64);
    let mut rx = bus.subscribe::<HlsEvent>();
    let config = build_hls_test_config(server.url("/master.m3u8"), store, Some(bus));

    let create_task =
        spawn(async move { Hls::<crate::test_pools::TestPools>::create(config).await });

    key_seen.notified().await;

    let mut loaded_event = None;
    while let Ok(envelope) = rx.try_recv() {
        if let HlsEvent::PlaylistsLoaded {
            duration,
            has_protected_content,
            ..
        } = envelope.event
        {
            loaded_event = Some((duration, has_protected_content));
            break;
        }
    }
    assert_eq!(
        loaded_event,
        Some((Some(Duration::from_millis(3500)), true)),
        "PlaylistsLoaded must fire before AES key prefetch resolves"
    );

    key_release.notify_one();
    let source = create_task
        .await
        .expect("create task joins")
        .expect("Hls::create succeeds once key prefetch releases");
    drop(source);
}

#[kithara::test(tokio)]
async fn cancelled_probe_promptly_releases_peer_and_store_transaction() {
    let gate_first = Arc::new(AtomicBool::new(true));
    let first_seen = Arc::new(Notify::default());
    let first_release = Arc::new(Notify::default());
    let master_requests = Arc::new(AtomicUsize::new(0));
    let media_requests = Arc::new(AtomicUsize::new(0));

    let gate_flag = Arc::clone(&gate_first);
    let seen = Arc::clone(&first_seen);
    let release = Arc::clone(&first_release);
    let c_master = Arc::clone(&master_requests);
    let c_media = Arc::clone(&media_requests);
    let app = Router::new()
        .route(
            "/master.m3u8",
            get(move || {
                let gate_flag = Arc::clone(&gate_flag);
                let seen = Arc::clone(&seen);
                let release = Arc::clone(&release);
                let c_master = Arc::clone(&c_master);
                async move {
                    if gate_flag.swap(false, Ordering::SeqCst) {
                        seen.notify_one();
                        release.notified().await;
                    }
                    c_master.fetch_add(1, Ordering::SeqCst);
                    "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-STREAM-INF:BANDWIDTH=128000\nmedia.m3u8\n"
                }
            }),
        )
        .route(
            "/media.m3u8",
            get(move || {
                let c_media = Arc::clone(&c_media);
                async move {
                    c_media.fetch_add(1, Ordering::SeqCst);
                    "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:2\n#EXTINF:2.0,\nseg0.ts\n#EXT-X-ENDLIST\n"
                }
            }),
        )
        .route("/seg0.ts", get(|| async { vec![0_u8; 188] }));
    let server = TestHttpServer::new(app).await;

    let downloader = kithara_download::Downloader::new(
        kithara_download::DownloaderConfig::for_client(kithara_net::HttpClient::new(
            kithara_net::NetOptions::default(),
            crate::test_pools::pools(),
            CancelToken::never(),
        ))
        .runtime(kithara_platform::tokio::runtime::Handle::current())
        .build(),
    );
    let capacity = NonZeroUsize::new(128).expect("test capacity must be non-zero");
    let store = AssetStore::builder(crate::test_pools::pools())
        .backend(StorageBackend::Memory)
        .cache_capacity(capacity)
        .build();

    let probe_scope = CancelScope::new(None);
    let probe_config = HlsConfig::for_url(server.url("/master.m3u8"))
        .downloader(downloader.clone())
        .store(store.clone())
        .cancel(probe_scope.token())
        .pools(crate::test_pools::pools())
        .build();
    let probe_task =
        spawn(
            async move { Hls::<crate::test_pools::TestPools>::probe_metadata(probe_config).await },
        );

    first_seen.notified().await;
    probe_scope.cancel();

    let probe_err = probe_task
        .await
        .expect("probe task joins")
        .expect_err("cancelled probe returns SourceError::Cancelled");
    assert!(matches!(probe_err, SourceError::Cancelled));

    let create_config = HlsConfig::for_url(server.url("/master.m3u8"))
        .downloader(downloader)
        .store(store)
        .pools(crate::test_pools::pools())
        .build();
    let source = Hls::<crate::test_pools::TestPools>::create(create_config)
        .await
        .expect("subsequent Hls::create must not wait for the held cancelled probe request");
    assert_eq!(master_requests.load(Ordering::SeqCst), 1);
    assert_eq!(media_requests.load(Ordering::SeqCst), 1);

    first_release.notify_one();
    drop(source);
}

#[kithara::test(tokio, native, timeout(Long))]
async fn hls_strips_authorization_on_cross_origin_segments_and_sends_it_same_origin() {
    use std::io::Read;

    use axum::http::HeaderMap;
    use kithara_net::Headers;
    use kithara_platform::{sync::Mutex, tokio::task::spawn_blocking};
    use kithara_stream::Stream;

    let capture = |headers: &HeaderMap| -> (Option<String>, Option<String>) {
        (
            headers
                .get("authorization")
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned),
            headers
                .get("x-custom")
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned),
        )
    };

    let cross_seen = Arc::new(Mutex::new(Vec::new()));
    let cross_log = Arc::clone(&cross_seen);
    let cross_app = Router::new().route(
        "/cross.ts",
        get(move |headers: HeaderMap| {
            let log = Arc::clone(&cross_log);
            async move {
                log.lock().push(capture(&headers));
                vec![0xbb_u8; 188]
            }
        }),
    );
    let cross_server = TestHttpServer::new(cross_app).await;
    let cross_url = cross_server.url("/cross.ts");

    let master_seen = Arc::new(Mutex::new(Vec::new()));
    let media_seen = Arc::new(Mutex::new(Vec::new()));
    let same_seen = Arc::new(Mutex::new(Vec::new()));
    let master_log = Arc::clone(&master_seen);
    let media_log = Arc::clone(&media_seen);
    let same_log = Arc::clone(&same_seen);
    let media_body = format!(
        "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:2\n#EXTINF:2.0,\nsame.ts\n#EXTINF:2.0,\n{cross_url}\n#EXT-X-ENDLIST\n"
    );
    let origin_app = Router::new()
        .route(
            "/master.m3u8",
            get(move |headers: HeaderMap| {
                let log = Arc::clone(&master_log);
                async move {
                    log.lock().push(capture(&headers));
                    "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-STREAM-INF:BANDWIDTH=128000\nmedia.m3u8\n"
                }
            }),
        )
        .route(
            "/media.m3u8",
            get(move |headers: HeaderMap| {
                let log = Arc::clone(&media_log);
                let body = media_body.clone();
                async move {
                    log.lock().push(capture(&headers));
                    body
                }
            }),
        )
        .route(
            "/same.ts",
            get(move |headers: HeaderMap| {
                let log = Arc::clone(&same_log);
                async move {
                    log.lock().push(capture(&headers));
                    vec![0xaa_u8; 188]
                }
            }),
        );
    let origin_server = TestHttpServer::new(origin_app).await;

    let mut headers = Headers::default();
    headers.insert("Authorization", "Bearer canary-hls-origin-secret");
    headers.insert("X-Custom", "shared-non-sensitive");

    let capacity = NonZeroUsize::new(128).expect("test capacity must be non-zero");
    let store = AssetStore::builder(crate::test_pools::pools())
        .backend(StorageBackend::Memory)
        .cache_capacity(capacity)
        .build();
    let mut config = build_hls_test_config(origin_server.url("/master.m3u8"), store, None);
    config.headers = Some(headers);

    let mut stream = Stream::<Hls<crate::test_pools::TestPools>>::new(config)
        .await
        .expect("HLS stream opens");
    let bytes = spawn_blocking(move || {
        let mut buf = vec![0_u8; 376];
        stream.read_exact(&mut buf).expect("read both HLS segments");
        buf
    })
    .await
    .expect("reader task joins");
    assert_eq!(&bytes[..188], &[0xaa_u8; 188]);
    assert_eq!(&bytes[188..], &[0xbb_u8; 188]);

    let expected_same = (
        Some("Bearer canary-hls-origin-secret".to_owned()),
        Some("shared-non-sensitive".to_owned()),
    );
    assert_eq!(
        master_seen.lock().as_slice(),
        std::slice::from_ref(&expected_same)
    );
    assert_eq!(
        media_seen.lock().as_slice(),
        std::slice::from_ref(&expected_same)
    );
    assert_eq!(same_seen.lock().as_slice(), &[expected_same]);
    assert_eq!(
        cross_seen.lock().as_slice(),
        &[(None, Some("shared-non-sensitive".to_owned()))]
    );
}
