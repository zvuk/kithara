#![cfg(not(any(
    target_arch = "wasm32",
    all(feature = "client-host", not(target_os = "android"))
)))]

use std::sync::atomic::{AtomicU32, Ordering};

use axum::{
    Router,
    body::Body,
    http::{
        HeaderMap, StatusCode,
        header::{CONTENT_ENCODING, RANGE},
    },
    response::Response as AxumResponse,
    routing::{any, get},
};
use bytes::Bytes;
use futures::{StreamExt, stream};
use kithara_net::{
    Compression, Headers, HttpClient, NetError, NetOptions, RangeSpec, RetryPolicy, Retryability,
};
use kithara_platform::{
    sync::{Arc, Mutex, Notify},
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
    pub(super) const FAST_BASE_DELAY: Duration = Duration::from_millis(1);
    pub(super) const FAST_MAX_DELAY: Duration = Duration::from_millis(10);
    pub(super) const BROTLI_PLAYLIST: &[u8] = &[
        0x0f, 0x16, 0x80, 0x23, 0x45, 0x58, 0x54, 0x4d, 0x33, 0x55, 0x0a, 0x23, 0x45, 0x58, 0x54,
        0x2d, 0x58, 0x2d, 0x53, 0x54, 0x52, 0x45, 0x41, 0x4d, 0x2d, 0x49, 0x4e, 0x46, 0x3a, 0x42,
        0x41, 0x4e, 0x44, 0x57, 0x49, 0x44, 0x54, 0x48, 0x3d, 0x31, 0x0a, 0x61, 0x2e, 0x6d, 0x33,
        0x75, 0x38, 0x0a, 0x03,
    ];
}

fn fast_policy(max_retries: u32) -> RetryPolicy {
    RetryPolicy::builder()
        .max_retries(max_retries)
        .base_delay(consts::FAST_BASE_DELAY)
        .max_delay(consts::FAST_MAX_DELAY)
        .build()
}

fn stall_options_with_retries(max_retries: u32) -> NetOptions {
    NetOptions::builder()
        .inactivity_timeout(consts::INACTIVITY)
        .retry_policy(fast_policy(max_retries))
        .build()
}

#[kithara::test(tokio, timeout(Long))]
#[case::no_content_range(None, Some("4"), Some("content-range"))]
#[case::no_content_length(Some("bytes 0-3/8"), None, None)]
async fn partial_range_answers_require_content_range_but_not_content_length(
    #[case] content_range: Option<&'static str>,
    #[case] content_length: Option<&'static str>,
    #[case] fragment: Option<&str>,
) {
    let app = Router::new().route(
        "/range",
        get(move || async move {
            let mut response = AxumResponse::builder().status(StatusCode::PARTIAL_CONTENT);
            if let Some(value) = content_range {
                response = response.header("content-range", value);
            }
            if let Some(value) = content_length {
                response = response.header("content-length", value);
            }
            response
                .body(Body::from_stream(stream::iter([Ok::<_, std::io::Error>(
                    Bytes::from_static(b"part"),
                )])))
                .expect("partial response")
        }),
    );
    let server = TestHttpServer::new(app).await;
    let client = HttpClient::new(NetOptions::default(), pools(), cancel_token());
    let response = client
        .get_range(server.url("/range"), RangeSpec::new(0, Some(3)), None)
        .await;
    if let Some(fragment) = fragment {
        assert!(matches!(response, Err(NetError::Decode(detail)) if detail.contains(fragment)));
    } else {
        let mut body = response.expect("Content-Range identifies a chunked body");
        let mut bytes = Vec::new();
        while let Some(chunk) = body.next().await {
            bytes.extend_from_slice(&chunk.expect("range completes without a resume"));
        }
        assert_eq!(bytes, b"part");
    }
}

