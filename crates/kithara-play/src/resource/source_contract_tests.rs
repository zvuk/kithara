#![cfg(not(target_arch = "wasm32"))]

use std::{
    collections::BTreeMap,
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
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
use kithara_events::EventBus;
use kithara_file::{FileError, FileEvent};
use kithara_net::{HttpClient, NetError, NetOptions};
use kithara_platform::{
    CancelScope, CancelToken,
    sync::{Arc, Mutex},
    time::{self, Duration},
    tokio::sync::{mpsc, watch},
};
use kithara_test_utils::{
    TestHttpServer,
    bufpool::{TestPools, pools},
    kithara,
};

use super::{ResolvedSource, ResourceSrc, resolve_source};
use crate::{Resource, ResourceConfig, SourceFailure, SourceFailureKind};

const MASTER: &str = "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=128000\nmedia.m3u8\n";
const MEDIA: &str = "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:2.0,\nsegment.ts\n#EXT-X-ENDLIST\n";
const TEST_DEADLINE: Duration = Duration::from_millis(500);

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

fn count(requests: &Requests, method: &Method, path: &str) -> usize {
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
    assert_eq!(count(&requests, &Method::GET, "/stream"), 1);
    assert_eq!(count(&requests, &Method::GET, "/media.m3u8"), 1);
    assert!(requests.lock().keys().all(|(method, _)| method != "HEAD"));
    assert_eq!(count(&requests, &Method::GET, "/segment.ts"), 0);
}

#[kithara::test(native, tokio)]
async fn redirected_playlist_uses_the_effective_base_url() {
    let (server, requests) = playlist_server("application/vnd.apple.mpegurl", false, true).await;
    let metadata = Resource::probe_metadata(config(server.url("/stream")), pools())
        .await
        .expect("redirected metadata");
    assert_eq!(metadata.duration, Some(Duration::from_secs(2)));
    assert_eq!(count(&requests, &Method::GET, "/stream"), 1);
    assert_eq!(count(&requests, &Method::GET, "/final/entry"), 1);
    assert_eq!(count(&requests, &Method::GET, "/final/media.m3u8"), 1);
    assert_eq!(count(&requests, &Method::GET, "/media.m3u8"), 0);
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
    let resolved = resolve_source(&mut config(server.url("/stream")))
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

#[kithara::test(native, tokio)]
#[case(StatusCode::UNAUTHORIZED)]
#[case(StatusCode::TOO_MANY_REQUESTS)]
async fn a_refused_probe_settles_the_reserved_file_session(#[case] status: StatusCode) {
    let server = TestHttpServer::new(Router::new().fallback(move || async move { status })).await;
    let bus = EventBus::new(64);
    let mut file_events = bus.subscribe::<FileEvent>();
    let mut input = config(server.url("/refused"));
    input.set_bus(bus);
    let error = Resource::probe_metadata(input, pools())
        .await
        .expect_err("a refused probe fails the load");

    let event = time::timeout(TEST_DEADLINE, file_events.recv())
        .await
        .expect("the file bus carries the refusal")
        .expect("the file bus stays open")
        .event;
    let FileEvent::Error {
        error: FileError::Io(failure),
    } = event
    else {
        panic!("a file error: {event:?}");
    };
    assert!(
        matches!(
            failure.cause.as_deref(),
            Some(NetError::Status { status: cause, .. }) if cause.get() == status.as_u16()
        ),
        "the file failure must keep the refusal as its typed cause: {failure}; {error}"
    );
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
        TEST_DEADLINE,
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
        vec![b' '; crate::consts::PROBE_PREFIX_BYTES],
        MASTER.as_bytes().to_vec(),
    ]
    .concat();
    let server = TestHttpServer::new(Router::new().fallback(move || {
        let body = body.clone();
        async move { ([("content-type", "text/plain")], body) }
    }))
    .await;
    assert!(matches!(
        resolve_source(&mut config(server.url("/bounded")))
            .await
            .expect("bounded probe"),
        ResolvedSource::File { .. }
    ));
}

fn credentials() -> kithara_net::Headers {
    let mut headers = kithara_net::Headers::default();
    headers.insert("aUtHoRiZaTiOn", "Bearer source-only");
    headers.insert("Proxy-AUTHORIZATION", "Basic source-only");
    headers.insert("CoOkIe", "session=source-only");
    headers.insert("x-source-test", "retained");
    headers
}

fn assert_no_credentials(request: &Request<Body>) {
    for name in ["authorization", "proxy-authorization", "cookie"] {
        assert!(!request.headers().contains_key(name), "leaked {name}");
    }
    assert_eq!(request.headers()["x-source-test"], "retained");
}

/// The inclusive interval a `bytes=start-end` or `bytes=start-` request asks
/// of a `total`-byte body, served the way an origin that honors ranges does.
fn byte_range(header: &str, total: u64) -> (u64, u64) {
    let (start, end) = header
        .strip_prefix("bytes=")
        .expect("a byte range")
        .split_once('-')
        .expect("a start and an end");
    let start = start.parse().expect("range start");
    let end = if end.is_empty() {
        total - 1
    } else {
        end.parse().expect("range end")
    };
    (start, end)
}

#[kithara::test(native, tokio)]
async fn cross_origin_hls_redirect_drops_credentials_on_followup_requests() {
    let media_requests = Arc::new(AtomicUsize::new(0));
    let captured = Arc::clone(&media_requests);
    let destination = TestHttpServer::new(Router::new().fallback(move |request: Request<Body>| {
        let captured = Arc::clone(&captured);
        async move {
            match request.uri().path() {
                "/entry" => {
                    ([("content-type", "application/vnd.apple.mpegurl")], MASTER).into_response()
                }
                "/media.m3u8" => {
                    assert_no_credentials(&request);
                    captured.fetch_add(1, Ordering::SeqCst);
                    MEDIA.into_response()
                }
                _ => StatusCode::NOT_FOUND.into_response(),
            }
        }
    }))
    .await;
    let target = destination.url("/entry").to_string();
    let origin = TestHttpServer::new(Router::new().fallback(move |request: Request<Body>| {
        let target = target.clone();
        async move {
            assert_eq!(request.headers()["authorization"], "Bearer source-only");
            assert_eq!(
                request.headers()["proxy-authorization"],
                "Basic source-only"
            );
            assert_eq!(request.headers()["cookie"], "session=source-only");
            Redirect::temporary(&target)
        }
    }))
    .await;
    let mut input = config(origin.url("/stream"));
    input.headers = Some(credentials());
    let metadata = Resource::probe_metadata(input, pools())
        .await
        .expect("redirected HLS metadata");
    assert_eq!(metadata.duration, Some(Duration::from_secs(2)));
    assert_eq!(media_requests.load(Ordering::SeqCst), 1);
}

/// A known progressive resource uses its existing file session, even when
/// opening a network request would fail. Both paths use the configured hint.
#[kithara::test(native, tokio)]
#[case::active(false)]
#[case::committed(true)]
async fn a_cached_file_resolves_without_a_network_probe(#[case] committed: bool) {
    use kithara_assets::{AcquisitionResult, AssetResource, WriteSide};

    let requests = Arc::new(AtomicUsize::new(0));
    let captured = Arc::clone(&requests);
    let server = TestHttpServer::new(Router::new().fallback(move || {
        captured.fetch_add(1, Ordering::SeqCst);
        async { StatusCode::SERVICE_UNAVAILABLE }
    }))
    .await;
    let mut input = config(server.url("/entry"));
    input.hint = Some("wav".to_owned());
    input.discriminator = Some("cached-track".to_owned());
    let key = input
        .asset_key(&AssetResource::Source {
            extension: "wav".to_owned(),
        })
        .expect("file cache key");
    let AcquisitionResult::Pending(writer) = input
        .store
        .acquire_resource(&key, None)
        .expect("cache acquisition")
    else {
        panic!("a fresh cache entry needs a writer");
    };
    writer.write_at(0, b"RIFF").expect("cached prefix");
    let (_writer, _reader) = if committed {
        (None, Some(writer.commit(Some(4)).expect("committed file")))
    } else {
        (Some(writer), None)
    };
    assert!(matches!(
        resolve_source(&mut input)
            .await
            .expect("cached file resolves"),
        ResolvedSource::File { response: None, .. }
    ));
    assert_eq!(requests.load(Ordering::SeqCst), 0);
}

/// Hold the first GET before its headers so a second file opener enters the
/// exact window between source classification and progressive-file creation.
#[kithara::test(native, tokio)]
#[case::file("file")]
#[case::hls("hls")]
#[case::error("error")]
#[case::cancel("cancel")]
async fn source_detection_claims_the_file_session_before_response_headers(
    #[case] outcome: &'static str,
) {
    use kithara_assets::{AcquisitionResult, AssetResource, AssetResourceState, ReadSide};
    use kithara_platform::sync::Notify;
    use kithara_stream::StreamType;

    let requests = Arc::new(AtomicUsize::new(0));
    let release = Arc::new(Notify::default());
    let (entered, mut entry) = mpsc::unbounded_channel();
    let captured = Arc::clone(&requests);
    let gate = Arc::clone(&release);
    let server = TestHttpServer::new(Router::new().fallback(move || {
        let captured = Arc::clone(&captured);
        let gate = Arc::clone(&gate);
        let entered = entered.clone();
        async move {
            captured.fetch_add(1, Ordering::SeqCst);
            entered.send(()).expect("GET observer");
            gate.notified().await;
            match outcome {
                "hls" => {
                    ([("content-type", "application/vnd.apple.mpegurl")], MEDIA).into_response()
                }
                "error" => StatusCode::SERVICE_UNAVAILABLE.into_response(),
                _ => ([("content-type", "audio/mpeg")], vec![7_u8; 4096]).into_response(),
            }
        }
    }))
    .await;
    let mut input = config(server.url("/entry"));
    let cancel = CancelToken::never().child();
    input.cancel = Some(cancel.clone());
    let sibling = input.build_file_stream_config(None).0;
    let store = input.store.clone();
    let key = input
        .asset_key(&AssetResource::Source {
            extension: "bin".to_owned(),
        })
        .expect("file cache key");
    let (resolved, reader, _follower) = {
        let resolution = resolve_source(&mut input);
        kithara_platform::tokio::pin!(resolution);
        kithara_platform::tokio::select! {
            result = &mut resolution => panic!("headers must still be gated: {}", result.is_ok()),
            entry = entry.recv() => entry.expect("initial GET entered"),
        }
        assert_eq!(
            store.resource_state(&key).expect("reserved state"),
            AssetResourceState::Active
        );
        let AcquisitionResult::Joined(reader) =
            store.acquire_resource(&key, None).expect("joined reader")
        else {
            panic!("detection must already own the file writer");
        };
        let follower = kithara_file::File::<TestPools>::create(sibling)
            .await
            .expect("joined file source");
        if outcome == "cancel" {
            cancel.cancel();
        } else {
            release.notify_one();
        }
        (resolution.await, reader, follower)
    };
    match outcome {
        "file" => {
            let ResolvedSource::File { src, response } = resolved.expect("progressive source")
            else {
                panic!("expected a file");
            };
            input.src = src;
            let audio = input.build_file_config(None, response);
            let _producer = kithara_file::File::<TestPools>::create(audio.stream().clone())
                .await
                .expect("reserved file source");
            wait_for_cached(&store, &key, 0..4096).await;
            let mut bytes = [0; 4];
            assert_eq!(reader.read_at(0, &mut bytes).expect("shared bytes"), 4);
            assert_eq!(bytes, [7; 4]);
        }
        "hls" => {
            assert!(matches!(resolved, Ok(ResolvedSource::Hls { .. })));
        }
        _ => {
            assert!(resolved.is_err());
        }
    }
    if outcome != "file" {
        let wait_cancel = CancelToken::never().child();
        let waiter_cancel = wait_cancel.clone();
        let mut waiter = kithara_platform::tokio::task::spawn_blocking(move || {
            reader.wait_range_with_cancel(0..1, &waiter_cancel)
        });
        let result = if let Ok(joined) = time::timeout(TEST_DEADLINE, &mut waiter).await {
            joined.expect("joined waiter task")
        } else {
            wait_cancel.cancel();
            let _ = waiter.await;
            panic!("joined wait must terminate within {TEST_DEADLINE:?}");
        };
        assert!(result.is_err());
    }
    assert_eq!(requests.load(Ordering::SeqCst), 1, "one shared GET");
}

#[kithara::test(native, tokio)]
async fn concurrent_extensionless_hls_probes_agree_on_hls() {
    use kithara_platform::sync::Notify;

    let requests = Requests::default();
    let release = Arc::new(Notify::default());
    let (entered, mut entry) = mpsc::unbounded_channel();
    let captured = Arc::clone(&requests);
    let gate = Arc::clone(&release);
    let server = TestHttpServer::new(Router::new().fallback(move |request: Request<Body>| {
        let captured = Arc::clone(&captured);
        let gate = Arc::clone(&gate);
        let entered = entered.clone();
        async move {
            let path = request.uri().path().to_owned();
            *captured
                .lock()
                .entry((request.method().to_string(), path.clone()))
                .or_default() += 1;
            match path.as_str() {
                "/stream" => {
                    entered.send(()).expect("GET observer");
                    gate.notified().await;
                    ([("content-type", "application/vnd.apple.mpegurl")], MASTER).into_response()
                }
                "/media.m3u8" => MEDIA.into_response(),
                _ => StatusCode::NOT_FOUND.into_response(),
            }
        }
    }))
    .await;

    let first_input = config(server.url("/stream"));
    let second_input =
        ResourceConfig::<TestPools>::for_src(ResourceSrc::Url(server.url("/stream")))
            .store(first_input.store.clone())
            .downloader(
                first_input
                    .downloader
                    .clone()
                    .expect("test config downloader"),
            )
            .build();

    let first =
        kithara_platform::tokio::task::spawn(Resource::probe_metadata(first_input, pools()));
    time::timeout(TEST_DEADLINE, entry.recv())
        .await
        .expect("first probe entered GET")
        .expect("entry observer");
    let second =
        kithara_platform::tokio::task::spawn(Resource::probe_metadata(second_input, pools()));
    time::sleep(Duration::from_millis(20)).await;
    release.notify_one();

    let (first_result, second_result) = time::timeout(TEST_DEADLINE, future::join(first, second))
        .await
        .expect("concurrent HLS probes must complete");
    let first_meta = first_result
        .expect("first probe task")
        .expect("first probe resolves HLS");
    let second_meta = second_result
        .expect("second probe task")
        .expect("second probe resolves HLS");
    assert_eq!(first_meta.duration, Some(Duration::from_secs(2)));
    assert_eq!(second_meta.duration, Some(Duration::from_secs(2)));
    assert_eq!(
        count(&requests, &Method::GET, "/stream"),
        1,
        "concurrent extensionless HLS probes share one entry GET"
    );
}

type FileSource = <kithara_file::File<TestPools> as kithara_stream::StreamType>::Source;

async fn open_initial_file(
    mut input: ResourceConfig<TestPools>,
) -> (
    FileSource,
    AssetStore<TestPools>,
    kithara_assets::ResourceKey,
    ResourceSrc,
) {
    use kithara_assets::AssetResource;
    use kithara_stream::StreamType;

    let key = input
        .asset_key(&AssetResource::Source {
            extension: "bin".to_owned(),
        })
        .expect("file cache key");
    let ResolvedSource::File { src, response } = resolve_source(&mut input)
        .await
        .expect("progressive source")
    else {
        panic!("expected a progressive response");
    };
    let effective_src = src.clone();
    input.src = src;
    let store = input.store.clone();
    let audio = input.build_file_config(None, response);
    let source = kithara_file::File::<TestPools>::create(audio.stream().clone())
        .await
        .expect("initial file source");
    (source, store, key, effective_src)
}

async fn wait_for_cached(
    store: &AssetStore<TestPools>,
    key: &kithara_assets::ResourceKey,
    range: std::ops::Range<u64>,
) {
    kithara_test_utils::wait_until(TEST_DEADLINE, "initial bytes reached the cache", || {
        store.contains_range(key, range.clone())
    })
    .await
    .expect("initial bytes reached the cache");
}

#[kithara::test(native, tokio)]
#[case(None)]
#[case(Some(512))]
async fn initial_file_seek_cancels_a_stalled_body_and_drops_cross_origin_credentials(
    #[case] look_ahead: Option<u64>,
) {
    use kithara_assets::AssetResource;
    use kithara_stream::Source;

    let (ranges, mut observed) = mpsc::unbounded_channel();
    let destination = TestHttpServer::new(Router::new().fallback(move |request: Request<Body>| {
        let ranges = ranges.clone();
        async move {
            if let Some(range) = request.headers().get("range") {
                assert_eq!(request.uri().path(), "/entry");
                assert_no_credentials(&request);
                let range = range.to_str().expect("range header");
                ranges.send(range.to_owned()).expect("range observer");
                let (start, end) = byte_range(range, 4096);
                let length = usize::try_from(end - start + 1).expect("range length fits usize");
                return Response::builder()
                    .status(StatusCode::PARTIAL_CONTENT)
                    .header("content-range", format!("bytes {start}-{end}/4096"))
                    .header("content-length", length.to_string())
                    .body(Body::from(vec![7_u8; length]))
                    .expect("ranged response");
            }
            let body = futures::stream::once(async {
                Ok::<_, std::io::Error>(Bytes::from(vec![7_u8; 512]))
            })
            .chain(futures::stream::once(future::pending::<
                Result<Bytes, std::io::Error>,
            >()));
            Response::builder()
                .header("content-type", "audio/wav")
                .header("content-length", "4096")
                .header("accept-ranges", "bytes")
                .body(Body::from_stream(body))
                .expect("stalled response")
        }
    }))
    .await;
    let target = destination.url("/entry").to_string();
    let origin = TestHttpServer::new(Router::new().fallback(move || {
        let target = target.clone();
        async move { Redirect::temporary(&target) }
    }))
    .await;
    let mut input = config(origin.url("/stream"));
    input.headers = Some(credentials());
    input.file.look_ahead_bytes = look_ahead;
    let redirected_key =
        ResourceConfig::<TestPools>::for_src(ResourceSrc::Url(destination.url("/entry")))
            .store(input.store.clone())
            .build()
            .asset_key(&AssetResource::Source {
                extension: "bin".to_owned(),
            })
            .expect("redirected file cache key");
    let (mut source, store, key, effective_src) = open_initial_file(input).await;
    assert_eq!(effective_src, ResourceSrc::Url(destination.url("/entry")));
    assert_ne!(key, redirected_key);
    wait_for_cached(&store, &key, 0..512).await;
    assert!(!store.contains_range(&redirected_key, 0..1));
    source.set_position(3072);
    let _ = source.wait_range(3072..4096, Some(Duration::ZERO), None);
    let range = time::timeout(TEST_DEADLINE, observed.recv())
        .await
        .expect("seek replaces stalled initial GET")
        .expect("replacement range");
    assert!(range.starts_with("bytes=3072-"), "{range}");
    wait_for_cached(&store, &key, 3072..4096).await;
    let mut tail = [0_u8; 1024];
    assert!(
        matches!(source.read_at(3072, &mut tail).expect("seek target"), kithara_stream::ReadOutcome::Bytes(count) if count.get() == tail.len())
    );
    assert_eq!(tail, [7_u8; 1024]);
}

#[kithara::test(native, tokio)]
async fn initial_file_obeys_watermark_and_replays_the_unread_chunk_tail() {
    use kithara_stream::{ReadOutcome, Source};

    let requests = Arc::new(AtomicUsize::new(0));
    let captured = Arc::clone(&requests);
    let bytes: Vec<u8> = (0..4096)
        .map(|index| u8::try_from(index % 251).expect("byte-sized remainder"))
        .collect();
    let expected = bytes.clone();
    let server = TestHttpServer::new(Router::new().fallback(move |request: Request<Body>| {
        let captured = Arc::clone(&captured);
        let bytes = bytes.clone();
        async move {
            assert!(request.headers().get("range").is_none());
            captured.fetch_add(1, Ordering::SeqCst);
            ([("content-type", "audio/wav")], bytes)
        }
    }))
    .await;
    let mut input = config(server.url("/entry"));
    input.file.look_ahead_bytes = Some(512);
    let (mut source, store, key, _) = open_initial_file(input).await;
    wait_for_cached(&store, &key, 0..512).await;
    time::sleep(Duration::from_millis(20)).await;
    assert!(
        !store.contains_range(&key, 512..513),
        "prefetch exceeded the watermark"
    );
    let _ = source.wait_range(512..1024, Some(Duration::ZERO), None);
    wait_for_cached(&store, &key, 0..1024).await;
    time::sleep(Duration::from_millis(20)).await;
    assert!(
        !store.contains_range(&key, 1024..1025),
        "prefetch ignored the updated watermark"
    );
    let mut received = vec![0_u8; 1024];
    assert!(
        matches!(source.read_at(0, &mut received).expect("cached prefix"), ReadOutcome::Bytes(count) if count.get() == received.len())
    );
    assert_eq!(received, expected[..1024]);
    let _ = source.wait_range(1024..4096, Some(Duration::ZERO), None);
    wait_for_cached(&store, &key, 0..4096).await;
    let mut complete = vec![0_u8; 4096];
    assert!(
        matches!(source.read_at(0, &mut complete).expect("full cached body"), ReadOutcome::Bytes(count) if count.get() == complete.len())
    );
    assert_eq!(complete, expected);
    assert_eq!(requests.load(Ordering::SeqCst), 1);
}

/// A queue prefetch resolves an HTTP candidate before it claims anything: an
/// HLS delivery stays out of the file store, and playback still reads the
/// delivery as HLS.
#[kithara::test(native, tokio)]
async fn a_prefetch_leaves_an_hls_delivery_to_its_own_path() {
    let (server, requests) = playlist_server("application/vnd.apple.mpegurl", false, false).await;
    let input = config(server.url("/stream"));
    let key = input
        .prefetch_key()
        .expect("an HTTP candidate has a file identity");
    let store = input.store().clone();
    let lease = input
        .prefetch(CancelScope::new(None).token())
        .await
        .expect("a prefetch resolves its candidate");
    assert!(
        lease.is_none(),
        "an HLS delivery is not a file prefix to hand over"
    );
    assert!(
        !store.contains_range(&key, 0..1),
        "an HLS delivery never reaches the file store"
    );
    let ResolvedSource::Hls { playlist, .. } = resolve_source(&mut config(server.url("/stream")))
        .await
        .expect("playback resolves the delivery")
    else {
        panic!("playback still reads the delivery as HLS");
    };
    assert!(playlist.is_some(), "playback keeps its entry playlist");
    assert_eq!(
        count(&requests, &Method::GET, "/stream"),
        2,
        "the prefetch and playback each probe once"
    );
    assert_eq!(
        count(&requests, &Method::GET, "/media.m3u8"),
        0,
        "a prefetch reads no media playlist"
    );
}

/// The session a prefetch resolves was claimed with playback's bounded demand.
/// The cache still reads the whole file, with no reader to move that demand.
#[kithara::test(native, tokio)]
async fn a_prefetch_caches_the_whole_file_under_a_bounded_session() {
    const BODY: usize = 4096;

    let requests = Arc::new(AtomicUsize::new(0));
    let captured = Arc::clone(&requests);
    let server = TestHttpServer::new(Router::new().fallback(move |request: Request<Body>| {
        let captured = Arc::clone(&captured);
        async move {
            assert_eq!(request.method(), Method::GET);
            assert!(
                request.headers().get("range").is_none(),
                "the cache reads one plain body"
            );
            captured.fetch_add(1, Ordering::SeqCst);
            (
                [
                    ("content-type", "audio/mpeg".to_owned()),
                    ("content-length", BODY.to_string()),
                ],
                vec![7_u8; BODY],
            )
        }
    }))
    .await;
    let mut input = config(server.url("/entry"));
    input.file.look_ahead_bytes = Some(64);
    let key = input
        .prefetch_key()
        .expect("a file candidate has an identity");
    let store = input.store().clone();
    let lease = time::timeout(
        TEST_DEADLINE * 40,
        input.prefetch(CancelScope::new(None).token()),
    )
    .await
    .expect("the cache finishes without a reader")
    .expect("the prefetch resolves its candidate");
    assert!(
        lease.is_none(),
        "a completed cache leaves no prefix to hand over"
    );
    assert_eq!(store.final_len(&key), Some(BODY as u64));
    assert_eq!(requests.load(Ordering::SeqCst), 1);
}

#[derive(Clone, Copy)]
enum PlaybackArrival {
    /// Playback resolves while the cancelled prefetch still owns the session.
    BehindTheWriter,
    /// Playback resolves once the cancelled prefetch has left its prefix.
    AfterTheWriterLeft,
}

/// Open the prefetched session the way playback does once its source is
/// resolved. A successor probes only when the session it finds carries no
/// verdict to follow.
async fn attach_playback_after_prefetch(
    mut input: ResourceConfig<TestPools>,
    elected_writer: bool,
    own_probe: bool,
) -> FileSource {
    use kithara_stream::StreamType;

    let ResolvedSource::File { src, response } = resolve_source(&mut input)
        .await
        .expect("playback follows the prefetch")
    else {
        panic!("playback reads the prefetched session as a file");
    };
    assert_eq!(
        response.is_some(),
        own_probe,
        "a successor probes only when no verdict is left to follow"
    );
    assert_eq!(
        input
            .file_reservation
            .as_ref()
            .is_some_and(kithara_file::FileReservation::is_writer),
        elected_writer,
        "the successor holds the writer role only once the prefetch left"
    );
    input.src = src;
    let audio = input.build_file_config(None, response);
    kithara_file::File::<TestPools>::create(audio.stream().clone())
        .await
        .expect("playback attaches to the prefetched session")
}

/// A prefetch keeps the session it resolved and hands it to playback. The
/// successor reads the writer's verdict instead of sending its own probe and
/// resumes at the retained prefix, whether it arrives as a follower or as the
/// session's next writer, and through a redirect that moves the entry URL.
#[kithara::test(native, tokio)]
#[case::direct(false, PlaybackArrival::BehindTheWriter)]
#[case::direct_after_leave(false, PlaybackArrival::AfterTheWriterLeft)]
#[case::redirected(true, PlaybackArrival::BehindTheWriter)]
#[case::redirected_after_leave(true, PlaybackArrival::AfterTheWriterLeft)]
async fn a_prefetched_file_hands_its_session_to_playback_without_a_second_probe(
    #[case] redirect: bool,
    #[case] arrival: PlaybackArrival,
) {
    const PREFIX: u64 = 512;
    const BODY: u64 = 4096;

    let (ranges, mut observed) = mpsc::unbounded_channel();
    let destination_requests = Requests::default();
    let counted = Arc::clone(&destination_requests);
    let destination = TestHttpServer::new(Router::new().fallback(move |request: Request<Body>| {
        let ranges = ranges.clone();
        let captured = Arc::clone(&counted);
        async move {
            *captured
                .lock()
                .entry((
                    request.method().to_string(),
                    request.uri().path().to_owned(),
                ))
                .or_default() += 1;
            if let Some(range) = request.headers().get("range") {
                let range = range.to_str().expect("range header").to_owned();
                ranges.send(range.clone()).expect("range observer");
                let (start, end) = byte_range(&range, BODY);
                let length = usize::try_from(end - start + 1).expect("range length fits usize");
                return Response::builder()
                    .status(StatusCode::PARTIAL_CONTENT)
                    .header("content-type", "audio/mpeg")
                    .header("content-range", format!("bytes {start}-{end}/{BODY}"))
                    .header("content-length", length.to_string())
                    .body(Body::from(vec![7_u8; length]))
                    .expect("ranged response");
            }
            let body = futures::stream::once(async {
                Ok::<_, std::io::Error>(Bytes::from(vec![
                    7_u8;
                    usize::try_from(PREFIX)
                        .expect("prefix length fits usize")
                ]))
            })
            .chain(futures::stream::once(future::pending::<
                Result<Bytes, std::io::Error>,
            >()));
            Response::builder()
                .header("content-type", "audio/mpeg")
                .header("content-length", BODY.to_string())
                .header("accept-ranges", "bytes")
                .body(Body::from_stream(body))
                .expect("stalled initial response")
        }
    }))
    .await;
    let mut origin = None;
    let input = if redirect {
        let target = destination.url("/entry").to_string();
        let server = TestHttpServer::new(Router::new().fallback(move || {
            let target = target.clone();
            async move { Redirect::temporary(&target) }
        }))
        .await;
        let input = config(server.url("/stream"));
        origin = Some(server);
        input
    } else {
        config(destination.url("/entry"))
    };
    let key = input
        .prefetch_key()
        .expect("a file candidate has an identity");
    let store = input.store().clone();
    let cancel = CancelScope::new(None).token();
    let (lease, source) = match arrival {
        PlaybackArrival::BehindTheWriter => {
            let prefetch = {
                let cancel = cancel.clone();
                let input = input.clone();
                async move {
                    input
                        .prefetch(cancel)
                        .await
                        .expect("the prefetch resolves its candidate")
                }
            };
            let playback = async {
                wait_for_cached(&store, &key, 0..PREFIX).await;
                cancel.cancel();
                attach_playback_after_prefetch(input, false, false).await
            };
            time::timeout(TEST_DEADLINE * 40, async {
                futures::join!(prefetch, playback)
            })
            .await
            .expect("the handoff completes")
        }
        PlaybackArrival::AfterTheWriterLeft => {
            let prefetch = {
                let cancel = cancel.clone();
                let input = input.clone();
                async move {
                    input
                        .prefetch(cancel)
                        .await
                        .expect("the prefetch resolves its candidate")
                }
            };
            let written = async {
                wait_for_cached(&store, &key, 0..PREFIX).await;
                cancel.cancel();
            };
            let (lease, ()) = time::timeout(TEST_DEADLINE * 20, async {
                futures::join!(prefetch, written)
            })
            .await
            .expect("the cancelled prefetch settles");
            // A store keeps one left prefix at a time: a later prefetch that is
            // cancelled discards whatever nobody has claimed. The prefix above
            // must already be claimed under the identity playback attaches to.
            let mut later = input.clone();
            later.src = ResourceSrc::Url(destination.url("/later"));
            let later_key = later.prefetch_key().expect("a second file identity");
            let later_cancel = CancelScope::new(None).token();
            let later_prefetch = {
                let later = later.clone();
                let cancel = later_cancel.clone();
                async move {
                    later
                        .prefetch(cancel)
                        .await
                        .expect("the later prefetch resolves its candidate")
                }
            };
            let later_written = async {
                wait_for_cached(&store, &later_key, 0..PREFIX).await;
                later_cancel.cancel();
            };
            let (later_lease, ()) = time::timeout(TEST_DEADLINE * 20, async {
                futures::join!(later_prefetch, later_written)
            })
            .await
            .expect("the later prefetch settles");
            drop(later_lease);
            assert!(
                store.contains_range(&key, 0..PREFIX),
                "a claimed prefix survives a later cancelled prefetch"
            );
            (
                lease,
                attach_playback_after_prefetch(input, true, false).await,
            )
        }
    };
    let lease = lease.expect("a cancelled prefix is kept for playback");
    wait_for_cached(&store, &key, 0..BODY).await;
    assert_eq!(store.final_len(&key), Some(BODY));
    let range = time::timeout(TEST_DEADLINE, observed.recv())
        .await
        .expect("playback resumes once")
        .expect("the resumed range");
    assert!(range.starts_with("bytes=512-"), "{range}");
    assert!(
        observed.try_recv().is_err(),
        "the retained prefix is not requested again"
    );
    assert_eq!(
        count(&destination_requests, &Method::GET, "/entry"),
        2,
        "one probe and one resumed range"
    );
    drop((lease, source, origin));
}

/// Playback takes a track over while the queue is still resolving that
/// track's prefetch, so it joins the session the probe is about to classify.
/// Cancelling the prefetch interrupts that probe, and playback, left with no
/// verdict to follow, resolves the source afresh as the session's writer.
#[kithara::test(native, tokio)]
async fn a_prefetch_cancelled_during_its_probe_leaves_playback_to_resolve_afresh() {
    const BODY: u64 = 4096;

    let (arrived, mut arrivals) = mpsc::unbounded_channel();
    let (release, released) = watch::channel(false);
    let requests = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&requests);
    let server = TestHttpServer::new(Router::new().fallback(move |request: Request<Body>| {
        let arrived = arrived.clone();
        let mut released = released.clone();
        let counted = Arc::clone(&counted);
        async move {
            assert_eq!(request.method(), Method::GET);
            counted.fetch_add(1, Ordering::SeqCst);
            arrived.send(()).expect("the probe observer");
            while !*released.borrow_and_update() {
                released
                    .changed()
                    .await
                    .expect("the test answers the probe");
            }
            (
                [
                    ("content-type", "audio/mpeg".to_owned()),
                    ("content-length", BODY.to_string()),
                ],
                vec![7_u8; usize::try_from(BODY).expect("body length fits usize")],
            )
        }
    }))
    .await;
    let input = config(server.url("/entry"));
    let key = input
        .prefetch_key()
        .expect("a file candidate has an identity");
    let store = input.store().clone();
    let cancel = CancelScope::new(None).token();
    let prefetch = {
        let cancel = cancel.clone();
        let input = input.clone();
        async move {
            input
                .prefetch(cancel)
                .await
                .expect("a cancelled prefetch is not an error")
        }
    };
    let playback = async {
        arrivals.recv().await.expect("the prefetch probes");
        cancel.cancel();
        let joined = attach_playback_after_prefetch(input, true, true);
        let answer = async {
            arrivals.recv().await.expect("playback probes afresh");
            release.send(true).expect("the probes are answered once");
        };
        let (source, ()) = futures::join!(joined, answer);
        source
    };
    let (lease, source) = time::timeout(TEST_DEADLINE * 20, async {
        let (lease, source) = futures::join!(prefetch, playback);
        (lease, source)
    })
    .await
    .expect("the cancelled probe and the takeover settle");
    assert!(
        lease.is_none(),
        "a cancelled prefetch keeps no prefix of its own"
    );
    time::timeout(TEST_DEADLINE * 20, wait_for_cached(&store, &key, 0..BODY))
        .await
        .expect("playback takes the session over and reads the whole body");
    assert_eq!(store.final_len(&key), Some(BODY));
    assert_eq!(
        requests.load(Ordering::SeqCst),
        2,
        "the cancelled probe and playback's own"
    );
    drop(source);
}

