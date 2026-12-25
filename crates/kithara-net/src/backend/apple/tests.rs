mod kithara {
    pub(crate) use kithara_test_macros::test;
}

use std::{
    io,
    sync::atomic::{AtomicUsize, Ordering},
};

use axum::{
    Router,
    body::Body,
    handler::Handler,
    http::{HeaderMap, StatusCode, response::Builder},
    response::Response,
    routing::any,
};
use bytes::Bytes;
use futures::{StreamExt, stream};
use kithara_platform::{
    CancelToken,
    sync::{Arc, Mutex},
    time::Duration,
    tokio::task::spawn,
};
use kithara_test_utils::TestHttpServer;

use crate::{
    HttpClient,
    error::NetError,
    test_pools::pools,
    types::{Compression, NetOptions, RangeSpec, RetryPolicy},
};

const PROBE: &str = "/probe";
const PLAYLIST: &[u8] = b"#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1\na.m3u8\n";
const GZIP_PLAYLIST: &[u8] = &[
    0x1f, 0x8b, 0x08, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x03, 0x53, 0x76, 0x8d, 0x08, 0xf1, 0x35,
    0x0e, 0xe5, 0x52, 0x06, 0xd2, 0xba, 0x11, 0xba, 0xc1, 0x21, 0x41, 0xae, 0x8e, 0xbe, 0xba, 0x9e,
    0x7e, 0x6e, 0x56, 0x4e, 0x8e, 0x7e, 0x2e, 0xe1, 0x9e, 0x2e, 0x21, 0x1e, 0xb6, 0x86, 0x5c, 0x89,
    0x7a, 0xb9, 0xc6, 0xa5, 0x16, 0x5c, 0x00, 0xf1, 0x51, 0x3e, 0xd3, 0x2d, 0x00, 0x00, 0x00,
];

/// Serves `handler` for every method on [`PROBE`].
async fn serve<H, T>(handler: H) -> TestHttpServer
where
    H: Handler<T, ()>,
    T: 'static,
{
    TestHttpServer::new(Router::new().route(PROBE, any(handler))).await
}

fn respond(status: StatusCode, headers: &[(&str, &str)], body: impl Into<Body>) -> Response {
    headers
        .iter()
        .fold(
            Response::builder()
                .status(status)
                .header("Content-Type", "application/octet-stream"),
            |builder, (key, value)| builder.header(*key, *value),
        )
        .body(body.into())
        .expect("test response")
}

/// A body of unknown length: chunked on a GET, and on a HEAD a response that
/// carries no `Content-Length` at all.
fn unsized_body(chunks: &'static [&'static [u8]]) -> Body {
    Body::from_stream(stream::iter(
        chunks
            .iter()
            .map(|chunk| Ok::<_, io::Error>(Bytes::from_static(chunk))),
    ))
}

/// Sends `sent`, holds the connection for `linger`, then drops it mid-body.
fn truncated(head: Builder, sent: Bytes, linger: Duration) -> Response {
    let dropped = stream::once(async move {
        kithara_platform::time::sleep(linger).await;
        Err::<Bytes, _>(io::Error::other("connection dropped mid-body"))
    });
    head.header("Content-Type", "application/octet-stream")
        .body(Body::from_stream(stream::iter([Ok(sent)]).chain(dropped)))
        .expect("truncated response")
}

/// Never sends response headers.
async fn stalled_head() -> Response {
    futures::future::pending().await
}

fn retry_options(max_retries: u32) -> NetOptions {
    NetOptions::builder()
        .retry_policy(RetryPolicy {
            max_retries,
            base_delay: Duration::from_millis(1),
            max_delay: Duration::from_millis(10),
        })
        .build()
}

fn stream_options(inactivity_ms: u64) -> NetOptions {
    NetOptions::builder()
        .retry_policy(RetryPolicy {
            max_retries: 0,
            base_delay: Duration::from_millis(1),
            max_delay: Duration::from_millis(10),
        })
        .inactivity_timeout(Duration::from_millis(inactivity_ms))
        .build()
}

fn range_start(headers: &HeaderMap) -> Option<usize> {
    request_header(headers, "range")
        .and_then(|range| range.strip_prefix("bytes="))
        .and_then(|range| range.split_once('-').map(|(start, _)| start))
        .and_then(|start| start.parse().ok())
}

