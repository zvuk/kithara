use std::io;

use axum::{
    Router,
    body::Body,
    extract::{Path, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use bytes::Bytes;
use futures::{StreamExt, TryStreamExt, stream};
use kithara::platform::{
    sync::Arc,
    time::{Duration, sleep},
};

use crate::{
    routes::range::{build_range_response, parse_range_header},
    test_server_state::{Content, Delivery, FixtureBehavior, NetworkMode, TestServerState},
};

pub(crate) fn router() -> Router<Arc<TestServerState>> {
    Router::new()
        .route("/behavior/{token}", get(dispatch).head(dispatch))
        .route(
            "/behavior/{token}/{*rest}",
            get(dispatch_nested).head(dispatch_nested),
        )
}

async fn dispatch(
    State(state): State<Arc<TestServerState>>,
    Path(token): Path<String>,
    headers: HeaderMap,
) -> Response {
    serve(&state, &token, &headers)
}

async fn dispatch_nested(
    State(state): State<Arc<TestServerState>>,
    Path((token, _rest)): Path<(String, String)>,
    headers: HeaderMap,
) -> Response {
    serve(&state, &token, &headers)
}

fn serve(state: &Arc<TestServerState>, token: &str, headers: &HeaderMap) -> Response {
    let Some(behavior) = state.get_behavior(token) else {
        return (StatusCode::NOT_FOUND, "no such behavior").into_response();
    };
    state.bump_behavior(token, parse_range_header(headers).map(|(start, _)| start));
    if let Delivery::Gated { after_bytes } = &behavior.delivery {
        let after_bytes = *after_bytes;
        let gate = state
            .behavior_body_gate(token)
            .expect("gated behavior owns a body gate");
        let response = serve_content(&behavior, headers);
        let (parts, body) = response.into_parts();
        let state = Arc::clone(state);
        let body = body
            .into_data_stream()
            .map_err(io::Error::other)
            .map_ok(move |mut bytes| {
                let prefix = bytes.split_to(after_bytes.min(bytes.len()));
                let gate = Arc::clone(&gate);
                let state = Arc::clone(&state);
                stream::once(async move { Ok(prefix) }).chain(stream::once(async move {
                    if bytes.is_empty() {
                        return Ok(bytes);
                    }
                    gate.mark_requested();
                    gate.wait_until_released().await;
                    if state.network_mode() == NetworkMode::Online {
                        Ok(bytes)
                    } else {
                        Err(io::Error::new(
                            io::ErrorKind::ConnectionReset,
                            "network outage",
                        ))
                    }
                }))
            })
            .try_flatten();
        return Response::from_parts(parts, Body::from_stream(body));
    }
    serve_content(&behavior, headers)
}

fn serve_content(behavior: &FixtureBehavior, headers: &HeaderMap) -> Response {
    match &behavior.content {
        Content::HtmlError(body) => html_response(body),
        Content::Status(code) => StatusCode::from_u16(*code)
            .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR)
            .into_response(),
        Content::StaticBytes {
            bytes,
            content_type,
        } => delivery_response(bytes, headers, &behavior.delivery, *content_type),
    }
}

fn delivery_response(
    bytes: &[u8],
    headers: &HeaderMap,
    delivery: &Delivery,
    content_type: Option<&'static str>,
) -> Response {
    let total = bytes.len();
    let (body, accept_ranges, context) = match delivery {
        Delivery::Range | Delivery::Gated { .. } => {
            return build_range_response(bytes, headers, true, true, content_type);
        }
        Delivery::Normal => {
            return build_range_response(bytes, &HeaderMap::new(), true, true, content_type);
        }
        Delivery::EarlyClose { .. } if headers.contains_key(header::RANGE) => {
            return build_range_response(bytes, headers, true, true, content_type);
        }
        Delivery::EarlyClose { after_bytes } => {
            let truncated = Bytes::copy_from_slice(&bytes[..(*after_bytes).min(total)]);
            (
                Body::from_stream(stream::iter(vec![Ok::<_, io::Error>(truncated)])),
                true,
                "early close response",
            )
        }
        Delivery::StallAfter { after_bytes } => {
            let prefix = Bytes::copy_from_slice(&bytes[..(*after_bytes).min(total)]);
            (
                Body::from_stream(
                    stream::iter(vec![Ok::<_, io::Error>(prefix)]).chain(stream::pending()),
                ),
                false,
                "stall response",
            )
        }
        Delivery::Throttle { chunk, delay_ms } => {
            let pieces: Vec<Bytes> = bytes
                .chunks((*chunk).max(1))
                .map(Bytes::copy_from_slice)
                .collect();
            let delay_ms = *delay_ms;
            (
                Body::from_stream(stream::unfold(
                    pieces.into_iter(),
                    move |mut it| async move {
                        let piece = it.next()?;
                        sleep(Duration::from_millis(delay_ms)).await;
                        Some((Ok::<_, io::Error>(piece), it))
                    },
                )),
                false,
                "throttle response",
            )
        }
    };
    stream_response(body, total, content_type, accept_ranges, context)
}

fn stream_response(
    body: Body,
    total: usize,
    content_type: Option<&'static str>,
    accept_ranges: bool,
    context: &'static str,
) -> Response {
    let mut builder = Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_LENGTH, total.to_string());
    if accept_ranges {
        builder = builder.header(header::ACCEPT_RANGES, "bytes");
    }
    if let Some(ct) = content_type {
        builder = builder.header(header::CONTENT_TYPE, ct);
    }
    builder.body(body).expect(context)
}