/// A probe that never answers must not outlive the prefetch that sent it.
/// Cancelling the prefetch interrupts the probe without any answer from the
/// origin, frees the caller, and leaves playback to resolve the source afresh.
#[kithara::test(native, tokio)]
async fn a_cancelled_prefetch_abandons_its_stalled_probe() {
    const BODY: u64 = 4096;

    let (arrived, mut arrivals) = mpsc::unbounded_channel();
    let stalled = Arc::new(AtomicBool::new(true));
    let requests = Arc::new(AtomicUsize::new(0));
    let held = Arc::clone(&stalled);
    let counted = Arc::clone(&requests);
    let server = TestHttpServer::new(Router::new().fallback(move |request: Request<Body>| {
        let arrived = arrived.clone();
        let stalled = Arc::clone(&held);
        let counted = Arc::clone(&counted);
        async move {
            assert_eq!(request.method(), Method::GET);
            counted.fetch_add(1, Ordering::SeqCst);
            arrived.send(()).expect("the probe observer");
            if stalled.load(Ordering::SeqCst) {
                return future::pending::<Response>().await;
            }
            (
                [
                    ("content-type", "audio/mpeg".to_owned()),
                    ("content-length", BODY.to_string()),
                ],
                vec![7_u8; usize::try_from(BODY).expect("body length fits usize")],
            )
                .into_response()
        }
    }))
    .await;
    let input = config(server.url("/entry"));
    let key = input
        .prefetch_key()
        .expect("a file candidate has an identity");
    let store = input.store().clone();
    let cancel = CancelScope::new(None).token();
    let prefetch = {
        let cancel = cancel.clone();
        let input = input.clone();
        async move {
            input
                .prefetch(cancel)
                .await
                .expect("a cancelled prefetch is not an error")
        }
    };
    let stop = async {
        arrivals.recv().await.expect("the prefetch probes");
        cancel.cancel();
    };
    let lease = time::timeout(TEST_DEADLINE * 20, async {
        let (lease, ()) = futures::join!(prefetch, stop);
        lease
    })
    .await
    .expect("a cancelled prefetch does not wait for its probe");
    assert!(
        lease.is_none(),
        "a cancelled prefetch keeps nothing to hand over"
    );
    assert_eq!(
        requests.load(Ordering::SeqCst),
        1,
        "a cancelled probe is not retried"
    );

    stalled.store(false, Ordering::SeqCst);
    let source = attach_playback_after_prefetch(input, true, true).await;
    time::timeout(TEST_DEADLINE * 20, wait_for_cached(&store, &key, 0..BODY))
        .await
        .expect("playback resolves afresh and reads the whole body");
    assert_eq!(store.final_len(&key), Some(BODY));
    assert_eq!(
        requests.load(Ordering::SeqCst),
        2,
        "the stalled probe and playback's own"
    );
    drop(source);
}