fn request_header<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name).and_then(|value| value.to_str().ok())
}

async fn collect(mut stream: crate::ByteStream) -> Result<Bytes, NetError> {
    let mut out = Vec::new();
    while let Some(chunk) = stream.next().await {
        out.extend_from_slice(chunk?.as_ref());
    }
    Ok(Bytes::from(out))
}

#[kithara::test(platform = apple, tokio, timeout(Long))]
async fn apple_whole_body_preserves_configured_auto_decode() {
    let server = serve(|headers: HeaderMap| async move {
        assert_eq!(request_header(&headers, "accept-encoding"), Some("gzip"));
        respond(
            StatusCode::OK,
            &[("Content-Encoding", "gzip")],
            GZIP_PLAYLIST,
        )
    })
    .await;
    let url = server.url(PROBE);
    let options = NetOptions::builder().compression(Compression::GZIP).build();
    let client = HttpClient::new(options, pools(), CancelToken::never());

    let body = client
        .get_bytes(url, None)
        .await
        .expect("Foundation auto-decodes configured gzip");

    assert_eq!(&body[..], PLAYLIST);
}

#[kithara::test(platform = apple, tokio, timeout(Long))]
async fn apple_open_ended_stream_delivers_chunks() {
    let server =
        serve(|| async { respond(StatusCode::OK, &[], unsized_body(&[b"abc", b"def"])) }).await;

    let client = HttpClient::new(retry_options(0), pools(), CancelToken::never());
    let stream = client
        .stream(server.url(PROBE), None)
        .await
        .expect("stream");

    assert_eq!(&collect(stream).await.expect("body")[..], b"abcdef");
}

#[kithara::test(platform = apple, tokio, timeout(Long))]
async fn apple_short_body_yields_before_premature_eof_under_flash() {
    const BODY_LEN: usize = 2 * 1024 * 1024;
    const FIRST_WRITE_LEN: usize = 1024 * 1024;

    let body = Bytes::from(
        (0..BODY_LEN)
            .map(|i| u8::try_from(i % 251).expect("modulo value fits in u8"))
            .collect::<Vec<_>>(),
    );
    let resume_offset = Arc::new(AtomicUsize::new(usize::MAX));
    let accept_encodings = Arc::new(Mutex::new(Vec::new()));
    let served_body = body.clone();
    let seen_resume = Arc::clone(&resume_offset);
    let seen_accept_encodings = Arc::clone(&accept_encodings);
    let server = serve(move |headers: HeaderMap| {
        let body = served_body.clone();
        let resume_offset = Arc::clone(&seen_resume);
        let accept_encodings = Arc::clone(&seen_accept_encodings);
        async move {
            accept_encodings.lock().push(
                request_header(&headers, "accept-encoding")
                    .unwrap_or_default()
                    .to_string(),
            );
            range_start(&headers).map_or_else(
                || {
                    truncated(
                        Response::builder()
                            .header("Content-Length", body.len())
                            .header("Accept-Ranges", "bytes"),
                        body.slice(..FIRST_WRITE_LEN),
                        Duration::from_millis(20),
                    )
                },
                |offset| {
                    resume_offset.store(offset, Ordering::SeqCst);
                    let content_range =
                        format!("bytes {}-{}/{}", offset, body.len() - 1, body.len());
                    respond(
                        StatusCode::PARTIAL_CONTENT,
                        &[("Content-Range", &content_range)],
                        body.slice(offset.min(body.len())..),
                    )
                },
            )
        }
    })
    .await;

    let client = HttpClient::new(retry_options(1), pools(), CancelToken::never());
    let stream = client
        .stream(server.url(PROBE), None)
        .await
        .expect("stream");
    let body_out = collect(stream).await.expect("body");

    let actual_resume = resume_offset.load(Ordering::SeqCst);
    assert!(
        (1..BODY_LEN).contains(&actual_resume),
        "resume must start after delivered partial bytes, got {actual_resume}"
    );
    assert_eq!(&body_out[..], &body[..]);
    let accept_encodings = accept_encodings.lock().clone();
    assert!(
        accept_encodings.len() >= 2,
        "stream must include its initial request and at least one resume"
    );
    assert!(
        accept_encodings.iter().all(|value| value == "identity"),
        "every initial and resumed stream request must use identity: {:?}",
        &*accept_encodings
    );
}

