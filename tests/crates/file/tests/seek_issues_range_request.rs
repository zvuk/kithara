#![cfg(not(target_arch = "wasm32"))]
#![forbid(unsafe_code)]

use std::{
    convert::Infallible,
    io::{self, Read, Seek, SeekFrom},
    sync::atomic::{AtomicU64, Ordering},
};

use axum::{
    Router,
    body::Body,
    extract::State,
    http::{HeaderMap, StatusCode, header},
    response::Response,
    routing::get,
};
use bytes::Bytes;
use futures::{StreamExt, stream};
use kithara::{
    assets::{AcquisitionResult, AssetStore, ReadSide, StorageBackend},
    download::{FetchCmd, FetchPeer},
    events::EventBus,
    file::{File, FileConfig, FileEvent},
    platform::{
        sync::Arc,
        time::{Duration, timeout},
        tokio::task::spawn_blocking,
    },
    stream::Stream,
};
use kithara_integration_tests::{
    ModeledServer,
    bufpool_ext::{TestPools, pools},
};
use kithara_test_utils::cancel_token;

const TOTAL: usize = 4096;
const SEEK_TO: u64 = 3072;

async fn restart_body(State(gets): State<Arc<AtomicU64>>, headers: HeaderMap) -> Response {
    assert!(!headers.contains_key(header::RANGE));
    if gets.fetch_add(1, Ordering::SeqCst) == 0 {
        let prefix = stream::iter([Ok::<_, Infallible>(Bytes::from_static(b"p"))]);
        return Response::new(Body::from_stream(prefix.chain(stream::pending())));
    }
    Response::builder()
        .header(header::CONTENT_LENGTH, "4")
        .body(Body::from("abcd"))
        .expect("full response")
}

#[kithara::test(tokio, multi_thread, timeout(Long))]
async fn a_cancelled_initial_body_requires_a_fresh_full_response() {
    let gets = Arc::new(AtomicU64::new(0));
    let server = ModeledServer::new(
        Router::new()
            .route("/file", get(restart_body))
            .with_state(Arc::clone(&gets)),
    );
    let downloader = server.downloader();
    let url = server.url("/file");
    let probe = downloader.register(
        Arc::new(FetchPeer {
            cancel: cancel_token(),
        }),
        None,
    );
    let initial = probe
        .open(FetchCmd::get(url.clone()).build())
        .await
        .expect("initial response");
    let store = AssetStore::builder(pools())
        .backend(StorageBackend::Memory)
        .build();
    let bus = EventBus::new(16);
    let mut events = bus.subscribe::<FileEvent>();
    let config = FileConfig::for_src(url.into())
        .store(store.clone())
        .downloader(downloader)
        .maybe_initial_response(Some(initial.into()))
        .events(bus)
        .build();
    let key = config.resource_key().expect("file key");
    let AcquisitionResult::Pending(attachment) = store
        .attach_pending_resource(&key, Arc::new(AtomicU64::new(0)), None)
        .expect("pending file")
    else {
        panic!("fresh file must be pending");
    };
    let (reader, lease, writer) = attachment.into();
    let writer = writer.expect("initial writer");
    let epoch = writer.epoch();
    assert_eq!(epoch.declare_len(4).current(), Some(true));
    lease.note_serves_ranges();
    assert!(matches!(
        epoch.write_at(3, b"x", Some(4)).current(),
        Some(Ok(()))
    ));
    drop(writer);

    let mut stream = Stream::<File<TestPools>>::new(config).await.expect("file");
    let stream = spawn_blocking(move || {
        let mut byte = [0];
        stream.read_exact(&mut byte).expect("initial prefix");
        assert_eq!(byte, *b"p");
        stream.seek(SeekFrom::Start(2)).expect("seek into gap");
        stream.read_exact(&mut byte).expect("replacement byte");
        assert_eq!(byte, *b"c");
        stream
    })
    .await
    .expect("reader");
    loop {
        match events.recv().await.expect("file event").event {
            FileEvent::CacheComplete { total_bytes } => {
                assert_eq!(total_bytes, 4);
                break;
            }
            FileEvent::Error { error } => panic!("file failed: {error}"),
            _ => {}
        }
    }
    assert_eq!(gets.load(Ordering::SeqCst), 2);
    let mut bytes = [0; 4];
    assert_eq!(reader.read_at(0, &mut bytes).expect("cached file"), 4);
    assert_eq!(bytes, *b"abcd");
    drop((stream, lease));
}

