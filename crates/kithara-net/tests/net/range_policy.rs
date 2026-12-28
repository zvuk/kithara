#![cfg(not(any(
    target_arch = "wasm32",
    all(feature = "client-host", not(target_os = "android"))
)))]

use std::{
    convert::Infallible,
    sync::atomic::{AtomicU32, Ordering},
};

use axum::{
    Router,
    body::Body,
    http::{HeaderMap, StatusCode, header},
    response::Response,
    routing::get,
};
use bytes::Bytes;
use futures::{StreamExt, stream};
use kithara_net::{
    ByteStream, HttpClient, NetError, NetOptions, RangeSpec, RetryPolicy, Retryability,
};
use kithara_platform::{CancelToken, sync::Arc, time::Duration};
use kithara_test_utils::{TestHttpServer, bufpool::pools, kithara};

use self::{
    Outcome::{Complete, Exhausted, Refused, Unsatisfiable},
    Reply::{Chunked, Full, Held, Partial, RangeNotSatisfiable},
};

fn client(max_retries: u32) -> HttpClient {
    let options = NetOptions::builder()
        .inactivity_timeout(Duration::from_millis(100))
        .retry_policy(
            RetryPolicy::builder()
                .max_retries(max_retries)
                .base_delay(Duration::from_millis(1))
                .max_delay(Duration::from_millis(10))
                .build(),
        )
        .build();
    HttpClient::new(options, pools(), CancelToken::never())
}