#[kithara::test(tokio, timeout(Long))]
#[case::other_interval("bytes 0-2/6", b"abc", "bytes=3-", "bytes 0-2/6")]
#[case::other_total("bytes 3-5/9", b"def", "total from 6 to 9", "total from 6 to 9")]
async fn a_resume_answered_for_another_representation_fails(
    #[case] content_range: &'static str,
    #[case] resumed: &'static [u8],
    #[case] first_fragment: &str,
    #[case] second_fragment: &str,
) {
    let requests = Arc::new(AtomicU32::new(0));
    let seen = Arc::clone(&requests);
    let received = Arc::new(Notify::default());
    let interrupt = Arc::clone(&received);
    let app = Router::new().route(
        "/resume",
        get(move |headers: HeaderMap| {
            let seen = Arc::clone(&seen);
            let interrupt = Arc::clone(&interrupt);
            async move {
                if seen.fetch_add(1, Ordering::SeqCst) == 0 {
                    // Slow headers must not add a request before the body resumes.
                    kithara_platform::time::sleep(consts::INACTIVITY * 2).await;
                }
                if headers.contains_key("range") {
                    AxumResponse::builder()
                        .status(StatusCode::PARTIAL_CONTENT)
                        .header("content-length", "3")
                        .header("content-range", content_range)
                        .body(Body::from(resumed))
                        .expect("resumed response")
                } else {
                    AxumResponse::builder()
                        .header("content-length", "6")
                        .header("content-type", "application/octet-stream")
                        .body(Body::from_stream(
                            stream::iter([Ok::<_, std::io::Error>(Bytes::from_static(b"abc"))])
                                .chain(stream::once(async move {
                                    // Flush the prefix before the server closes the body.
                                    interrupt.notified().await;
                                    Err(std::io::Error::other("initial body interrupted"))
                                })),
                        ))
                        .expect("interrupted response")
                }
            }
        }),
    );
    let server = TestHttpServer::new(app).await;
    let options = NetOptions::builder().retry_policy(fast_policy(1)).build();
    let client = HttpClient::new(options, pools(), cancel_token());
    let mut body = client
        .stream(server.url("/resume"), None)
        .await
        .expect("initial stream");
    let mut prefix = Vec::new();
    let error = loop {
        match body.next().await {
            Some(Ok(chunk)) => {
                prefix.extend_from_slice(&chunk);
                if prefix.len() == 3 {
                    received.notify_one();
                }
            }
            Some(Err(error)) => break error,
            None => panic!("an invalid resumed representation must terminate the stream"),
        }
    };
    assert_eq!(prefix, b"abc");
    assert!(
        matches!(error, NetError::Decode(detail) if detail.contains(first_fragment) && detail.contains(second_fragment))
    );
    assert_eq!(requests.load(Ordering::SeqCst), 2);
}

#[kithara::test(tokio, timeout(Long))]
async fn head_reports_the_representation_length_from_a_partial_answer() {
    let app = Router::new().route(
        "/probe",
        any(|| async {
            AxumResponse::builder()
                .status(StatusCode::PARTIAL_CONTENT)
                .header("content-range", "bytes 0-0/1234")
                .body(Body::from_stream(stream::iter(Vec::<
                    Result<Bytes, std::io::Error>,
                >::new())))
                .expect("partial HEAD response")
        }),
    );
    let server = TestHttpServer::new(app).await;
    let client = HttpClient::new(NetOptions::default(), pools(), cancel_token());
    let headers = client
        .head(server.url("/probe"), None)
        .await
        .expect("HEAD accepts a partial answer");
    assert_eq!(headers.get("content-length"), Some("1234"));
}