fn body() -> Vec<u8> {
    (0..TOTAL)
        .map(|i| u8::try_from(i % 251).unwrap_or(0))
        .collect()
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum RangeMode {
    Honoured,
    Ignored,
}

#[derive(Clone)]
struct RangeState {
    /// Start offset of the first ranged request, or `u64::MAX` while the server
    /// has only ever been asked for the whole body. First rather than last:
    /// skipped-span backfill also uses a ranged request. The test claims the
    /// seek is served first.
    first_range_start: Arc<AtomicU64>,
    mode: RangeMode,
}

/// `bytes=start-end` bounds, the inclusive end absent for an open-ended range.
fn range_bounds(headers: &HeaderMap) -> Option<(u64, Option<u64>)> {
    let value = headers.get(header::RANGE)?.to_str().ok()?;
    let (start, end) = value.strip_prefix("bytes=")?.split_once('-')?;
    let end = if end.is_empty() {
        None
    } else {
        Some(end.parse().ok()?)
    };
    Some((start.parse().ok()?, end))
}

/// The head request advertises byte ranges, stalls after a short prefix,
/// and never completes. Only a ranged request can serve a forward seek.
/// Backfill requests a closed range, and the client rejects an overshooting
/// `206`.
async fn serve(State(state): State<RangeState>, headers: HeaderMap) -> Response {
    /// Bytes the stalled head fetch delivers before it goes quiet forever.
    const HEAD_PREFIX: usize = 64;
    const CHUNK_SIZE: usize = 64;

    let bytes = body();
    let Some((start, end)) = range_bounds(&headers).filter(|(start, _)| *start > 0) else {
        let prefix = Bytes::copy_from_slice(&bytes[..HEAD_PREFIX]);
        let body = Body::from_stream(
            stream::iter(vec![Ok::<_, Infallible>(prefix)]).chain(stream::pending()),
        );
        return Response::builder()
            .status(StatusCode::OK)
            .header(header::ACCEPT_RANGES, "bytes")
            .header(header::CONTENT_LENGTH, TOTAL.to_string())
            .header(header::CONTENT_TYPE, "audio/mpeg")
            .body(body)
            .expect("stalled head response");
    };

    let _ = state.first_range_start.compare_exchange(
        u64::MAX,
        start,
        Ordering::SeqCst,
        Ordering::SeqCst,
    );
    if state.mode == RangeMode::Ignored {
        let chunks: Vec<Result<Bytes, Infallible>> = bytes
            .chunks(CHUNK_SIZE)
            .map(|chunk| Ok(Bytes::copy_from_slice(chunk)))
            .collect();
        return Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_LENGTH, TOTAL.to_string())
            .header(header::CONTENT_TYPE, "audio/mpeg")
            .body(Body::from_stream(stream::iter(chunks)))
            .expect("ignored range response");
    }
    let start = usize::try_from(start).expect("range start fits usize");
    let end = end.map_or(TOTAL - 1, |end| {
        usize::try_from(end)
            .expect("range end fits usize")
            .min(TOTAL - 1)
    });
    let span = &bytes[start..=end];
    Response::builder()
        .status(StatusCode::PARTIAL_CONTENT)
        .header(header::CONTENT_LENGTH, span.len().to_string())
        .header(
            header::CONTENT_RANGE,
            format!("bytes {start}-{end}/{TOTAL}"),
        )
        .header(header::CONTENT_TYPE, "audio/mpeg")
        .body(Body::from(Bytes::copy_from_slice(span)))
        .expect("ranged response")
}

#[kithara::test(tokio, multi_thread, timeout(Long), hang_timeout_secs(5))]
#[case::honoured(RangeMode::Honoured)]
#[case::ignored(RangeMode::Ignored)]
async fn a_forward_seek_asks_for_a_range_from_its_target(#[case] mode: RangeMode) {
    let first_range_start = Arc::new(AtomicU64::new(u64::MAX));
    let app = Router::new()
        .route("/audio.mp3", get(serve))
        .with_state(RangeState {
            first_range_start: Arc::clone(&first_range_start),
            mode,
        });
    let server = ModeledServer::new(app);
    let pools = pools();

    let config = FileConfig::for_src(server.url("/audio.mp3").into())
        .downloader(server.downloader())
        .store(
            AssetStore::builder(pools.clone())
                .backend(StorageBackend::Memory)
                .build(),
        )
        .build();
    let mut stream = Stream::<File<TestPools>>::new(config)
        .await
        .expect("remote stream");

    let sought = spawn_blocking(move || -> io::Result<Vec<u8>> {
        let mut head = [0u8; 16];
        stream.read_exact(&mut head).expect("head bytes arrive");
        stream.seek(SeekFrom::Start(SEEK_TO))?;
        match mode {
            RangeMode::Honoured => {
                let mut at_target = vec![0u8; 16];
                stream.read_exact(&mut at_target)?;
                Ok(at_target)
            }
            RangeMode::Ignored => {
                let mut byte = [0u8; 1];
                let n = stream.read(&mut byte)?;
                Ok(byte[..n].to_vec())
            }
        }
    });

    let result = timeout(Duration::from_secs(10), sought)
        .await
        .expect("a forward seek must be served by a range request, not by the stalled head fetch")
        .expect("reader task");

    assert_eq!(
        first_range_start.load(Ordering::SeqCst),
        SEEK_TO,
        "the seek must be fetched with a range request anchored at the seek target"
    );

    match mode {
        RangeMode::Honoured => {
            let at_target = result.expect("sought bytes arrive");
            let expected = body();
            let target = usize::try_from(SEEK_TO).expect("seek target fits usize");
            assert_eq!(
                at_target.as_slice(),
                &expected[target..target + 16],
                "the sought read must return the bytes under the new cursor"
            );
        }
        RangeMode::Ignored => {
            assert!(
                result.is_err(),
                "an ignored range past offset zero must fail the seek or read"
            );
        }
    }
}
