use std::{
    collections::HashMap,
    iter,
    num::NonZeroU16,
    sync::{
        Arc,
        atomic::{AtomicU32, Ordering},
    },
};

use axum::{Router, http::StatusCode};
use bytes::Bytes;
use kithara_app_library::AccessToken;
use kithara_net::{Headers, HttpClient, NetError, NetOptions, RetryPolicy, mock::NetMock};
use kithara_platform::time::Duration;
use kithara_test_utils::{TestHttpServer, bufpool::pools, cancel_token, kithara};
use serde_json::Value;
use unimock::{MockFn, Unimock, matching};
use url::Url;

use crate::{
    ArtistId, Client, Config, Error, PlaylistId, ReleaseId, SearchResults, SearchScope, TrackId,
};

fn identity() -> Config {
    Config {
        user_agent: "synthetic-agent".to_owned(),
    }
}

fn token() -> AccessToken {
    AccessToken::new("synthetic-test-token".to_owned())
}

fn mock_client(net: Unimock) -> Client<Unimock> {
    Client::with_transports(net.clone(), net, &identity())
}

fn reply(body: impl Into<Bytes>) -> Unimock {
    Unimock::new(
        NetMock::post_bytes
            .next_call(matching!(_, _, _))
            .returns(Ok(body.into())),
    )
}

fn failing(error: NetError) -> Unimock {
    Unimock::new(
        NetMock::post_bytes
            .next_call(matching!(_, _, _))
            .returns(Err(error)),
    )
}

/// A catalogue request carries exactly the section's identity, the body type
/// and the token its caller passes.
#[kithara::test]
async fn search_is_typed_and_carries_the_identity_and_the_callers_token() {
    fn expected() -> Headers {
        Headers::from(HashMap::from([
            ("Content-Type".to_owned(), "application/json".to_owned()),
            ("User-Agent".to_owned(), "synthetic-agent".to_owned()),
            ("X-Auth-Token".to_owned(), "synthetic-test-token".to_owned()),
        ]))
    }
    let net = Unimock::new(
        NetMock::post_bytes
            .next_call(matching!((url, body, headers) if
                url.as_str() == "https://zvuk.com/api/v1/graphql/" &&
                serde_json::from_slice::<Value>(body).unwrap()["variables"]["query"] == "Mozart" &&
                headers.as_ref() == Some(&expected())
            ))
            .returns(Ok(Bytes::from_static(include_bytes!(
                "../../tests/fixtures/search.json"
            )))),
    );
    let SearchResults::Tracks(page) = mock_client(net)
        .search(&token(), "Mozart", SearchScope::Tracks, None)
        .await
        .unwrap()
    else {
        panic!("track scope returned another result type");
    };
    let tracks = page.items;
    assert_eq!(tracks[0].title, "Amber Field");
    assert_eq!(tracks[0].duration, 128);
    assert_eq!(
        tracks[0]
            .artists
            .iter()
            .map(|artist| artist.title.as_str())
            .collect::<Vec<_>>(),
        ["Ana Vale", "Ben Ore"]
    );
    assert_eq!(
        tracks
            .iter()
            .map(|track| (track.album(), track.artwork()))
            .collect::<Vec<_>>(),
        [
            (
                Some("First Light"),
                Some("https://covers.example.invalid/{size}/1000.jpg")
            ),
            (Some("Second Wind"), None),
            (None, None),
            (None, None),
            (
                Some("Fifth Season"),
                Some("https://covers.example.invalid/{size}/1010.jpg")
            ),
        ]
    );
}