#[kithara::test(tokio, timeout(Long))]
#[case::server_honours_range(false)]
#[case::server_ignores_range(true)]
async fn a_stalled_range_resumes_the_callers_request_from_the_consumed_offset(
    #[case] ignores: bool,
) {
    const RESOURCE: [u8; 32] = [
        0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24,
        25, 26, 27, 28, 29, 30, 31,
    ];
    let requests = Arc::new(AtomicU32::new(0));
    let seen = Arc::clone(&requests);
    let app = Router::new().route(
        "/resume",
        get(move |headers: HeaderMap| {
            let request = seen.fetch_add(1, Ordering::SeqCst);
            async move {
                if request == 0 {
                    AxumResponse::builder()
                        .status(StatusCode::PARTIAL_CONTENT)
                        .header("content-range", "bytes 10-19/32")
                        .header("content-length", "10")
                        .header("content-type", "application/octet-stream")
                        .body(Body::from_stream(
                            stream::iter([Ok::<_, std::io::Error>(Bytes::copy_from_slice(
                                &RESOURCE[10..14],
                            ))])
                            .chain(stream::pending()),
                        ))
                        .expect("stalled range")
                } else if headers.get("authorization").and_then(|v| v.to_str().ok())
                    != Some("Bearer resume-token")
                    || headers.get("accept-encoding").and_then(|v| v.to_str().ok())
                        != Some("identity")
                {
                    AxumResponse::builder()
                        .status(StatusCode::BAD_REQUEST)
                        .body(Body::empty())
                        .expect("missing caller headers")
                } else if ignores {
                    AxumResponse::new(Body::from(Bytes::from_static(&RESOURCE)))
                } else {
                    let range = headers
                        .get("range")
                        .expect("resume range")
                        .to_str()
                        .expect("ASCII range");
                    let (start, end) = range
                        .strip_prefix("bytes=")
                        .expect("byte range")
                        .split_once('-')
                        .expect("bounded range");
                    let start = start.parse::<usize>().expect("range start");
                    let end = end.parse::<usize>().expect("range end");
                    AxumResponse::builder()
                        .status(StatusCode::PARTIAL_CONTENT)
                        .header("content-range", format!("bytes {start}-{end}/32"))
                        .header("content-length", end - start + 1)
                        .body(Body::from(Bytes::copy_from_slice(&RESOURCE[start..=end])))
                        .expect("resumed range")
                }
            }
        }),
    );
    let server = TestHttpServer::new(app).await;
    let client = HttpClient::new(stall_options_with_retries(2), pools(), cancel_token());
    let mut headers = Headers::default();
    headers.insert("authorization", "Bearer resume-token");
    let mut body = client
        .get_range(
            server.url("/resume"),
            RangeSpec::new(10, Some(19)),
            Some(headers),
        )
        .await
        .expect("initial range");
    let mut bytes = Vec::new();
    while let Some(chunk) = body.next().await {
        bytes.extend_from_slice(&chunk.expect("resumed chunk"));
    }
    assert_eq!(bytes, RESOURCE[10..20]);
    assert_eq!(requests.load(Ordering::SeqCst), 2);
}

#[kithara::test(tokio, timeout(Long))]
async fn cancelling_the_client_ends_every_wait_on_a_derived_handle() {
    let app = Router::new()
        .route(
            "/held",
            get(|| async {
                AxumResponse::builder()
                    .header("content-length", "6")
                    .header("content-type", "application/octet-stream")
                    .body(Body::from_stream(
                        stream::iter([Ok::<_, std::io::Error>(Bytes::from_static(b"abc"))])
                            .chain(stream::pending()),
                    ))
                    .expect("held body")
            }),
        )
        .route("/busy", get(|| async { StatusCode::SERVICE_UNAVAILABLE }));
    let server = TestHttpServer::new(app).await;
    let cancel = cancel_token();
    let options = NetOptions::builder()
        .inactivity_timeout(Duration::from_secs(5))
        .retry_policy(fast_policy(0))
        .build();
    let client = HttpClient::new(options, pools(), cancel.clone());
    let derived = client.with_retry_policy(
        RetryPolicy::builder()
            .max_retries(3)
            .base_delay(consts::CANCEL_BACKOFF)
            .max_delay(consts::CANCEL_BACKOFF)
            .build(),
    );
    let mut body = derived
        .stream(server.url("/held"), None)
        .await
        .expect("held response");
    assert_eq!(
        body.next()
            .await
            .expect("first chunk")
            .expect("first bytes")
            .as_ref(),
        b"abc"
    );
    cancel.cancel();
    assert!(matches!(body.next().await, Some(Err(NetError::Cancelled))));
    assert!(matches!(
        derived.get_bytes(server.url("/busy"), None).await,
        Err(NetError::Cancelled)
    ));
}

#[cfg(not(feature = "client-host"))]
#[kithara::test(tokio, timeout(Long))]
async fn connection_count_reports_connections_opened_by_any_handle() {
    let server = TestHttpServer::new(Router::new().route("/ok", get(|| async { "ok" }))).await;
    let client = HttpClient::new(NetOptions::default(), pools(), cancel_token());
    let derived = client.with_retry_policy(fast_policy(0));
    assert_eq!(
        derived
            .get_bytes(server.url("/ok"), None)
            .await
            .expect("body"),
        b"ok".as_slice()
    );
    kithara_test_utils::wait_until(consts::WALL_BUDGET, "connection counted", || {
        client.connection_count() >= 1
    })
    .await
    .expect("the shared transport reports its connection");
    assert_eq!(derived.connection_count(), client.connection_count());
}

