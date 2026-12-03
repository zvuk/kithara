use std::{
    io::Read,
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
};

use axum::{Router, extract::Path, http::StatusCode, routing::get};
use bytes::Bytes;
use kithara_assets::{AssetStore, StorageBackend};
use kithara_download::{Downloader, DownloaderConfig};
use kithara_net::{HttpClient, NetOptions};
use kithara_platform::{CancelToken, sync::Arc, time::Duration, tokio::task::spawn_sync};
use kithara_stream::Stream;
use kithara_test_utils::{TestHttpServer, kithara};

use crate::{Hls, HlsConfig};

#[kithara::test(tokio, multi_thread, flash(false), timeout(Duration::from_secs(20)))]
async fn moving_playlist_continues_past_its_first_window_and_only_endlist_ends_it() {
    let epoch = Arc::new(AtomicUsize::new(0));
    let closed = Arc::new(AtomicBool::new(false));
    let handler_epoch = Arc::clone(&epoch);
    let handler_closed = Arc::clone(&closed);
    let mut app = Router::new().route(
        "/master.m3u8",
        get(|| async { "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=128000,CODECS=\"mp4a.40.2\"\nradio.m3u8\n" }),
    ).route("/radio.m3u8", get(move || {
        let epoch = Arc::clone(&handler_epoch);
        let closed = Arc::clone(&handler_closed);
        async move {
            let first = epoch.load(Ordering::Acquire);
            let mut manifest = format!("#EXTM3U\n#EXT-X-VERSION:4\n#EXT-X-TARGETDURATION:1\n#EXT-X-MEDIA-SEQUENCE:{first}\n");
            for index in first..first + 2 {
                manifest.push_str(&format!("#EXTINF:1.0,\n#EXT-X-BYTERANGE:32@0\ns{index}.aac\n"));
            }
            if closed.load(Ordering::Acquire) {
                manifest.push_str("#EXT-X-ENDLIST\n");
            }
            manifest
        }
    }));
    for index in 0..15_u8 {
        let body = Bytes::from(vec![index; 32]);
        app = app.route(
            &format!("/s{index}.aac"),
            get(move || {
                let body = body.clone();
                async move { body }
            }),
        );
    }
    let server = TestHttpServer::new(app).await;
    let pools = crate::test_pools::pools();
    let store = AssetStore::builder(pools.clone())
        .backend(StorageBackend::Memory)
        .build();
    let downloader = Downloader::new(
        DownloaderConfig::for_client(HttpClient::new(
            NetOptions::default(),
            pools.clone(),
            CancelToken::never(),
        ))
        .runtime(kithara_platform::tokio::runtime::Handle::current())
        .build(),
    );
    let config = HlsConfig::for_url(server.url("/master.m3u8"))
        .store(store)
        .downloader(downloader)
        .pools(pools)
        .build();
    let stream = Stream::<Hls<crate::test_pools::TestPools>>::new(config)
        .await
        .expect("live stream");
    let (mut stream, initial) = spawn_sync(move || {
        let mut stream = stream;
        let mut bytes = [0; 64];
        stream.read_exact(&mut bytes).expect("first live window");
        (stream, bytes)
    })
    .await
    .expect("reader worker");
    assert_eq!(&initial[..32], &[0; 32]);
    assert_eq!(&initial[32..], &[1; 32]);
    for first in 1..14 {
        epoch.store(first, Ordering::Release);
        let (next, bytes) = spawn_sync(move || {
            let mut bytes = [0; 32];
            stream
                .read_exact(&mut bytes)
                .expect("next live segment is not EOF");
            (stream, bytes)
        })
        .await
        .expect("reader worker");
        stream = next;
        assert_eq!(
            bytes,
            [u8::try_from(first).expect("fixture index") + 1; 32],
            "each segment is delivered once, in order"
        );
    }
    closed.store(true, Ordering::Release);
    let count = spawn_sync(move || stream.read(&mut [0; 1]).expect("closed live stream"))
        .await
        .expect("reader worker");
    assert_eq!(count, 0, "ENDLIST owns natural EOF");
}

#[kithara::test(tokio, multi_thread, flash(false), timeout(Duration::from_secs(10)))]
#[case::live(false)]
#[case::vod(true)]
async fn new_source_reuses_only_masters_backed_by_complete_cached_media(#[case] finite: bool) {
    let generation = Arc::new(AtomicUsize::new(0));
    let masters = Arc::new(AtomicUsize::new(0));
    let stale = Arc::new(AtomicUsize::new(0));
    let master_generation = Arc::clone(&generation);
    let master_requests = Arc::clone(&masters);
    let media_generation = Arc::clone(&generation);
    let stale_requests = Arc::clone(&stale);
    let app = Router::new().route("/master.m3u8", get(move || {
        let generation = Arc::clone(&master_generation);
        let requests = Arc::clone(&master_requests);
        async move {
            requests.fetch_add(1, Ordering::AcqRel);
            let generation = generation.load(Ordering::Acquire);
            format!("#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=128000,CODECS=\"mp4a.40.2\"\nv/{generation}/radio.m3u8\n")
        }
    })).route("/v/{generation}/radio.m3u8", get(move |Path(requested): Path<usize>| {
        let generation = Arc::clone(&media_generation);
        let stale = Arc::clone(&stale_requests);
        async move {
            if requested != generation.load(Ordering::Acquire) {
                stale.fetch_add(1, Ordering::AcqRel);
                return (StatusCode::BAD_REQUEST, "expired session".to_string());
            }
            let mut body = "#EXTM3U\n#EXT-X-TARGETDURATION:60\n#EXTINF:1.0,\n#EXT-X-BYTERANGE:32@0\n../../s0.aac\n".to_string();
            if finite { body.push_str("#EXT-X-ENDLIST\n"); }
            (StatusCode::OK, body)
        }
    })).route("/s0.aac", get(|| async { vec![0xAA_u8; 32] }));
    let server = TestHttpServer::new(app).await;
    let pools = crate::test_pools::pools();
    let store = AssetStore::builder(pools.clone())
        .backend(StorageBackend::Memory)
        .build();
    let downloader = Downloader::new(
        DownloaderConfig::for_client(HttpClient::new(
            NetOptions::default(),
            pools.clone(),
            CancelToken::never(),
        ))
        .runtime(kithara_platform::tokio::runtime::Handle::current())
        .build(),
    );
    let config = HlsConfig::for_url(server.url("/master.m3u8"))
        .store(store)
        .downloader(downloader)
        .pools(pools)
        .build();
    let first = Stream::<Hls<crate::test_pools::TestPools>>::new(config.clone())
        .await
        .expect("first session");
    assert_eq!(masters.load(Ordering::Acquire), 1);
    assert_eq!(stale.load(Ordering::Acquire), 0);
    generation.store(1, Ordering::Release);
    let second = Stream::<Hls<crate::test_pools::TestPools>>::new(config)
        .await
        .expect("new source must not reuse expired live references");
    assert_eq!(masters.load(Ordering::Acquire), if finite { 1 } else { 2 });
    assert_eq!(
        stale.load(Ordering::Acquire),
        0,
        "stale references must be rejected before a network failure"
    );
    drop(second);
    drop(first);
}
