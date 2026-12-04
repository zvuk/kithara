use std::{
    io::Read,
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
};

use axum::{
    Router,
    extract::{Path, State},
    http::StatusCode,
    routing::get,
};
use bytes::Bytes;
use kithara_platform::{sync::Arc, time::Duration, tokio::task::spawn_sync};
use kithara_stream::Stream;
use kithara_test_utils::{TestHttpServer, kithara};

use crate::{Hls, HlsConfig};

type WindowState = (Arc<AtomicUsize>, Arc<AtomicBool>);
type SessionState = (Arc<AtomicUsize>, Arc<AtomicUsize>, Arc<AtomicUsize>, bool);
const MASTER: &str =
    "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=128000,CODECS=\"mp4a.40.2\"\nradio.m3u8\n";

async fn window(State((epoch, closed)): State<WindowState>) -> String {
    crate::variant::tests::live_manifest_body(
        epoch.load(Ordering::Acquire),
        2,
        closed.load(Ordering::Acquire),
    )
}

async fn session_master(State((generation, requests, _, _)): State<SessionState>) -> String {
    requests.fetch_add(1, Ordering::AcqRel);
    let generation = generation.load(Ordering::Acquire);
    format!(
        "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=128000,CODECS=\"mp4a.40.2\"\nv/{generation}/radio.m3u8\n"
    )
}

async fn session_media(
    Path(requested): Path<usize>,
    State((generation, _, stale, finite)): State<SessionState>,
) -> (StatusCode, String) {
    if requested != generation.load(Ordering::Acquire) {
        stale.fetch_add(1, Ordering::AcqRel);
        return (StatusCode::BAD_REQUEST, "expired session".into());
    }
    let mut body =
        "#EXTM3U\n#EXT-X-TARGETDURATION:60\n#EXTINF:1.0,\n#EXT-X-BYTERANGE:32@0\n../../s0.aac\n"
            .to_owned();
    if finite {
        body.push_str("#EXT-X-ENDLIST\n");
    }
    (StatusCode::OK, body)
}

fn live_config(server: &TestHttpServer) -> HlsConfig<crate::test_pools::TestPools> {
    let ctx = crate::variant::tests::test_ctx(4);
    HlsConfig::for_url(server.url("/master.m3u8"))
        .store(ctx.scope.store().clone())
        .downloader(ctx.config.downloader.clone())
        .pools(ctx.config.pools.clone())
        .build()
}

#[kithara::test(tokio, multi_thread, timeout(Duration::from_secs(20)))]
async fn moving_playlist_continues_past_its_first_window_and_only_endlist_ends_it() {
    let epoch = Arc::new(AtomicUsize::new(0));
    let closed = Arc::new(AtomicBool::new(false));
    let mut app = Router::new()
        .route("/master.m3u8", get(|| async { MASTER }))
        .route("/radio.m3u8", get(window))
        .with_state((epoch.clone(), closed.clone()));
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
    let config = live_config(&server);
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
        assert_eq!(bytes, [u8::try_from(first).expect("fixture index") + 1; 32]);
    }
    closed.store(true, Ordering::Release);
    let count = spawn_sync(move || stream.read(&mut [0; 1]).expect("closed live stream"))
        .await
        .expect("reader worker");
    assert_eq!(count, 0);
}

#[kithara::test(tokio, multi_thread, timeout(Duration::from_secs(10)))]
#[case::live(false)]
#[case::vod(true)]
async fn new_source_reuses_only_masters_backed_by_complete_cached_media(#[case] finite: bool) {
    let generation = Arc::new(AtomicUsize::new(0));
    let masters = Arc::new(AtomicUsize::new(0));
    let stale = Arc::new(AtomicUsize::new(0));
    let app = Router::new()
        .route("/master.m3u8", get(session_master))
        .route("/v/{generation}/radio.m3u8", get(session_media))
        .route("/s0.aac", get(|| async { vec![0xaa_u8; 32] }))
        .with_state((generation.clone(), masters.clone(), stale.clone(), finite));
    let server = TestHttpServer::new(app).await;
    let config = live_config(&server);
    let first = Stream::<Hls<crate::test_pools::TestPools>>::new(config.clone())
        .await
        .expect("first session");
    assert_eq!(masters.load(Ordering::Acquire), 1);
    assert_eq!(stale.load(Ordering::Acquire), 0);
    drop(first);
    generation.store(1, Ordering::Release);
    let second = Stream::<Hls<crate::test_pools::TestPools>>::new(config)
        .await
        .expect("new source must not reuse expired live references");
    assert_eq!(masters.load(Ordering::Acquire), if finite { 1 } else { 2 });
    assert_eq!(stale.load(Ordering::Acquire), 0);
    drop(second);
}