fn html_response(body: &str) -> Response {
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, HeaderValue::from_static("text/html"))],
        body.to_string(),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use kithara_test_utils::TestHttpServer;

    use super::*;
    use crate::{kithara, test_server_state::*};

    #[kithara::test(tokio)]
    #[case::online(NetworkMode::Online)]
    #[case::outage(NetworkMode::TransportFailure)]
    async fn gated_body_waits_after_its_prefix_and_preserves_range(#[case] network: NetworkMode) {
        let state = TestServerState::new();
        let token = state.insert_behavior(FixtureBehavior {
            content: Content::StaticBytes {
                bytes: Arc::new(b"0123456789".to_vec()),
                content_type: None,
            },
            delivery: Delivery::Gated { after_bytes: 2 },
        });
        let gate = state.behavior_body_gate(&token).expect("body gate");
        let mut headers = HeaderMap::new();
        headers.insert(header::RANGE, HeaderValue::from_static("bytes=3-3"));
        let probe = serve(&state, &token, &headers);
        assert_eq!(
            axum::body::to_bytes(probe.into_body(), usize::MAX)
                .await
                .expect("a complete prefix needs no release"),
            "3"
        );
        assert_eq!(gate.requested(), 0);
        headers.insert(header::RANGE, HeaderValue::from_static("bytes=3-7"));
        let mut cancelled = serve(&state, &token, &headers)
            .into_body()
            .into_data_stream();
        assert_eq!(
            cancelled.next().await.expect("prefix").expect("bytes"),
            "34"
        );
        assert!(futures::poll!(cancelled.next()).is_pending());
        assert_eq!(gate.pending(), 1);
        drop(cancelled);
        assert_eq!(gate.pending(), 0, "cancelling a body releases its waiter");
        assert_eq!(gate.requested(), 1, "request history stays cumulative");
        let response = serve(&state, &token, &headers);
        assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(response.headers()[header::CONTENT_LENGTH], "5");
        let mut body = response.into_body().into_data_stream();
        assert_eq!(body.next().await.expect("prefix").expect("bytes"), "34");
        assert!(futures::poll!(body.next()).is_pending());
        assert_eq!(gate.requested(), 2);
        assert_eq!(gate.pending(), 1);
        state.set_network_mode(network);
        gate.release();
        let suffix = body.next().await.expect("body resumes");
        assert_eq!(gate.pending(), 0);
        if network == NetworkMode::Online {
            assert_eq!(suffix.expect("complete body"), "567");
        } else {
            assert!(suffix.is_err(), "an in-flight body observes the outage");
        }
        assert!(body.next().await.is_none());
    }

    #[kithara::test(tokio)]
    async fn static_bytes_range_serves_partial_and_counts() {
        let state = TestServerState::new();
        let token = state.insert_behavior(FixtureBehavior {
            content: Content::StaticBytes {
                bytes: Arc::new(b"0123456789".to_vec()),
                content_type: Some("audio/mpeg"),
            },
            delivery: Delivery::Range,
        });
        let server = TestHttpServer::new(router().with_state(Arc::clone(&state))).await;
        let client = reqwest::Client::new();

        let full = client
            .get(server.url(&format!("/behavior/{token}")))
            .send()
            .await
            .unwrap();
        assert_eq!(full.status(), StatusCode::OK);
        assert_eq!(full.headers()["content-type"], "audio/mpeg");
        assert_eq!(full.bytes().await.unwrap().as_ref(), b"0123456789");

        let part = client
            .get(server.url(&format!("/behavior/{token}")))
            .header("Range", "bytes=2-5")
            .send()
            .await
            .unwrap();
        assert_eq!(part.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(part.bytes().await.unwrap().as_ref(), b"2345");

        assert_eq!(state.behavior_hits(&token), Some(2));
    }

    #[kithara::test(tokio)]
    async fn html_error_behavior_serves_html_and_counts() {
        let state = TestServerState::new();
        let token = state.insert_behavior(FixtureBehavior {
            content: Content::HtmlError("<html>captive portal</html>"),
            delivery: Delivery::Normal,
        });
        let server = TestHttpServer::new(router().with_state(Arc::clone(&state))).await;

        let resp = reqwest::get(server.url(&format!("/behavior/{token}")))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(resp.headers()["content-type"], "text/html");
        assert!(resp.text().await.unwrap().contains("captive portal"));

        assert_eq!(state.behavior_hits(&token), Some(1));
    }

    #[kithara::test(tokio)]
    async fn early_close_advertises_full_length_and_range_still_works() {
        let state = TestServerState::new();
        let token = state.insert_behavior(FixtureBehavior {
            content: Content::StaticBytes {
                bytes: Arc::new(vec![7u8; 1000]),
                content_type: Some("audio/mpeg"),
            },
            delivery: Delivery::EarlyClose { after_bytes: 400 },
        });
        let server = TestHttpServer::new(router().with_state(Arc::clone(&state))).await;
        let client = reqwest::Client::new();

        // Sequential GET advertises the full length (1000) but closes after 400
        // bytes, so draining the body surfaces a premature end-of-stream.
        let resp = client
            .get(server.url(&format!("/behavior/{token}")))
            .send()
            .await;
        let body = match resp {
            Ok(resp) => {
                assert_eq!(resp.status(), StatusCode::OK);
                assert_eq!(resp.headers()[header::CONTENT_LENGTH], "1000");
                resp.bytes().await
            }
            Err(err) => Err(err),
        };
        assert!(
            body.is_err(),
            "early-close body must not complete the advertised length"
        );

        let part = client
            .get(server.url(&format!("/behavior/{token}")))
            .header("Range", "bytes=600-699")
            .send()
            .await
            .unwrap();
        assert_eq!(part.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(part.bytes().await.unwrap().len(), 100);
    }

    #[kithara::test(tokio)]
    async fn throttle_sends_full_length_and_complete_body() {
        let state = TestServerState::new();
        let token = state.insert_behavior(FixtureBehavior {
            content: Content::StaticBytes {
                bytes: Arc::new(vec![3u8; 50]),
                content_type: Some("audio/mpeg"),
            },
            delivery: Delivery::Throttle {
                chunk: 10,
                delay_ms: 1,
            },
        });
        let server = TestHttpServer::new(router().with_state(Arc::clone(&state))).await;
        let resp = reqwest::get(server.url(&format!("/behavior/{token}")))
            .await
            .unwrap();
        assert_eq!(resp.headers()[header::CONTENT_LENGTH], "50");
        assert_eq!(resp.bytes().await.unwrap().len(), 50);
    }

    #[kithara::test(tokio)]
    async fn nested_child_path_dispatches_to_same_behavior() {
        let state = TestServerState::new();
        let token = state.insert_behavior(FixtureBehavior {
            content: Content::StaticBytes {
                bytes: Arc::new(b"abcdef".to_vec()),
                content_type: Some("audio/mpeg"),
            },
            delivery: Delivery::Range,
        });
        let server = TestHttpServer::new(router().with_state(Arc::clone(&state))).await;
        let resp = reqwest::get(server.url(&format!("/behavior/{token}/x.mp3")))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(resp.bytes().await.unwrap().as_ref(), b"abcdef");
        assert_eq!(state.behavior_hits(&token), Some(1));
    }
}