#[derive(Clone, Debug)]
enum Reply {
    Full(Bytes),
    Chunked(Bytes),
    Held(Bytes, Option<u64>, Option<&'static str>),
    Partial(Bytes, &'static str),
    RangeNotSatisfiable,
}

fn chunked(bytes: Bytes) -> Body {
    Body::from_stream(stream::iter([Ok::<_, Infallible>(bytes)]))
}

impl Reply {
    fn response(self) -> Response {
        let mut response =
            Response::builder().header(header::CONTENT_TYPE, "application/octet-stream");
        let (body, interval) = match self {
            Full(bytes) => (Body::from(bytes), None),
            Chunked(bytes) => (chunked(bytes), None),
            Partial(bytes, interval) => (Body::from(bytes), Some(interval)),
            RangeNotSatisfiable => {
                response = response.status(StatusCode::RANGE_NOT_SATISFIABLE);
                (Body::empty(), None)
            }
            Held(bytes, length, interval) => {
                if let Some(length) = length {
                    response = response.header(header::CONTENT_LENGTH, length);
                }
                let prefix = stream::iter([Ok::<_, Infallible>(bytes)]);
                (Body::from_stream(prefix.chain(stream::pending())), interval)
            }
        };
        if let Some(interval) = interval {
            response = response
                .status(StatusCode::PARTIAL_CONTENT)
                .header(header::CONTENT_RANGE, interval);
        }
        response.body(body).expect("range fixture response")
    }
}

async fn range_server(script: Vec<(&'static str, Reply)>) -> (TestHttpServer, Arc<AtomicU32>) {
    let requests = Arc::new(AtomicU32::new(0));
    let seen = Arc::clone(&requests);
    let router = Router::new().route(
        "/r",
        get(move |headers: HeaderMap| {
            seen.fetch_add(1, Ordering::SeqCst);
            let range = headers
                .get(header::RANGE)
                .and_then(|value| value.to_str().ok())
                .unwrap_or_default();
            let reply = script
                .iter()
                .find(|(key, _)| *key == range || (*key == "*" && !range.is_empty()))
                .map(|(_, reply)| reply.clone());
            async move {
                reply.map_or_else(
                    || {
                        Response::builder()
                            .status(StatusCode::BAD_REQUEST)
                            .body(Body::empty())
                            .expect("unexpected range")
                    },
                    Reply::response,
                )
            }
        }),
    );
    (TestHttpServer::new(router).await, requests)
}

async fn read_body(mut body: ByteStream) -> (Vec<u8>, Option<NetError>) {
    let mut bytes = Vec::new();
    while let Some(item) = body.next().await {
        match item {
            Ok(chunk) => bytes.extend_from_slice(&chunk),
            Err(error) => {
                assert!(body.next().await.is_none(), "item after terminal error");
                assert_eq!(error.retryability(), Retryability::Fatal);
                return (bytes, Some(error));
            }
        }
    }
    (bytes, None)
}

#[derive(Clone, Copy, Debug)]
enum Outcome {
    Complete(&'static [u8]),
    Refused(&'static [u8]),
    Exhausted(&'static [u8]),
    Unsatisfiable(&'static [u8]),
}

#[kithara::test(tokio, timeout(Long), hang_timeout_secs(1))]
#[case::ignored_resume_restarts_full_get(
    None,
    vec![("", Held("abc".into(), Some(6), None)), ("*", Full("abcdef".into()))],
    Complete(b"abcdef")
)]
#[case::ignored_first_range_resumes_open_ended(
    Some(1),
    vec![
        ("bytes=0-1", Held("abc".into(), None, None)),
        ("bytes=3-", Partial("de".into(), "bytes 3-4/6")),
        ("bytes=5-", Partial("f".into(), "bytes 5-5/6")),
    ],
    Complete(b"abcdef")
)]
#[case::ignored_resume_is_capped_to_first_span(
    Some(5),
    vec![
        ("bytes=0-5", Held("abc".into(), Some(6), Some("bytes 0-5/12"))),
        ("bytes=3-5", Full("abcdefghijkl".into())),
    ],
    Complete(b"abcdef")
)]
#[case::partial_resume_is_capped_to_first_span(
    Some(9),
    vec![
        ("bytes=0-9", Held("abc".into(), Some(6), Some("bytes 0-5/12"))),
        ("bytes=3-9", Partial("defghij".into(), "bytes 3-9/12")),
    ],
    Complete(b"abcdef")
)]
#[case::ignored_resume_shorter_known_body(
    None,
    vec![("", Held("abcdef".into(), None, None)), ("*", Full("abc".into()))],
    Refused(b"abcdef")
)]
#[case::ignored_resume_shorter_unknown_body(
    None,
    vec![("", Held("abcdef".into(), None, None)), ("*", Chunked("abc".into()))],
    Exhausted(b"abcdef")
)]
#[case::resume_conflicting_total(
    None,
    vec![("", Held("abc".into(), Some(6), None)), ("*", Partial("def".into(), "bytes 3-5/9"))],
    Refused(b"abc")
)]
#[case::resume_other_interval(
    None,
    vec![("", Held("abc".into(), Some(6), None)), ("*", Partial("abc".into(), "bytes 0-2/6"))],
    Refused(b"abc")
)]
#[case::full_resume_drops_known_total(
    None,
    vec![("", Held("abc".into(), Some(6), None)), ("*", Chunked("abcdef".into()))],
    Refused(b"abc")
)]
#[case::partial_resume_drops_known_total(
    None,
    vec![("", Held("abc".into(), Some(6), None)), ("*", Partial("def".into(), "bytes 3-5/*"))],
    Refused(b"abc")
)]
#[case::partial_resume_does_not_prove_completion(
    None,
    vec![
        ("", Held("abc".into(), None, None)),
        ("bytes=3-", Partial("de".into(), "bytes 3-4/*")),
        ("bytes=5-", Partial("fg".into(), "bytes 5-6/*")),
    ],
    Exhausted(b"abcdefg")
)]
#[case::known_total_before_a_prior_interval_end(
    None,
    vec![
        ("", Held("abc".into(), None, None)),
        ("bytes=3-", Held("de".into(), None, Some("bytes 3-7/*"))),
        ("bytes=5-", Full("abcde".into())),
    ],
    Refused(b"abcde")
)]
#[case::shorter_interval_cannot_reduce_the_minimum_size(
    Some(8),
    vec![
        ("bytes=0-8", Held("abc".into(), None, Some("bytes 0-8/*"))),
        ("bytes=3-8", Held("de".into(), None, Some("bytes 3-7/*"))),
        ("bytes=5-8", Full("abcdefgh".into())),
    ],
    Refused(b"abcde")
)]
#[case::unknown_eof_before_a_prior_interval_end(
    None,
    vec![
        ("", Held("abc".into(), None, None)),
        ("bytes=3-", Held("de".into(), None, Some("bytes 3-7/*"))),
        ("bytes=5-", Chunked("abcde".into())),
    ],
    Exhausted(b"abcde")
)]
#[case::unknown_eof_at_a_prior_interval_end(
    None,
    vec![
        ("", Held("abc".into(), None, None)),
        ("bytes=3-", Held("de".into(), None, Some("bytes 3-7/*"))),
        ("bytes=5-", Chunked("abcdefgh".into())),
    ],
    Complete(b"abcdefgh")
)]
#[case::unsatisfiable_inside_a_prior_interval(
    None,
    vec![
        ("", Held("abc".into(), None, None)),
        ("bytes=3-", Held("de".into(), None, Some("bytes 3-7/*"))),
        ("bytes=5-", RangeNotSatisfiable),
    ],
    Refused(b"abcde")
)]
#[case::unsatisfiable_after_a_complete_interval(
    None,
    vec![
        ("", Held("abc".into(), None, None)),
        ("bytes=3-", Partial("de".into(), "bytes 3-4/*")),
        ("bytes=5-", RangeNotSatisfiable),
    ],
    Unsatisfiable(b"abcde")
)]
#[case::full_resume_changes_total(
    None,
    vec![("", Held("abc".into(), Some(6), None)), ("*", Full("abcdefghi".into()))],
    Refused(b"abc")
)]
async fn a_resumed_body_continues_the_same_representation_or_fails_once(
    #[case] end: Option<u64>,
    #[case] script: Vec<(&'static str, Reply)>,
    #[case] expected: Outcome,
) {
    let steps = u32::try_from(script.len()).expect("fixture size");
    let (server, requests) = range_server(script).await;
    let client = client(2);
    let url = server.url("/r");
    let body = match end {
        Some(end) => {
            client
                .get_range(url, RangeSpec::new(0, Some(end)), None)
                .await
        }
        None => client.stream(url, None).await,
    }
    .expect("initial response");
    let (bytes, error) = read_body(body).await;
    let count = requests.load(Ordering::SeqCst);
    match expected {
        Complete(want) => {
            assert_eq!(bytes, want);
            assert!(error.is_none(), "{error:?}");
            assert_eq!(count, steps);
        }
        Refused(want) => {
            assert_eq!(bytes, want);
            assert!(matches!(error, Some(NetError::Decode(_))), "{error:?}");
            assert_eq!(count, steps);
        }
        Unsatisfiable(want) => {
            assert_eq!(bytes, want);
            assert!(matches!(error, Some(NetError::Status { status, .. }) if status.get() == 416));
            assert_eq!(count, steps);
        }
        Exhausted(want) => {
            assert_eq!(bytes, want);
            assert!(matches!(
                error,
                Some(NetError::RetryExhausted { max_retries: 2, .. })
            ));
            assert_eq!(count, 3);
        }
    }
}

