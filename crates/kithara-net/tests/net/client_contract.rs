#![cfg(not(any(
    target_arch = "wasm32",
    all(feature = "client-host", not(target_os = "android"))
)))]

use std::sync::atomic::{AtomicU32, Ordering};

use axum::{Router, body::Body, http::StatusCode, response::Response, routing::get};
use bytes::Bytes;
use futures::{StreamExt, stream};
use kithara_net::{HttpClient, NetError, NetOptions, RetryPolicy, Retryability};
use kithara_platform::{
    sync::Arc,
    time::{Duration, Instant, WallInstant},
};
use kithara_test_utils::{TestHttpServer, bufpool::pools, cancel_token, kithara};

mod consts {
    use super::Duration;

    pub(super) const INACTIVITY: Duration = Duration::from_millis(100);
    pub(super) const BASE_DELAY: Duration = Duration::from_millis(200);
    pub(super) const MAX_DELAY: Duration = Duration::from_millis(400);
    pub(super) const MIN_EXHAUSTION_DELAY: Duration = Duration::from_millis(600);
    pub(super) const CANCEL_BACKOFF: Duration = Duration::from_secs(10);
    pub(super) const WALL_BUDGET: Duration = Duration::from_secs(1);
}

async fn refused_resume_server(always_refused: bool) -> (TestHttpServer, Arc<AtomicU32>) {
    let requests = Arc::new(AtomicU32::new(0));
    let seen = Arc::clone(&requests);
    let app = Router::new().route(
        "/resume",
        get(move || {
            let requests = Arc::clone(&seen);
            async move {
                let request = requests.fetch_add(1, Ordering::SeqCst);
                let response = Response::builder();
                if request == 0 {
                    response
                        .header("content-length", "6")
                        .header("content-type", "application/octet-stream")
                        .body(Body::from_stream(
                            stream::iter([Ok::<_, std::io::Error>(Bytes::from_static(b"abc"))])
                                .chain(stream::pending()),
                        ))
                        .expect("initial stalled response")
                } else if always_refused || request == 1 {
                    response
                        .status(StatusCode::SERVICE_UNAVAILABLE)
                        .body(Body::from("busy"))
                        .expect("refused resume response")
                } else if request == 2 {
                    response
                        .status(StatusCode::PARTIAL_CONTENT)
                        .header("content-range", "bytes 3-5/6")
                        .header("content-length", "3")
                        .body(Body::from("def"))
                        .expect("completed resume response")
                } else {
                    response
                        .status(StatusCode::GONE)
                        .body(Body::from("unexpected request"))
                        .expect("unexpected resume response")
                }
            }
        }),
    );
    (TestHttpServer::new(app).await, requests)
}

#[kithara::test(tokio, timeout(Duration::from_secs(2)), hang_timeout_secs(1))]
#[case::refused_once(false)]
#[case::always_refused(true)]
async fn a_refused_resume_spends_budget_and_the_body_completes(#[case] always_refused: bool) {
    let (server, requests) = refused_resume_server(always_refused).await;
    let client = HttpClient::new(
        NetOptions::builder()
            .inactivity_timeout(consts::INACTIVITY)
            .retry_policy(
                RetryPolicy::builder()
                    .max_retries(3)
                    .base_delay(consts::BASE_DELAY)
                    .max_delay(consts::MAX_DELAY)
                    .build(),
            )
            .build(),
        pools(),
        cancel_token(),
    );
    let started = Instant::now();
    let mut body = client
        .stream(server.url("/resume"), None)
        .await
        .expect("initial response opens");
    let mut delivered = Vec::new();
    let mut errors = Vec::new();
    while let Some(chunk) = body.next().await {
        match chunk {
            Ok(bytes) => delivered.extend_from_slice(&bytes),
            Err(error) => errors.push(error),
        }
    }

    if always_refused {
        assert_eq!(delivered.as_slice(), b"abc");
        assert_eq!(errors.len(), 1, "one terminal body error: {errors:?}");
        assert!(
            matches!(&errors[0], NetError::RetryExhausted { max_retries: 3, source }
                if matches!(source.as_ref(), NetError::Status { status, .. } if status.get() == 503)),
            "the resume budget wraps the last refusal: {errors:?}"
        );
        assert_eq!(errors[0].retryability(), Retryability::Fatal);
        assert_eq!(requests.load(Ordering::SeqCst), 4);
        assert!(started.elapsed() >= consts::MIN_EXHAUSTION_DELAY);
    } else {
        assert_eq!(delivered.as_slice(), b"abcdef");
        assert!(errors.is_empty(), "the body recovers: {errors:?}");
        assert_eq!(requests.load(Ordering::SeqCst), 3);
    }
}

#[kithara::test(tokio, timeout(Duration::from_secs(2)), hang_timeout_secs(1))]
async fn cancelling_during_a_refused_resume_backoff_ends_the_body() {
    let wall = WallInstant::now();
    let started = Instant::now();
    let cancel = cancel_token();
    let (client, requests, refused_body) = super::supplied_transport::client_with_options(
        NetOptions::builder()
            .inactivity_timeout(consts::INACTIVITY)
            .retry_policy(
                RetryPolicy::builder()
                    .max_retries(3)
                    .base_delay(consts::CANCEL_BACKOFF)
                    .max_delay(consts::CANCEL_BACKOFF)
                    .build(),
            )
            .build(),
        cancel.clone(),
    );
    let mut body = client
        .stream(
            url::Url::parse("http://fixture.invalid/resume-refused").expect("fixture URL"),
            None,
        )
        .await
        .expect("initial response opens");
    assert_eq!(
        body.next()
            .await
            .expect("initial body chunk")
            .expect("initial body bytes")
            .as_ref(),
        b"abc"
    );
    let cancel_after_eof = async {
        refused_body.await.expect("the refused body reached EOF");
        cancel.cancel();
    };
    // Cancellation follows the EOF poll, so it cannot hide a raw refusal.
    let (next, ()) = kithara_platform::tokio::join!(biased; body.next(), cancel_after_eof);
    assert!(
        matches!(next, Some(Err(NetError::Cancelled))),
        "got {next:?}"
    );
    assert_eq!(requests.load(Ordering::SeqCst), 2);
    assert!(body.next().await.is_none());
    assert!(started.elapsed() < consts::CANCEL_BACKOFF);
    assert!(wall.elapsed() < consts::WALL_BUDGET);
}