#[kithara::test]
async fn scoped_search_carries_an_opaque_cursor_and_returns_typed_pages() {
    macro_rules! scoped_net {
        ($field:literal, $body:expr) => {
            Unimock::new(
                NetMock::post_bytes
                    .next_call(matching!((_, body, _) if {
                        let body: Value = serde_json::from_slice(body).unwrap();
                        let operation = body["query"].as_str().unwrap();
                        operation.contains(concat!($field, "(limit: $limit, cursor: $cursor)"))
                            && body["variables"] == serde_json::json!({
                                "query": "Mozart", "limit": 100, "cursor": "opaque-in"
                            })
                    }))
                    .returns(Ok(Bytes::from($body))),
            )
        };
    }
    let track = r#"{"id":"1000","title":"Amber Field","duration":128,"artists":[],"release":null,"collectionItemData":null}"#;
    for (scope, field, items) in [
        (SearchScope::Tracks, "tracks", format!("[{track}]")),
        (
            SearchScope::Artists,
            "artists",
            r#"[{"id":"20","title":"Ana Vale"}]"#.to_owned(),
        ),
        (
            SearchScope::Albums,
            "releases",
            r#"[{"id":"30","title":"First Light","artists":[{"title":"Ana Vale"}]}]"#.to_owned(),
        ),
    ] {
        let body = r#"{"data":{"search":{"FIELD":{"items":ITEMS,"page":{"total":7,"cursor":"opaque-out"}}}}}"#
            .replace("FIELD", field)
            .replace("ITEMS", &items);
        let net = match field {
            "tracks" => scoped_net!("tracks", body),
            "artists" => scoped_net!("artists", body),
            "releases" => scoped_net!("releases", body),
            _ => unreachable!(),
        };
        let page = mock_client(net)
            .search(&token(), "Mozart", scope, Some("opaque-in"))
            .await
            .unwrap();
        let (total, cursor) = match &page {
            SearchResults::Tracks(page) => {
                assert_eq!(page.items[0].id, TrackId("1000".into()));
                (page.total, page.cursor.as_deref())
            }
            SearchResults::Artists(page) => {
                assert_eq!(page.items[0].id, ArtistId("20".into()));
                (page.total, page.cursor.as_deref())
            }
            SearchResults::Albums(page) => {
                assert_eq!(page.items[0].id, ReleaseId("30".into()));
                (page.total, page.cursor.as_deref())
            }
        };
        assert_eq!((total, cursor), (Some(7), Some("opaque-out")));
    }

    let malformed =
        reply(r#"{"data":{"search":{"tracks":{"items":[],"page":{"total":0,"cursor":42}}}}}"#);
    assert!(matches!(
        mock_client(malformed)
            .search(&token(), "Mozart", SearchScope::Tracks, None)
            .await,
        Err(Error::Protocol("invalid operation result"))
    ));
}

#[kithara::test]
async fn autocomplete_and_entity_track_reads_validate_the_service_contract() {
    let suggestions = Unimock::new(
        NetMock::post_bytes
            .next_call(matching!((_, body, _) if {
                let body: Value = serde_json::from_slice(body).unwrap();
                body["query"].as_str().unwrap().contains("searchAutocomplete(query: $query, limit: 3)")
                    && body["variables"]["query"] == "Moz"
            }))
            .returns(Ok(Bytes::from_static(br#"{"data":{"searchAutocomplete":{"content":["Mozart","Mozart Requiem","Mozart Symphony"]}}}"#))),
    );
    assert_eq!(
        mock_client(suggestions)
            .autocomplete(&token(), "Moz")
            .await
            .unwrap(),
        ["Mozart", "Mozart Requiem", "Mozart Symphony"]
    );

    let track = r#"{"id":"1000","title":"Amber Field","duration":128,"artists":[],"release":null,"collectionItemData":null}"#;
    let artist = reply(format!(
        r#"{{"data":{{"getArtists":[{{"id":"20","popularTracks":[{track}]}}]}}}}"#
    ));
    let artist_page = mock_client(artist)
        .artist_tracks(&token(), &ArtistId("20".into()))
        .await
        .unwrap();
    assert_eq!(artist_page.total, Some(1));
    assert_eq!(artist_page.tracks[0].id, TrackId("1000".into()));

    let release = reply(format!(
        r#"{{"data":{{"getReleases":[{{"id":"30","tracks":[{track}]}}]}}}}"#
    ));
    let release_page = mock_client(release)
        .release_tracks(&token(), &ReleaseId("30".into()))
        .await
        .unwrap();
    assert_eq!(release_page.total, Some(1));
    assert_eq!(release_page.tracks[0].id, TrackId("1000".into()));

    let wrong_artist = reply(format!(
        r#"{{"data":{{"getArtists":[{{"id":"21","popularTracks":[{track}]}}]}}}}"#
    ));
    assert!(matches!(
        mock_client(wrong_artist)
            .artist_tracks(&token(), &ArtistId("20".into()))
            .await,
        Err(Error::Protocol("artist identity does not match request"))
    ));
    let wrong_release = reply(format!(
        r#"{{"data":{{"getReleases":[{{"id":"31","tracks":[{track}]}}]}}}}"#
    ));
    assert!(matches!(
        mock_client(wrong_release)
            .release_tracks(&token(), &ReleaseId("30".into()))
            .await,
        Err(Error::Protocol("release identity does not match request"))
    ));
}

/// Whether a catalogue request asks for every field its page total comes from.
fn asks_for_its_total(request: &[u8]) -> bool {
    let request = String::from_utf8_lossy(request);
    let fields: &[&str] = if request.contains("KitharaSearch") {
        &["page { total cursor }"]
    } else if request.contains("KitharaLiked") {
        &["collectionCount { tracks }", "page { hasNextPage }"]
    } else {
        &["trackCount"]
    };
    fields.iter().all(|field| request.contains(field))
}

/// Each page asks the service for its total and reports it, inferring one only
/// from a liked page that says it is the last.
#[kithara::test]
async fn each_page_reports_the_total_the_service_establishes() {
    let track = r#"{"id":"1000","title":"Amber Field","duration":128,"artists":[],"release":null,"collectionItemData":null}"#;
    let liked_page = |count: &str, more: bool| {
        format!(
            r#"{{"data":{{"collectionCount":{{"tracks":{count}}},"paginatedCollection":{{"tracks":{{"items":[{track}],"page":{{"hasNextPage":{more}}}}}}}}}}}"#
        )
    };
    let search_total = |total: &str| {
        format!(r#"{{"data":{{"search":{{"tracks":{{"items":[],"page":{{"total":{total}}}}}}}}}}}"#)
    };
    let playlist_page = |id: &str| {
        format!(
            r#"{{"data":{{"playlists":[{{"id":"{id}","trackCount":215,"tracks":[{track}]}}]}}}}"#
        )
    };
    for (operation, body, expected) in [
        (
            "search",
            include_str!("../../tests/fixtures/search.json").to_owned(),
            Ok(Some(120)),
        ),
        ("search", search_total("-1"), Err("invalid catalogue total")),
        ("liked", liked_page("153", true), Ok(Some(153))),
        ("liked", liked_page("null", false), Ok(Some(1))),
        ("liked", liked_page("null", true), Ok(None)),
        ("playlist", playlist_page("1023"), Ok(Some(215))),
        (
            "playlist",
            playlist_page("1024"),
            Err("playlist identity does not match request"),
        ),
    ] {
        let client = mock_client(Unimock::new(
            NetMock::post_bytes
                .next_call(matching!((_, request, _) if asks_for_its_total(request)))
                .returns(Ok(Bytes::from(body.clone()))),
        ));
        let page = match operation {
            "search" => client
                .search(&token(), "query", SearchScope::Tracks, None)
                .await
                .map(|page| match page {
                    SearchResults::Tracks(page) => page.total,
                    SearchResults::Artists(page) => page.total,
                    SearchResults::Albums(page) => page.total,
                }),
            "liked" => client.liked_tracks(&token()).await.map(|page| page.total),
            _ => client
                .playlist_tracks(&token(), &PlaylistId("1023".into()))
                .await
                .map(|page| page.total),
        };
        let total = match page {
            Ok(total) => Ok(total),
            Err(Error::Protocol(reason)) => Err(reason),
            Err(other) => panic!("{body}: {other:?}"),
        };
        assert_eq!(total, expected, "{body}");
    }
}

#[kithara::test]
async fn media_requests_include_adaptive_and_progressive_capabilities() {
    fn has_sources(body: &Bytes) -> bool {
        let body: Value = serde_json::from_slice(body).unwrap();
        let query = body["query"].as_str().unwrap();
        ["streamV3", "hls", "expire", "stream", "mid", "high", "flac"]
            .iter()
            .all(|field| query.split_whitespace().any(|token| token == *field))
    }
    let net = Unimock::new(
        NetMock::post_bytes
            .next_call(matching!((_, body, _) if has_sources(body)))
            .returns(Ok(Bytes::from_static(include_bytes!(
                "../../tests/fixtures/streams.json"
            )))),
    );
    let ids = ["1000", "1003", "1006", "1008", "1010"].map(|id| TrackId(id.to_owned()));
    assert_eq!(
        mock_client(net)
            .streams(&token(), &ids)
            .await
            .unwrap()
            .len(),
        ids.len()
    );
}

#[kithara::test]
async fn invalid_progressive_urls_are_protocol_errors() {
    for url in [
        "file:///private/media",
        "not a URL",
        "https://media.example/master.m3u8",
    ] {
        let body = serde_json::json!({"data":{"mediaContents":[{
            "id":"1000",
            "streamV3":{"hls":"https://media.example/master.m3u8","expire":null},
            "stream":{"mid":null,"high":url,"flac":null}
        }]}});
        assert!(matches!(
            mock_client(reply(body.to_string()))
                .streams(&token(), &[TrackId("1000".to_owned())])
                .await,
            Err(Error::Protocol(_))
        ));
    }
}

#[kithara::test]
async fn one_unavailable_progressive_quality_keeps_the_other_sources() {
    let body = serde_json::json!({
        "data":{"mediaContents":[{
            "id":"1000",
            "streamV3":{"hls":"https://media.example/master.m3u8","expire":null},
            "stream":{"mid":"https://media.example/mid.mp3","high":null,"flac":null}
        }]},
        "errors":[{
            "message":"Content quality unavailable",
            "path":["mediaContents",0,"stream","high"],
            "extensions":{"code":"DOWNSTREAM_SERVICE_ERROR"}
        }]
    });
    let rows = mock_client(reply(body.to_string()))
        .streams(&token(), &[TrackId("1000".to_owned())])
        .await
        .unwrap();
    let progressive = rows[0].stream.as_ref().unwrap();
    assert!(progressive.high.is_none());
    assert_eq!(progressive.mid.as_ref().unwrap().path(), "/mid.mp3");
    assert!(rows[0].stream_v3.as_ref().unwrap().hls.is_some());

    for path in [
        serde_json::json!(["mediaContents", 0, "stream", "other"]),
        serde_json::json!(["mediaContents", 0, "stream", "mid"]),
        serde_json::json!(["mediaContents", 0, "streamV3", "hls"]),
    ] {
        let mut invalid = body.clone();
        invalid["errors"][0]["path"] = path;
        assert!(matches!(
            mock_client(reply(invalid.to_string()))
                .streams(&token(), &[TrackId("1000".to_owned())])
                .await,
            Err(Error::GraphQl(_))
        ));
    }
}

/// A stream batch keeps every row's stream, expiry and playable URL, or fails
/// whole when a row or the batch breaks the request's shape.
#[kithara::test]
async fn a_stream_batch_resolves_every_row_or_fails_whole() {
    let ids: Vec<TrackId> = ["1000", "1003", "1006", "1008", "1010"]
        .map(|id| TrackId(id.into()))
        .into();
    let streams = mock_client(reply(include_str!("../../tests/fixtures/streams.json")))
        .streams(&token(), &ids)
        .await
        .unwrap();
    assert_eq!(
        streams.iter().map(|row| &row.id).collect::<Vec<_>>(),
        ids.iter().collect::<Vec<_>>()
    );
    assert!(streams.iter().all(|row| {
        row.stream_v3
            .as_ref()
            .is_some_and(|stream| stream.hls.is_some() && stream.expire.is_some())
    }));
    assert!(
        mock_client(Unimock::new(()))
            .streams(&token(), &[])
            .await
            .unwrap()
            .is_empty()
    );

    let url = "https://media.example.invalid/1000/master.m3u8";
    let expire = "2026-10-04T15:00:00+00:00";
    let batch = |rows: &str| format!(r#"{{"data":{{"mediaContents":[{rows}]}}}}"#);
    for (body, expected) in [
        (
            batch(r#"{"id":"1000","stream":null,"streamV3":null}"#),
            Ok(None),
        ),
        (
            batch(&format!(
                r#"{{"id":"1000","stream":null,"streamV3":{{"hls":null,"expire":"{expire}"}}}}"#
            )),
            Ok(Some((None, Some(expire)))),
        ),
        (
            batch(r#"{"id":"1000","stream":null,"streamV3":{"hls":"","expire":null}}"#),
            Ok(Some((None, None))),
        ),
        (
            batch(&format!(
                r#"{{"id":"1000","stream":null,"streamV3":{{"hls":"{url}","expire":null}}}}"#
            )),
            Ok(Some((Some(url), None))),
        ),
        (
            batch(r#"{"id":"1000","stream":null,"streamV3":{"hls":"not a URL","expire":null}}"#),
            Err(()),
        ),
        (
            batch(
                r#"{"id":"1000","stream":null,"streamV3":{"hls":"file:///private/media","expire":null}}"#,
            ),
            Err(()),
        ),
        (batch(r#"{"id":"1000"}"#), Err(())),
        (batch(""), Err(())),
        ("{}".to_owned(), Err(())),
        ("not json".to_owned(), Err(())),
    ] {
        let resolved = mock_client(reply(body.clone()))
            .streams(&token(), &[TrackId("1000".into())])
            .await;
        let resolved = match &resolved {
            Ok(rows) => Ok(rows[0].stream_v3.as_ref().map(|stream| {
                (
                    stream.hls.as_ref().map(Url::as_str),
                    stream.expire.as_deref(),
                )
            })),
            Err(Error::Protocol(_)) => Err(()),
            Err(other) => panic!("{body}: {other:?}"),
        };
        assert_eq!(resolved, expected, "{body}");
    }
}

#[kithara::test]
async fn a_stream_field_failure_keeps_the_other_tracks_playable() {
    let mut envelope: Value =
        serde_json::from_str(include_str!("../../tests/fixtures/streams.json")).unwrap();
    envelope["data"]["mediaContents"][1]["streamV3"] = Value::Null;
    envelope["errors"] = serde_json::json!([{
        "message": "Content stream unavailable",
        "path": ["mediaContents", 1, "streamV3"],
        "extensions": {"code": "DOWNSTREAM_SERVICE_ERROR"}
    }]);
    let ids = ["1000", "1003", "1006", "1008", "1010"].map(|id| TrackId(id.into()));
    let rows = mock_client(reply(envelope.to_string()))
        .streams(&token(), &ids)
        .await
        .expect("a field failure must not reject the other streams");
    assert_eq!(rows.len(), ids.len());
    assert_eq!(rows[1].id, ids[1]);
    assert!(rows[1].stream_v3.is_none());
    assert!(rows.iter().enumerate().all(|(index, row)| {
        index == 1
            || row
                .stream_v3
                .as_ref()
                .is_some_and(|stream| stream.hls.is_some())
    }));

    for path in [
        serde_json::json!([]),
        serde_json::json!(["mediaContents"]),
        serde_json::json!(["mediaContents", 0, "streamV3"]),
        serde_json::json!(["mediaContents", 9, "streamV3"]),
        serde_json::json!(["mediaContents", -1, "streamV3"]),
        serde_json::json!(["mediaContents", 1, "id"]),
    ] {
        envelope["errors"][0]["path"] = path;
        assert!(matches!(
            mock_client(reply(envelope.to_string()))
                .streams(&token(), &ids)
                .await,
            Err(Error::GraphQl(_))
        ));
    }
    envelope["errors"] = serde_json::json!([
        {"message": "Content stream unavailable", "path": ["mediaContents", 1, "streamV3"]},
        {"message": "Account rejected"}
    ]);
    assert!(matches!(
        mock_client(reply(envelope.to_string()))
            .streams(&token(), &ids)
            .await,
        Err(Error::GraphQl(_))
    ));
}

/// A failure is worded by its cause: structured errors win over the reply's
/// data, only HTTP 401 rejects the token, a status keeps its body out, and a
/// transport failure keeps its source.
#[kithara::test]
async fn a_failure_is_worded_by_its_cause() {
    let status = |status: u16| {
        failing(NetError::Status {
            status: NonZeroU16::new(status).unwrap(),
            url: None,
            body: Some("Synthetic sensitive body".into()),
            retry_after_secs: None,
        })
    };
    for (net, expected) in [
        (
            reply(
                r#"{"data":{"search":{"tracks":{"items":[]}}},"errors":[{"message":"Synthetic failure"}]}"#,
            ),
            "Synthetic failure",
        ),
        (
            reply(r#"{"errors":[{"message":"Synthetic service error"}]}"#),
            "Synthetic service error",
        ),
        (status(401), "Zvuk rejected the authentication token"),
        (status(403), "Zvuk HTTP 403"),
        (status(500), "Zvuk HTTP 500"),
        (
            failing(NetError::Network("Synthetic disconnect".into())),
            "Zvuk HTTP transport failed: Network error: Synthetic disconnect",
        ),
    ] {
        let error = mock_client(net)
            .search(&token(), "query", SearchScope::Tracks, None)
            .await
            .unwrap_err();
        let causes = iter::successors(Some(&error as &dyn std::error::Error), |cause| {
            cause.source()
        });
        assert_eq!(
            causes
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(": "),
            expected
        );
        assert!(!format!("{error:?}").contains("Synthetic sensitive body"));
    }
}

/// A reaction goes through the mutation transport alone and succeeds only on
/// the service's confirmation of that exact mutation.
#[kithara::test]
async fn reads_and_reactions_use_their_own_transports_and_a_reaction_needs_its_confirmation() {
    async fn react(mutations: Unimock, liked: bool) -> Result<(), Error> {
        Client::with_transports(Unimock::new(()), mutations, &identity())
            .set_liked(&token(), &TrackId("1000".into()), liked)
            .await
    }
    let reads = Client::with_transports(
        reply(include_str!("../../tests/fixtures/search.json")),
        Unimock::new(()),
        &identity(),
    );
    let SearchResults::Tracks(page) = reads
        .search(&token(), "needle", SearchScope::Tracks, None)
        .await
        .unwrap()
    else {
        panic!("track scope returned another result type");
    };
    assert_eq!(page.items.len(), 5);
    let like = Unimock::new(
        NetMock::post_bytes
            .next_call(matching!((_, request, _) if String::from_utf8_lossy(request).contains(r#"addItem(id: \"1000\""#)))
            .returns(Ok(Bytes::from_static(
                br#"{"data":{"collection":{"addItem":null}}}"#,
            ))),
    );
    assert!(react(like, true).await.is_ok());
    let unlike = Unimock::new(
        NetMock::post_bytes
            .next_call(matching!((_, request, _) if String::from_utf8_lossy(request).contains(r#"removeItem(id: \"1000\""#)))
            .returns(Ok(Bytes::from_static(
                br#"{"data":{"collection":{"removeItem":null}}}"#,
            ))),
    );
    assert!(react(unlike, false).await.is_ok());
    assert!(matches!(
        react(reply(r#"{"data":{"collection":{}}}"#), true).await,
        Err(Error::Protocol(_))
    ));
}

/// A reaction whose reply is lost is sent once, while a lost read is resent
/// by the transport's retries.
#[kithara::test(tokio, timeout(Long))]
async fn a_lost_reaction_is_sent_once_and_a_lost_read_is_resent() {
    let requests = Arc::new(AtomicU32::new(0));
    let counted = Arc::clone(&requests);
    let server = TestHttpServer::new(Router::new().fallback(move || {
        counted.fetch_add(1, Ordering::SeqCst);
        async { StatusCode::SERVICE_UNAVAILABLE }
    }))
    .await;
    let options = NetOptions::builder()
        .retry_policy(
            RetryPolicy::builder()
                .max_retries(2)
                .base_delay(Duration::from_millis(1))
                .build(),
        )
        .build();
    let mut client = Client::new(
        HttpClient::new(options, pools(), cancel_token()),
        &identity(),
    );
    client.endpoint = server.url("/");

    assert!(
        client
            .set_liked(&token(), &TrackId("1000".into()), true)
            .await
            .is_err()
    );
    assert_eq!(requests.swap(0, Ordering::SeqCst), 1);
    assert!(
        client
            .search(&token(), "query", SearchScope::Tracks, None)
            .await
            .is_err()
    );
    assert!(requests.load(Ordering::SeqCst) > 1);
}

#[kithara::test]
#[case::unauthorized(401, kithara_app_library::SourceFault::AuthExpired)]
#[case::unavailable(
    404,
    kithara_app_library::SourceFault::Refused(kithara_app_library::RefusalReason::Unavailable)
)]
#[case::rate_limited(429, kithara_app_library::SourceFault::RateLimited { retry_after_secs: None })]
#[case::outage(
    503,
    kithara_app_library::SourceFault::Refused(kithara_app_library::RefusalReason::ServiceRefused)
)]
async fn http_failures_keep_their_source_fault(
    #[case] status: u16,
    #[case] fault: kithara_app_library::SourceFault,
) {
    let client = mock_client(failing(NetError::Status {
        status: NonZeroU16::new(status).expect("test status is nonzero"),
        url: None,
        body: None,
        retry_after_secs: None,
    }));
    let error = client
        .search(&token(), "test", SearchScope::Tracks, None)
        .await
        .unwrap_err();
    assert_eq!(kithara_app_library::SourceFault::from(&error), fault);
}

#[kithara::test]
async fn a_disconnected_transport_is_connectivity_without_message_inference() {
    let client = mock_client(failing(NetError::Network("401 expired".to_owned())));
    let error = client
        .search(&token(), "test", SearchScope::Tracks, None)
        .await
        .unwrap_err();
    assert_eq!(
        kithara_app_library::SourceFault::from(&error),
        kithara_app_library::SourceFault::Connectivity
    );
}

#[kithara::test]
#[case::direct_429(false)]
#[case::retry_exhausted_429(true)]
async fn rate_limited_retry_after_propagates_for_direct_and_nested_429(#[case] nested: bool) {
    let base = NetError::Status {
        status: NonZeroU16::new(429).expect("429 is nonzero"),
        url: None,
        body: None,
        retry_after_secs: Some(30),
    };
    let net_error = if nested {
        NetError::RetryExhausted {
            max_retries: 3,
            source: Box::new(base),
        }
    } else {
        base
    };
    let client = mock_client(failing(net_error));
    let error = client
        .search(&token(), "test", SearchScope::Tracks, None)
        .await
        .unwrap_err();
    assert_eq!(
        kithara_app_library::SourceFault::from(&error),
        kithara_app_library::SourceFault::RateLimited {
            retry_after_secs: Some(30),
        }
    );
}