#[kithara::test(native, tokio)]
#[case::auth_expired(StatusCode::UNAUTHORIZED, None, SourceFailureKind::AuthExpired)]
#[case::forbidden(StatusCode::FORBIDDEN, None, SourceFailureKind::Forbidden)]
#[case::unavailable(StatusCode::NOT_FOUND, None, SourceFailureKind::Unavailable)]
#[case::rate_limited(
    StatusCode::TOO_MANY_REQUESTS,
    Some("30"),
    SourceFailureKind::RateLimited {
        retry_after_secs: Some(30),
    }
)]
async fn concurrent_probe_follower_preserves_typed_http_failure_classification(
    #[case] status: StatusCode,
    #[case] retry_after: Option<&'static str>,
    #[case] expected: SourceFailureKind,
) {
    use kithara_platform::sync::Notify;

    let requests = Arc::new(AtomicUsize::new(0));
    let release = Arc::new(Notify::default());
    let (entered, mut entry) = mpsc::unbounded_channel();
    let captured = Arc::clone(&requests);
    let gate = Arc::clone(&release);
    let server = TestHttpServer::new(Router::new().fallback(move || {
        let captured = Arc::clone(&captured);
        let gate = Arc::clone(&gate);
        let entered = entered.clone();
        async move {
            captured.fetch_add(1, Ordering::SeqCst);
            entered.send(()).expect("GET observer");
            gate.notified().await;
            let mut builder = Response::builder().status(status);
            if let Some(delay) = retry_after {
                builder = builder.header("retry-after", delay);
            }
            builder
                .body(Body::from("refused"))
                .expect("refused response")
        }
    }))
    .await;

    let bus = EventBus::new(64);
    let mut file_events = bus.subscribe::<FileEvent>();
    let mut writer_input = config(server.url("/refused"));
    writer_input.set_bus(bus.clone());
    let mut follower_input =
        ResourceConfig::<TestPools>::for_src(ResourceSrc::Url(server.url("/refused")))
            .store(writer_input.store.clone())
            .downloader(
                writer_input
                    .downloader
                    .clone()
                    .expect("test config downloader"),
            )
            .build();
    follower_input.set_bus(bus);

    let writer = resolve_source(&mut writer_input);
    let follower = resolve_source(&mut follower_input);
    kithara_platform::tokio::pin!(writer);
    kithara_platform::tokio::pin!(follower);

    kithara_platform::tokio::select! {
        result = &mut writer => panic!("writer probe must remain gated: {}", result.is_ok()),
        arrived = entry.recv() => arrived.expect("writer GET entered"),
    }
    assert!(
        futures::poll!(&mut follower).is_pending(),
        "follower must join the pending classification feed before server responds"
    );
    release.notify_one();

    let (writer_result, follower_result) =
        time::timeout(TEST_DEADLINE, future::join(writer, follower))
            .await
            .expect("both concurrent probes must settle");
    let Err(writer_err) = writer_result else {
        panic!("writer must observe refused fetch");
    };
    let Err(follower_err) = follower_result else {
        panic!("follower must observe refused fetch");
    };

    assert_eq!(
        SourceFailure::classify(&writer_err).kind,
        expected,
        "writer must classify typed HTTP failure: {writer_err}"
    );
    assert_eq!(
        SourceFailure::classify(&follower_err).kind,
        expected,
        "follower must classify typed HTTP failure without string parsing: {follower_err}"
    );
    assert_eq!(
        requests.load(Ordering::SeqCst),
        1,
        "concurrent probes on the same URL must issue one shared GET"
    );

    let mut file_errors = Vec::new();
    while let Ok(envelope) = file_events.try_recv() {
        if let FileEvent::Error { error } = envelope.event {
            file_errors.push(error);
        }
    }
    assert_eq!(
        file_errors.len(),
        1,
        "concurrent probes on the same URL must settle the shared file session once: {file_errors:?}"
    );
    let FileError::Io(failure) = &file_errors[0] else {
        panic!(
            "settled file error must be FileError::Io: {:?}",
            file_errors[0]
        );
    };
    assert!(
        matches!(
            failure.cause.as_deref(),
            Some(NetError::Status { status: cause, .. }) if cause.get() == status.as_u16()
        ),
        "settled file error must carry the typed HTTP status cause: {failure:?}"
    );
}
