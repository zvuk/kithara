#![cfg(not(target_arch = "wasm32"))]
#![forbid(unsafe_code)]

//! A server sends a prefix and stalls. Resume from the gap if it recovers.
//! A permanent stall must stop after it spends its retry budget.
use std::{
    io,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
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
use futures::stream;
use kithara::{
    assets::{AssetStore, StorageBackend},
    download::{Downloader, DownloaderConfig},
    events::EventBus,
    file::{File, FileConfig, FileEvent, FileSrc},
    net::{HttpClient, NetOptions, RetryPolicy},
    platform::{CancelToken, time::Duration},
    stream::Stream,
};
use kithara_integration_tests::{
    bufpool_ext::{TestPools, pools},
    event::TestEvent,
    kithara,
};
use kithara_test_utils::{TestHttpServer, TestTempDir};

mod consts {
    use super::Duration;

    /// Advertised full length; the stall leaves a large permanent gap.
    pub(super) const TOTAL: usize = 1_024_000;
    /// Bytes the server delivers before going dark.
    pub(super) const HEAD: usize = 64 * 1024;
    /// Short idle timeout so each dead fetch cycles quickly.
    pub(super) const INACTIVITY: Duration = Duration::from_millis(300);
    /// Wall-clock ceiling for the terminal error. Generous against the
    /// per-cycle cost (idle timeout + one retry) so a pass is a real
    /// budget, not a lucky race.
    pub(super) const ERROR_DEADLINE: Duration = Duration::from_secs(20);
}

#[derive(Clone)]
struct StallState {
    data: Arc<Vec<u8>>,
    gets: Arc<AtomicUsize>,
    recover_at: Option<usize>,
}

fn range_start(headers: &HeaderMap) -> usize {
    headers
        .get(header::RANGE)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("bytes="))
        .and_then(|v| v.split('-').next())
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(0)
}

async fn serve_head_then_stall(State(state): State<StallState>, headers: HeaderMap) -> Response {
    let attempt = state.gets.fetch_add(1, Ordering::SeqCst);
    let total = state.data.len();
    let start = range_start(&headers).min(total);
    let head_end = consts::HEAD.clamp(start, total);
    let head = Bytes::copy_from_slice(&state.data[start..head_end]);

    let body = Body::from_stream(stream::unfold(Some(head), |chunk| async move {
        match chunk {
            Some(bytes) if !bytes.is_empty() => Some((Ok::<_, io::Error>(bytes), None)),
            _ => std::future::pending().await,
        }
    }));

    let mut builder = Response::builder()
        .header(header::ACCEPT_RANGES, "bytes")
        .header(header::CONTENT_TYPE, "audio/mpeg")
        .header(header::CONTENT_LENGTH, (total - start).to_string());
    builder = if start > 0 {
        builder.status(StatusCode::PARTIAL_CONTENT).header(
            header::CONTENT_RANGE,
            format!("bytes {start}-{}/{total}", total - 1),
        )
    } else {
        builder.status(StatusCode::OK)
    };
    let body = if state.recover_at.is_some_and(|at| attempt >= at) {
        assert_eq!(start, consts::HEAD);
        Body::from(state.data[start..].to_vec())
    } else {
        body
    };
    builder.body(body).expect("stall response")
}

#[kithara::test(tokio, multi_thread, flash(false), timeout(Heavy))]
async fn zero_progress_resume_loop_fails_terminally() {
    check_resume(None, consts::INACTIVITY, Duration::ZERO, 4).await;
}

#[kithara::test(tokio, multi_thread, flash(false), timeout(Heavy))]
async fn partial_download_resumes_after_transport_timeout() {
    check_resume(Some(2), Duration::from_millis(75), Duration::ZERO, 3).await;
}

#[kithara::test(tokio, multi_thread, flash(false), timeout(Heavy))]
async fn playback_resumes_after_a_range_exhausts_its_timeout_budget() {
    check_resume(
        Some(4),
        Duration::from_millis(50),
        Duration::from_secs(1),
        5,
    )
    .await;
}

#[kithara::test(tokio, multi_thread, flash(false), timeout(Heavy))]
async fn permanent_stall_during_playback_fails_terminally() {
    check_resume(None, Duration::from_millis(50), Duration::from_secs(1), 6).await;
}

async fn check_resume(
    recover_at: Option<usize>,
    inactivity: Duration,
    played: Duration,
    expected_gets: usize,
) {
    let data: Vec<u8> = (0..consts::TOTAL)
        .map(|i| u8::try_from(i % 256).unwrap_or(0))
        .collect();
    let gets = Arc::new(AtomicUsize::new(0));
    let app = Router::new()
        .route("/audio.mp3", get(serve_head_then_stall))
        .with_state(StallState {
            data: Arc::new(data),
            gets: Arc::clone(&gets),
            recover_at,
        });
    let server = TestHttpServer::new(app).await;
    let url = server.url("/audio.mp3");

    let temp = TestTempDir::new();
    let cancel = CancelToken::never();
    let pools = pools();
    let downloader = Downloader::new(
        DownloaderConfig::for_client(HttpClient::new(
            NetOptions::builder()
                .inactivity_timeout(inactivity)
                .retry_policy(
                    RetryPolicy::builder()
                        .max_retries(1)
                        .base_delay(Duration::from_millis(50))
                        .max_delay(Duration::from_millis(100))
                        .build(),
                )
                .build(),
            pools.clone(),
            CancelToken::never(),
        ))
        .runtime(kithara::platform::tokio::runtime::Handle::current())
        .cancel(cancel.clone())
        .build(),
    );

    // Subscribe BEFORE the stream starts so the terminal publish is not raced.
    let bus = EventBus::new(64);
    let mut rx = bus.subscribe();

    let config = FileConfig::for_src(FileSrc::Remote(url))
        .events(bus)
        .store(
            AssetStore::builder(pools.clone())
                .backend(StorageBackend::Disk {
                    root: temp.path().to_path_buf(),
                })
                .build(),
        )
        .cancel(cancel)
        .look_ahead_bytes(consts::TOTAL as u64)
        .downloader(downloader)
        .build();
    let stream = Stream::<File<TestPools>>::new(config)
        .await
        .expect("stream opens on the reachable head");

    stream.playhead_write().advance_partial(played, None);
    let recover = recover_at.is_some();
    let terminal = kithara::platform::time::timeout(consts::ERROR_DEADLINE, async {
        loop {
            match rx.recv().await.map(|env| env.event) {
                Ok(TestEvent::File(FileEvent::Error { .. })) => return !recover,
                Ok(TestEvent::File(FileEvent::CacheComplete { total_bytes })) => {
                    return recover && total_bytes == consts::TOTAL as u64;
                }
                Ok(_) => {}
                Err(_) => return false,
            }
        }
    })
    .await;

    assert!(
        matches!(terminal, Ok(true)),
        "expected gap-resume outcome (recover={recover}) within {:?} \
         (server saw {} fetches)",
        consts::ERROR_DEADLINE,
        gets.load(Ordering::SeqCst),
    );
    assert_eq!(gets.load(Ordering::SeqCst), expected_gets);
}
