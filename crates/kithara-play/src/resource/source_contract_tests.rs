#![cfg(not(target_arch = "wasm32"))]

use std::{
    collections::BTreeMap,
    sync::atomic::{AtomicUsize, Ordering},
};

use axum::{
    Router,
    body::Body,
    http::{Method, Request, StatusCode},
    response::{IntoResponse, Redirect, Response},
};
use bytes::Bytes;
use futures::{StreamExt, future};
use kithara_assets::{AssetStore, StorageBackend};
use kithara_download::{Downloader, DownloaderConfig};
use kithara_net::{HttpClient, NetOptions};
use kithara_platform::{
    CancelToken,
    sync::{Arc, Mutex},
    time::{self, Duration},
    tokio::sync::mpsc,
};
use kithara_test_utils::{
    TestHttpServer,
    bufpool::{TestPools, pools},
    kithara,
};

use super::{ResolvedSource, ResourceSrc, resolve_source};
use crate::{Resource, ResourceConfig};

const MASTER: &str = "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=128000\nmedia.m3u8\n";
const MEDIA: &str = "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:2.0,\nsegment.ts\n#EXT-X-ENDLIST\n";

type Requests = Arc<Mutex<BTreeMap<(String, String), usize>>>;

fn config(url: url::Url) -> ResourceConfig<TestPools> {
    ResourceConfig::for_src(ResourceSrc::Url(url))
        .store(AssetStore::builder(pools()).backend(StorageBackend::Memory).build())
        .downloader(Downloader::new(
            DownloaderConfig::for_client(HttpClient::new(NetOptions::default(), pools(), CancelToken::never()))
                // The initial response must not require a second admission slot.
                .max_concurrent(1)
                .runtime(kithara_platform::tokio::runtime::Handle::current()).build(),
        ))
        .build()
}

fn count(requests: &Requests, method: Method, path: &str) -> usize {
    requests
        .lock()
        .get(&(method.to_string(), path.to_owned()))
        .copied()
        .unwrap_or_default()
}

async fn playlist_server(
    mime: &'static str,
    bom: bool,
    redirect: bool,
) -> (TestHttpServer, Requests) {
    let requests = Requests::default();
    let captured = Arc::clone(&requests);
    let server = TestHttpServer::new(Router::new().fallback(move |request: Request<Body>| {
        let captured = Arc::clone(&captured);
        async move {
            let path = request.uri().path();
            *captured
                .lock()
                .entry((request.method().to_string(), path.to_owned()))
                .or_default() += 1;
            match path {
                "/stream" if redirect => Redirect::temporary("/final/entry").into_response(),
                "/stream" | "/final/entry" => {
                    let body = if bom {
                        format!("\u{feff} \r\n{MASTER}")
                    } else {
                        MASTER.to_owned()
                    };
                    ([("content-type", mime)], body).into_response()
                }
                "/media.m3u8" if !redirect => MEDIA.into_response(),
                "/final/media.m3u8" if redirect => MEDIA.into_response(),
                _ => StatusCode::NOT_FOUND.into_response(),
            }
        }
    }))
    .await;
    (server, requests)
}

#[kithara::test(native, tokio)]
#[case("application/vnd.apple.mpegurl", false)]
#[case("Application/X-MpegURL; charset=utf-8", false)]
#[case("audio/mpegurl", false)]
#[case("audio/x-mpegurl", false)]
#[case("text/plain", true)]
async fn extensionless_playlist_probe_reuses_the_entry_get(
    #[case] mime: &'static str,
    #[case] bom: bool,
) {
    let (server, requests) = playlist_server(mime, bom, false).await;
    let metadata = Resource::probe_metadata(config(server.url("/stream?id=123")), pools())
        .await
        .expect("playlist metadata");
    assert_eq!(metadata.duration, Some(Duration::from_secs(2)));
    assert_eq!(count(&requests, Method::GET, "/stream"), 1);
    assert_eq!(count(&requests, Method::GET, "/media.m3u8"), 1);
    assert!(requests.lock().keys().all(|(method, _)| method != "HEAD"));
    assert_eq!(count(&requests, Method::GET, "/segment.ts"), 0);
}