#[kithara::test(tokio, timeout(Long), hang_timeout_secs(1))]
#[case::no_content_range(Some((0, 3)), 206, None, 4)]
#[case::other_interval(Some((8, 15)), 206, Some("bytes 0-7/60"), 8)]
#[case::inconsistent_span(Some((8, 15)), 206, Some("bytes 8-15/60"), 7)]
#[case::past_the_end(Some((0, 3)), 206, Some("bytes 0-7/60"), 8)]
#[case::past_total(Some((0, 3)), 206, Some("bytes 0-3/3"), 4)]
#[case::wrong_unit(Some((0, 3)), 206, Some("items 0-3/8"), 4)]
#[case::full_with_a_range(Some((0, 15)), 200, Some("bytes 0-15/60"), 60)]
#[case::stream_with_a_range(None, 200, Some("bytes 0-3/8"), 4)]
#[case::other_success(Some((0, 15)), 204, None, 0)]
#[case::partial_without_a_range(None, 206, Some("bytes 0-3/8"), 4)]
async fn a_response_that_misstates_the_request_fails_before_any_byte(
    #[case] request: Option<(u64, u64)>,
    #[case] status: u16,
    #[case] interval: Option<&'static str>,
    #[case] length: usize,
) {
    let app = Router::new().route(
        "/m",
        get(move || async move {
            let mut response = Response::builder().status(status);
            if let Some(interval) = interval {
                response = response.header(header::CONTENT_RANGE, interval);
            }
            response
                .body(Body::from(vec![b'x'; length]))
                .expect("invalid response fixture")
        }),
    );
    let server = TestHttpServer::new(app).await;
    let client = client(0);
    let url = server.url("/m");
    let result = match request {
        Some((start, end)) => {
            client
                .get_range(url, RangeSpec::new(start, Some(end)), None)
                .await
        }
        None => client.stream(url, None).await,
    };
    let Err(error) = result else {
        panic!("invalid response returned a body");
    };
    assert_eq!(error.retryability(), Retryability::Fatal);
    if request.is_none() && status == 206 {
        assert!(matches!(error, NetError::Status { status, .. } if status.get() == 206));
    } else {
        assert!(matches!(error, NetError::Decode(_)), "{error:?}");
    }
}