#[kithara::test(tokio, timeout(Long))]
#[case::establish(2, 0, "/echo", 1, 3)]
#[case::resume(0, 1, "/stall", 2, 1)]
async fn a_retry_policy_handle_leaves_the_original_policy(
    #[case] base_budget: u32,
    #[case] derived_budget: u32,
    #[case] path: &str,
    #[case] derived_requests: u32,
    #[case] base_requests: u32,
) {
    let resume = path == "/stall";
    let requests = Arc::new(AtomicU32::new(0));
    let seen = Arc::clone(&requests);
    let router = Router::new().route(
        path,
        any(move |headers: HeaderMap| {
            seen.fetch_add(1, Ordering::SeqCst);
            async move {
                if !resume {
                    AxumResponse::builder()
                        .status(StatusCode::SERVICE_UNAVAILABLE)
                        .body(Body::from("busy"))
                        .expect("refusal")
                } else if headers.get("range").and_then(|v| v.to_str().ok()) == Some("bytes=3-") {
                    AxumResponse::builder()
                        .status(StatusCode::PARTIAL_CONTENT)
                        .header("content-range", "bytes 3-5/6")
                        .header("content-length", "3")
                        .body(Body::from("def"))
                        .expect("resumed body")
                } else {
                    AxumResponse::builder()
                        .header("content-length", "6")
                        .header("content-type", "application/octet-stream")
                        .body(Body::from_stream(
                            stream::iter([Ok::<_, std::io::Error>(Bytes::from_static(b"abc"))])
                                .chain(stream::pending()),
                        ))
                        .expect("stalled body")
                }
            }
        }),
    );
    let server = TestHttpServer::new(router).await;
    let client = HttpClient::new(
        stall_options_with_retries(base_budget),
        pools(),
        cancel_token(),
    );
    let derived = client.with_retry_policy(fast_policy(derived_budget));
    if resume {
        let mut body = derived
            .stream(server.url(path), None)
            .await
            .expect("derived stream");
        let mut bytes = Vec::new();
        while let Some(chunk) = body.next().await {
            bytes.extend_from_slice(&chunk.expect("derived resumes"));
        }
        assert_eq!(bytes, b"abcdef");
    } else {
        let _ = derived
            .post_bytes(server.url(path), Bytes::new(), None)
            .await;
    }
    assert_eq!(
        requests.load(Ordering::SeqCst),
        derived_requests,
        "derived requests"
    );
    if resume {
        let mut body = client
            .stream(server.url(path), None)
            .await
            .expect("base stream");
        assert_eq!(
            body.next()
                .await
                .expect("base chunk")
                .expect("base bytes")
                .as_ref(),
            b"abc"
        );
        assert!(matches!(
            body.next().await,
            Some(Err(NetError::RetryExhausted { max_retries: 0, .. }))
        ));
    } else {
        let _ = client
            .post_bytes(server.url(path), Bytes::new(), None)
            .await;
    }
    assert_eq!(
        requests.load(Ordering::SeqCst),
        derived_requests + base_requests,
        "base requests"
    );
}