#[kithara::test(native, tokio)]
async fn redirected_playlist_uses_the_effective_base_url() {
    let (server, requests) = playlist_server("application/vnd.apple.mpegurl", false, true).await;
    let metadata = Resource::probe_metadata(config(server.url("/stream")), pools())
        .await
        .expect("redirected metadata");
    assert_eq!(metadata.duration, Some(Duration::from_secs(2)));
    assert_eq!(count(&requests, Method::GET, "/stream"), 1);
    assert_eq!(count(&requests, Method::GET, "/final/entry"), 1);
    assert_eq!(count(&requests, Method::GET, "/final/media.m3u8"), 1);
    assert_eq!(count(&requests, Method::GET, "/media.m3u8"), 0);
    assert!(requests.lock().keys().all(|(method, _)| method != "HEAD"));
}

#[kithara::test(native, tokio)]
#[case(b"ID3\x04\x00\x00 progressive MP3 bytes".as_slice())]
#[case(b"fLaC\x00\x00\x00 progressive FLAC bytes".as_slice())]
async fn generic_binary_bytes_survive_the_one_shot_handoff(#[case] bytes: &'static [u8]) {
    let requests = Arc::new(AtomicUsize::new(0));
    let captured = Arc::clone(&requests);
    let server = TestHttpServer::new(Router::new().fallback(move |request: Request<Body>| {
        let captured = Arc::clone(&captured);
        async move {
            assert_eq!(request.method(), Method::GET);
            captured.fetch_add(1, Ordering::SeqCst);
            ([("content-type", "application/octet-stream")], bytes)
        }
    }))
    .await;
    let resolved = resolve_source(&config(server.url("/stream")))
        .await
        .expect("resolved binary source");
    let ResolvedSource::File {
        response: Some(slot),
        ..
    } = resolved
    else {
        panic!("binary bytes must select File");
    };
    let mut response = slot.take().expect("one initial response");
    assert!(
        slot.clone().take().is_none(),
        "clones cannot replay a consumed response"
    );
    let mut received = Vec::new();
    while let Some(chunk) = response.next().await {
        received.extend_from_slice(&chunk.expect("body chunk"));
    }
    assert_eq!(received, bytes);
    assert_eq!(requests.load(Ordering::SeqCst), 1);
}

#[derive(Clone, Copy)]
enum FileEntry {
    Probe,
    Open,
    Prepared,
}

#[kithara::test(native, tokio)]
#[case(FileEntry::Probe)]
#[case(FileEntry::Open)]
#[case(FileEntry::Prepared)]
async fn progressive_pipeline_consumes_the_original_response(#[case] entry: FileEntry) {
    let requests = Arc::new(AtomicUsize::new(0));
    let captured = Arc::clone(&requests);
    let server = TestHttpServer::new(Router::new().fallback(move |request: Request<Body>| {
        let captured = Arc::clone(&captured);
        async move {
            assert_eq!(request.method(), Method::GET);
            assert_eq!(
                request
                    .headers()
                    .get("x-source-test")
                    .expect("configured header"),
                "preserved"
            );
            captured.fetch_add(1, Ordering::SeqCst);
            (
                [("content-type", "application/octet-stream")],
                kithara_test_fixtures::assets::fixed_constant_wav_cd_half_44100().bytes(),
            )
        }
    }))
    .await;
    let mut input = config(server.url("/audio"));
    let mut headers = kithara_net::Headers::default();
    headers.insert("x-source-test", "preserved");
    input.headers = Some(headers);
    match entry {
        FileEntry::Probe => {
            Resource::probe_metadata(input, pools())
                .await
                .expect("file probe");
        }
        FileEntry::Open => {
            Resource::open(input, kithara_worker::Wake::default(), pools())
                .await
                .expect("file open");
        }
        FileEntry::Prepared => {
            use kithara_render::{LaneStart, Open};
            let worker = crate::PlayWorker::new(crate::PlayWorkerConfig::builder(pools()).build());
            let (_, load) = crate::ResourcePrep::builder()
                .worker(worker)
                .build()
                .prepare(
                    input,
                    &crate::mock::output(None).get(),
                    Box::new(kithara_audio::AudioObserverSlot::default().relay()),
                )
                .expect("prepared load");
            let (_sender, inbox) = load.lane_channel();
            load.open(Duration::ZERO, LaneStart::default(), inbox)
                .await
                .expect("prepared file open");
        }
    }
    assert_eq!(requests.load(Ordering::SeqCst), 1);
}