#[kithara::test(tokio, timeout(Long), hang_timeout_secs(1))]
#[case::no_content_length("bytes 8-15/60", false)]
#[case::unknown_total("bytes 8-15/*", true)]
async fn a_partial_answer_delivers_its_span(
    #[case] interval: &'static str,
    #[case] has_length: bool,
) {
    let app = Router::new().route(
        "/range",
        get(move || async move {
            let bytes = Bytes::from_static(b"abcdefgh");
            let body = if has_length {
                Body::from(bytes)
            } else {
                chunked(bytes)
            };
            Response::builder()
                .status(StatusCode::PARTIAL_CONTENT)
                .header(header::CONTENT_RANGE, interval)
                .body(body)
                .expect("partial response")
        }),
    );
    let server = TestHttpServer::new(app).await;
    let body = client(0)
        .get_range(server.url("/range"), RangeSpec::new(8, Some(15)), None)
        .await
        .expect("valid partial response");
    assert_eq!(body.headers.get("content-range"), Some(interval));
    assert_eq!(
        body.headers.get("content-length"),
        has_length.then_some("8")
    );
    let (bytes, error) = read_body(body).await;
    assert_eq!(bytes, b"abcdefgh");
    assert!(error.is_none(), "{error:?}");
}

fn resource(start: u8, end: u8) -> Bytes {
    Bytes::from((start..end).collect::<Vec<_>>())
}

fn expected_end(total: Option<u8>) -> u8 {
    total.unwrap_or(200)
}

#[kithara::test(tokio, timeout(Long), hang_timeout_secs(1))]
#[case::complete(vec![("*", Full(resource(0, 200)))], None, Some(200))]
#[case::chunked(vec![("*", Chunked(resource(0, 200)))], None, None)]
#[case::stalled(
    vec![
        ("bytes=100-", Held(resource(0, 150), Some(200), None)),
        ("*", Full(resource(0, 200))),
    ],
    None,
    Some(200)
)]
#[case::chunked_then_stalled(
    vec![
        ("bytes=100-", Held(resource(0, 150), None, None)),
        ("bytes=150-", Partial(resource(150, 180), "bytes 150-179/200")),
        ("bytes=180-", Partial(resource(180, 200), "bytes 180-199/200")),
    ],
    None,
    None
)]
#[case::stalled_in_prefix(
    vec![
        ("bytes=100-105", Held(resource(0, 50), Some(200), None)),
        ("bytes=100-", Partial(resource(100, 200), "bytes 100-199/200")),
    ],
    Some(105),
    Some(200)
)]
#[case::ends_at_start(vec![("*", Full(resource(0, 100)))], None, Some(100))]
#[case::shorter_than_start(vec![("*", Full(resource(0, 50)))], None, Some(50))]
async fn a_range_ignored_from_a_nonzero_start_is_served_from_that_start(
    #[case] script: Vec<(&'static str, Reply)>,
    #[case] end: Option<u64>,
    #[case] total: Option<u8>,
) {
    let count = u32::try_from(script.len()).expect("fixture size");
    let (server, requests) = range_server(script).await;
    let result = client(2)
        .get_range(server.url("/r"), RangeSpec::new(100, end), None)
        .await;
    if total.is_some_and(|size| size < 100) {
        assert!(matches!(result, Err(NetError::Decode(_))));
    } else {
        let body = result.expect("ignored range");
        assert_eq!(body.headers.get("content-range"), None);
        let length = total.map(|size| size.to_string());
        assert_eq!(body.headers.get("content-length"), length.as_deref());
        let (bytes, error) = read_body(body).await;
        assert!(error.is_none(), "{error:?}");
        assert_eq!(bytes, resource(100, expected_end(total)).as_ref());
    }
    assert_eq!(requests.load(Ordering::SeqCst), count);
}

#[kithara::test(tokio, timeout(Long), hang_timeout_secs(1))]
async fn eof_inside_an_unknown_prefix_spends_the_resume_budget() {
    let (server, requests) = range_server(vec![("bytes=100-", Chunked(resource(0, 50)))]).await;
    let body = client(2)
        .get_range(server.url("/r"), RangeSpec::new(100, None), None)
        .await
        .expect("unknown length");
    let (bytes, error) = read_body(body).await;
    assert!(bytes.is_empty());
    assert!(matches!(
        error,
        Some(NetError::RetryExhausted { max_retries: 2, .. })
    ));
    assert_eq!(requests.load(Ordering::SeqCst), 3);
}