/// Serves the initial stalled response to every establish (no `Range` header).
/// Answers resumes in order: first refused, second completes, later ones
/// unexpected. Counting resumes instead of raw requests preserves that order
/// when `RetryNet` retries a transient establish failure within
/// `inactivity_timeout`.
async fn refused_resume_server(always_refused: bool) -> (TestHttpServer, Arc<AtomicU32>) {
    let resumes = Arc::new(AtomicU32::new(0));
    let seen = Arc::clone(&resumes);
    let app = Router::new().route(
        "/resume",
        get(move |headers: HeaderMap| {
            let resumes = Arc::clone(&seen);
            async move {
                let response = AxumResponse::builder();
                if !headers.contains_key(RANGE) {
                    return response
                        .header("content-length", "6")
                        .header("content-type", "application/octet-stream")
                        .body(Body::from_stream(
                            stream::iter([Ok::<_, std::io::Error>(Bytes::from_static(b"abc"))])
                                .chain(stream::pending()),
                        ))
                        .expect("initial stalled response");
                }
                let resume = resumes.fetch_add(1, Ordering::SeqCst);
                if always_refused || resume == 0 {
                    response
                        .status(StatusCode::SERVICE_UNAVAILABLE)
                        .body(Body::from("busy"))
                        .expect("refused resume response")
                } else if resume == 1 {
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
    (TestHttpServer::new(app).await, resumes)
}

#[kithara::test(tokio, timeout(Long), hang_timeout_secs(1))]
#[case::refused_once(false)]
#[case::always_refused(true)]
async fn a_refused_resume_spends_budget_and_the_body_completes(#[case] always_refused: bool) {
    let (server, resumes) = refused_resume_server(always_refused).await;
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
        assert_eq!(
            resumes.load(Ordering::SeqCst),
            3,
            "the resume budget is spent"
        );
        assert!(started.elapsed() >= consts::MIN_EXHAUSTION_DELAY);
    } else {
        assert_eq!(delivered.as_slice(), b"abcdef");
        assert!(errors.is_empty(), "the body recovers: {errors:?}");
        assert_eq!(
            resumes.load(Ordering::SeqCst),
            2,
            "one refused resume, one completed"
        );
    }
}

#[kithara::test(tokio, timeout(Long), hang_timeout_secs(1))]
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

#[cfg(not(feature = "client-host"))]
#[kithara::test(tokio, timeout(Long))]
async fn content_coding_policy_is_authoritative_per_request() {
    const PLAYLIST: &[u8] = b"#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1\na.m3u8\n";

    const GZIP_PLAYLIST: &[u8] = &[
        0x1f, 0x8b, 0x08, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x03, 0x53, 0x76, 0x8d, 0x08, 0xf1,
        0x35, 0x0e, 0xe5, 0x52, 0x06, 0xd2, 0xba, 0x11, 0xba, 0xc1, 0x21, 0x41, 0xae, 0x8e, 0xbe,
        0xba, 0x9e, 0x7e, 0x6e, 0x56, 0x4e, 0x8e, 0x7e, 0x2e, 0xe1, 0x9e, 0x2e, 0x21, 0x1e, 0xb6,
        0x86, 0x5c, 0x89, 0x7a, 0xb9, 0xc6, 0xa5, 0x16, 0x5c, 0x00, 0xf1, 0x51, 0x3e, 0xd3, 0x2d,
        0x00, 0x00, 0x00,
    ];

    let seen = Arc::new(Mutex::new(Vec::new()));
    let handler_seen = Arc::clone(&seen);
    let app = Router::new().route(
        "/master.m3u8",
        any(move |headers: HeaderMap| {
            let seen = Arc::clone(&handler_seen);
            async move {
                let accept_encoding = headers
                    .get("accept-encoding")
                    .and_then(|value| value.to_str().ok())
                    .unwrap_or_default()
                    .to_string();
                seen.lock().push(accept_encoding.clone());
                if accept_encoding
                    .split(',')
                    .any(|coding| coding.trim() == "br")
                {
                    AxumResponse::builder()
                        .header(CONTENT_ENCODING, "br")
                        .body(Body::from(consts::BROTLI_PLAYLIST))
                        .expect("brotli response")
                } else if accept_encoding
                    .split(',')
                    .any(|coding| coding.trim() == "gzip")
                {
                    AxumResponse::builder()
                        .header(CONTENT_ENCODING, "gzip")
                        .body(Body::from(GZIP_PLAYLIST))
                        .expect("gzip response")
                } else {
                    AxumResponse::new(Body::from(PLAYLIST))
                }
            }
        }),
    );
    let server = TestHttpServer::new(app).await;
    let url = server.url("/master.m3u8");
    let options = NetOptions::builder()
        .compression(Compression::GZIP | Compression::DEFLATE)
        .build();
    let client = HttpClient::new(options, pools(), cancel_token());

    let mut caller_headers = Headers::default();
    caller_headers.insert("AcCePt-EnCoDiNg", "br");
    let bytes = client
        .get_bytes(url.clone(), Some(caller_headers.clone()))
        .await
        .expect("atomic response");
    assert_eq!(bytes, PLAYLIST);

    let mut body = client
        .stream(url.clone(), Some(caller_headers.clone()))
        .await
        .expect("stream response");
    let mut bytes = Vec::new();
    while let Some(chunk) = body.next().await {
        bytes.extend_from_slice(&chunk.expect("body chunk"));
    }
    assert_eq!(bytes, PLAYLIST);

    let _range = client
        .get_range(
            url.clone(),
            RangeSpec::new(0, Some(3)),
            Some(caller_headers.clone()),
        )
        .await
        .expect("range response");
    client
        .head(url.clone(), Some(caller_headers.clone()))
        .await
        .expect("head response");
    let posted = client
        .post_bytes(url, Bytes::from_static(b"request"), Some(caller_headers))
        .await
        .expect("post response");
    assert_eq!(posted, PLAYLIST);

    assert_eq!(
        seen.lock().as_slice(),
        [
            "gzip, deflate",
            "identity",
            "identity",
            "identity",
            "gzip, deflate"
        ]
    );
}

#[kithara::test(tokio, timeout(Long))]
#[case::malformed_body(b"encoded")]
#[case::valid_body(consts::BROTLI_PLAYLIST)]
async fn rejects_an_undecoded_content_encoding(#[case] encoded: &'static [u8]) {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&requests);
    let app = Router::new().route(
        "/encoded",
        get(move |headers: HeaderMap| {
            seen.lock().push(headers);
            async move {
                AxumResponse::builder()
                    .header(CONTENT_ENCODING, "br")
                    .body(Body::from(Bytes::from_static(encoded)))
                    .expect("encoded response")
            }
        }),
    );
    let server = TestHttpServer::new(app).await;
    let url = server.url("/encoded");
    let options = NetOptions::builder()
        .compression(Compression::GZIP | Compression::DEFLATE)
        .build();
    let client = HttpClient::new(options, pools(), cancel_token());

    let Err(error) = client.stream(url, None).await else {
        panic!("encoded bytes must not reach a byte-addressed stream");
    };

    assert!(
        matches!(&error, NetError::Decode(detail) if detail.contains("content-encoding")),
        "undecoded content-encoding returned {error:?}; requests: {:?}",
        requests.lock().as_slice()
    );
    assert_eq!(requests.lock().len(), 1, "decoding failures are terminal");
}

#[kithara::test(tokio, timeout(Long))]
async fn ignored_range_resume_continues_after_discovering_total() {
    let requests = Arc::new(AtomicU32::new(0));
    let seen = Arc::clone(&requests);
    let app = Router::new().route(
        "/resume",
        get(move |headers: HeaderMap| {
            let attempt = seen.fetch_add(1, Ordering::SeqCst);
            async move {
                match (attempt, headers.get("range").and_then(|v| v.to_str().ok())) {
                    (0, Some("bytes=0-1")) => {
                        let body =
                            stream::iter([Ok::<_, std::io::Error>(Bytes::from_static(b"abc"))])
                                .chain(stream::pending());
                        AxumResponse::builder()
                            .header("content-type", "application/octet-stream")
                            .body(Body::from_stream(body))
                            .expect("stalled chunked response")
                    }
                    (1, Some("bytes=3-")) => AxumResponse::builder()
                        .status(StatusCode::PARTIAL_CONTENT)
                        .header("content-length", "2")
                        .header("content-range", "bytes 3-4/6")
                        .body(Body::from(Bytes::from_static(b"de")))
                        .expect("first capped response"),
                    (2, Some("bytes=5-")) => AxumResponse::builder()
                        .status(StatusCode::PARTIAL_CONTENT)
                        .header("content-length", "1")
                        .header("content-range", "bytes 5-5/6")
                        .body(Body::from(Bytes::from_static(b"f")))
                        .expect("final capped response"),
                    _ => AxumResponse::builder()
                        .status(StatusCode::BAD_REQUEST)
                        .body(Body::from(format!(
                            "unexpected request {attempt}, range {:?}, accept-encoding {:?}, headers {headers:?}",
                            headers.get("range"),
                            headers.get("accept-encoding")
                        )))
                        .expect("unexpected range"),
                }
            }
        }),
    );
    let server = TestHttpServer::new(app).await;
    let url = server.url("/resume");
    let client = HttpClient::new(stall_options_with_retries(2), pools(), cancel_token());
    let mut body = client
        .get_range(url, RangeSpec::new(0, Some(1)), None)
        .await
        .expect("initial stream");
    let mut bytes = Vec::new();
    while let Some(chunk) = body.next().await {
        bytes.extend_from_slice(&chunk.expect("resumed chunk"));
    }

    assert_eq!(bytes, b"abcdef");
    assert_eq!(requests.load(Ordering::SeqCst), 3);
}