#[kithara::test(native, tokio)]
#[case(StatusCode::NOT_FOUND)]
#[case(StatusCode::SERVICE_UNAVAILABLE)]
async fn source_http_error_is_terminal(#[case] status: StatusCode) {
    let requests = Arc::new(AtomicUsize::new(0));
    let captured = Arc::clone(&requests);
    let server = TestHttpServer::new(Router::new().fallback(move |request: Request<Body>| {
        let captured = Arc::clone(&captured);
        async move {
            assert_eq!(request.method(), Method::GET);
            captured.fetch_add(1, Ordering::SeqCst);
            status
        }
    }))
    .await;
    let result = Resource::probe_metadata(config(server.url("/error")), pools()).await;
    let error = result.expect_err("HTTP status must fail directly");
    assert!(
        error.to_string().contains(&status.as_u16().to_string()),
        "{error}"
    );
    assert_eq!(requests.load(Ordering::SeqCst), 1);
}

#[derive(Clone, Copy)]
enum ProbeStall {
    Headers,
    Prefix,
}

#[kithara::test(native, tokio)]
#[case(ProbeStall::Headers)]
#[case(ProbeStall::Prefix)]
async fn cancellation_interrupts_a_stalled_probe(#[case] stall: ProbeStall) {
    let (reached, mut observed) = mpsc::unbounded_channel();
    let requests = Arc::new(AtomicUsize::new(0));
    let captured = Arc::clone(&requests);
    let server = TestHttpServer::new(Router::new().fallback(move |request: Request<Body>| {
        assert_eq!(request.method(), Method::GET);
        captured.fetch_add(1, Ordering::SeqCst);
        let reached = reached.clone();
        async move {
            if let ProbeStall::Headers = stall {
                reached.send(()).expect("header observer");
                return future::pending::<Response>().await;
            }
            let stream = futures::stream::once(async move {
                reached.send(()).expect("probe observer");
                Ok::<_, std::io::Error>(Bytes::from_static(b"#EX"))
            })
            .chain(futures::stream::once(future::pending::<
                Result<Bytes, std::io::Error>,
            >()));
            Response::builder()
                .header("content-type", "text/plain")
                .body(Body::from_stream(stream))
                .expect("stream response")
        }
    }))
    .await;
    let cancel = CancelToken::never().child();
    let mut input = config(server.url("/stalled"));
    input.cancel = Some(cancel.clone());
    let abort = async {
        observed.recv().await.expect("prefix arrived");
        cancel.cancel();
    };
    let (result, ()) = time::timeout(
        Duration::from_secs(2),
        future::join(Resource::probe_metadata(input, pools()), abort),
    )
    .await
    .expect("cancel stops the probe");
    let error = result.expect_err("cancelled probe");
    assert!(
        error.to_string().to_ascii_lowercase().contains("cancel"),
        "{error}"
    );
    assert_eq!(requests.load(Ordering::SeqCst), 1);
}

#[kithara::test(native, tokio)]
async fn playlist_marker_past_the_prefix_limit_is_not_inspected() {
    let body = [
        vec![b' '; super::PROBE_PREFIX_BYTES],
        MASTER.as_bytes().to_vec(),
    ]
    .concat();
    let server = TestHttpServer::new(Router::new().fallback(move || {
        let body = body.clone();
        async move { ([("content-type", "text/plain")], body) }
    }))
    .await;
    assert!(matches!(
        resolve_source(&config(server.url("/bounded")))
            .await
            .expect("bounded probe"),
        ResolvedSource::File { .. }
    ));
}