#[kithara::test(platform = apple, tokio, timeout(Long))]
async fn apple_stream_head_stall_times_out() {
    let server = serve(stalled_head).await;
    let url = server.url(PROBE);

    let client = HttpClient::new(stream_options(300), pools(), CancelToken::never());
    let result = client.stream(url, None).await;

    match result {
        Err(error) => assert!(matches!(error, NetError::Timeout)),
        Ok(_) => panic!("head stall must time out before stream opens"),
    }
}

#[kithara::test(platform = apple, tokio, timeout(Long))]
async fn apple_stream_observes_cancellation() {
    let server = serve(stalled_head).await;
    let url = server.url(PROBE);

    let cancel = CancelToken::root();
    let client = HttpClient::new(stream_options(5000), pools(), cancel.clone());
    let cancel_task = cancel.clone();
    drop(spawn(async move {
        kithara_platform::time::sleep(Duration::from_millis(50)).await;
        cancel_task.cancel();
    }));
    let result = client.stream(url, None).await;

    match result {
        Err(error) => assert!(matches!(error, NetError::Cancelled)),
        Ok(_) => panic!("head wait must observe cancellation"),
    }
}

#[kithara::test(platform = apple, tokio, timeout(Long))]
async fn apple_timeout_retry_rotates_shared_session() {
    let calls = Arc::new(AtomicUsize::new(0));
    let seen = Arc::clone(&calls);
    let server = serve(move || {
        let call = seen.fetch_add(1, Ordering::SeqCst);
        async move {
            if call == 0 {
                return stalled_head().await;
            }
            respond(
                StatusCode::PARTIAL_CONTENT,
                &[("Content-Range", "bytes 0-3/8"), ("Content-Length", "4")],
                Bytes::from_static(b"abcd"),
            )
        }
    })
    .await;
    let options = NetOptions::builder()
        .inactivity_timeout(Duration::from_millis(150))
        .retry_policy(RetryPolicy {
            max_retries: 1,
            base_delay: Duration::from_millis(1),
            max_delay: Duration::from_millis(10),
        })
        .build();
    let before = super::session::current_session_ptr(&options);
    let client = HttpClient::new(options.clone(), pools(), CancelToken::never());
    let stream = client
        .get_range(server.url(PROBE), RangeSpec::new(0, Some(3)), None)
        .await
        .expect("range request recovers on fresh session");
    assert_eq!(&collect(stream).await.expect("body")[..], b"abcd");

    let after_retry = super::session::current_session_ptr(&options);
    assert_ne!(after_retry, before, "stalled session must be replaced");

    let next = client
        .with_retry_policy(RetryPolicy::builder().max_retries(0).build())
        .get_range(server.url(PROBE), RangeSpec::new(0, Some(3)), None)
        .await
        .expect("subsequent request uses rotated session");
    assert_eq!(&collect(next).await.expect("next body")[..], b"abcd");
    assert_eq!(super::session::current_session_ptr(&options), after_retry);
}

#[kithara::test(platform = apple, tokio, timeout(Long))]
async fn apple_stream_retry_rotates_shared_session() {
    let calls = Arc::new(AtomicUsize::new(0));
    let seen = Arc::clone(&calls);
    let server = serve(move || {
        let call = seen.fetch_add(1, Ordering::SeqCst);
        async move {
            if call == 0 {
                return stalled_head().await;
            }
            respond(StatusCode::OK, &[], Bytes::from_static(b"ok"))
        }
    })
    .await;
    let options = NetOptions::builder()
        .inactivity_timeout(Duration::from_millis(150))
        .retry_policy(RetryPolicy {
            max_retries: 1,
            base_delay: Duration::from_millis(1),
            max_delay: Duration::from_millis(10),
        })
        .build();
    let before = super::session::current_session_ptr(&options);
    let client = HttpClient::new(options.clone(), pools(), CancelToken::never());
    let stream = client
        .stream(server.url(PROBE), None)
        .await
        .expect("stream request recovers on fresh session");
    assert_eq!(&collect(stream).await.expect("body")[..], b"ok");
    assert_ne!(
        super::session::current_session_ptr(&options),
        before,
        "stalled stream session must be replaced"
    );
}
