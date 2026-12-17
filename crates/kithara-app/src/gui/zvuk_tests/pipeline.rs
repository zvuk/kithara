use std::{collections::BTreeMap, convert::Infallible, slice, sync::mpsc};

use ::kithara::{
    decode::DecoderBackend,
    host::HostConfig,
    net::{HttpBody, HttpClient, HttpTransport, NetError, NetOptions},
    platform::{
        CancelToken,
        sync::{Arc, Mutex},
        tokio::{runtime::Builder, task},
    },
    queue::TrackStatus,
    ui::render::{ControlAction, WriteValue},
};
use async_trait::async_trait;
use axum::{
    Json, Router,
    extract::State,
    http::{HeaderMap, Request, Response},
    routing::{get, post},
};
use bytes::Bytes;
use futures::{TryStreamExt, stream};
use keyring_core::mock::Store;
use kithara_app_library::{Context, Environment, Playable, Secrets};
use kithara_app_zvuk::Source;
use kithara_integration_tests::{PrivateTestServer, aes128_encryption, packaged_ladder_encrypted};
use kithara_test_fixtures::SignalAsset;
use kithara_test_utils::{TestTempDir, kithara, off_thread::OffThread};
use serde_json::{Value, json};
use url::Url;

use crate::{
    config::AppConfig, document::Config, gui::rig::Rig, mock::Capture, pools, pools::PoolsSection,
};

const TOKEN: &str = "synthetic-account-token";
const AGENT: &str = "synthetic-ios-agent";
const CIPHER: &str = "synthetic-application-key";
const SP: &str = "synthetic-application-token";

#[derive(Clone, Default)]
struct Requests(Arc<Mutex<Vec<String>>>);

#[derive(Clone)]
struct Catalogue {
    requests: Requests,
    high: Url,
    flac: Url,
}

async fn graphql(
    State(catalogue): State<Catalogue>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Json<Value> {
    assert_eq!(headers["x-auth-token"], TOKEN);
    assert_eq!(headers["user-agent"], AGENT);
    let query = body["query"].as_str().expect("GraphQL operation");
    let operation = query.split_whitespace().nth(1).expect("operation name");
    catalogue.requests.0.lock().push(operation.to_owned());
    let data = match operation {
        "KitharaPlaylists" => {
            json!({"collection": {"playlists": [{"id": "1", "title": "Playlist"}]}})
        }
        "KitharaPlaylist" => json!({"playlists": [{"id": "1", "trackCount": 2, "tracks": [
            {"id": "101", "title": "First", "duration": 12, "artists": [{"title": "Artist"}]},
            {"id": "102", "title": "Second", "duration": 12, "artists": [{"title": "Artist"}]},
        ]}]}),
        "KitharaStreams" => json!({"mediaContents": (["101", "102"].map(|id| json!({
            "id": id,
            "streamV3": {"hls": format!("https://cdn-hls-slicer.zvuk.com/drm2/track/{id}/master.m3u8"), "expire": null},
            "stream": {"high": catalogue.high, "mid": null, "flac": catalogue.flac},
        })))}),
        _ => panic!("unexpected operation {operation}"),
    };
    Json(json!({"data": data}))
}

async fn key(State(catalogue): State<Catalogue>, headers: HeaderMap) -> Bytes {
    assert_eq!(headers["x-auth-token"], TOKEN);
    assert_eq!(headers["x-sp-zv"], SP);
    assert_eq!(headers["user-agent"], AGENT);
    let salt = headers["x-encrypted-key"].to_str().expect("salt");
    assert_eq!(salt.len(), 8);
    assert!(
        salt.bytes()
            .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
    );
    catalogue.requests.0.lock().push("key".to_owned());
    encrypt_key(&format!("{CIPHER}{salt}"))
}

struct Routed<T> {
    inner: T,
    base: Url,
    hls: Url,
}

#[async_trait]
impl<T: HttpTransport> HttpTransport for Routed<T> {
    async fn open(&self, mut request: Request<Bytes>) -> Result<Response<HttpBody>, NetError> {
        let url = Url::parse(&request.uri().to_string()).expect("client URL");
        let target = match url.host_str() {
            Some("zvuk.com") => {
                if url.path().ends_with("/profile") {
                    return Ok(Response::new(Box::pin(stream::once(async {
                        Ok(Bytes::from_static(
                            br#"{"result":{"profile":{"name":"Listener"}}}"#,
                        ))
                    }))));
                }
                assert_eq!(url.path(), "/api/v1/graphql/");
                self.base.join(url.path()).expect("local GraphQL")
            }
            Some("cdn-hls-slicer.zvuk.com") => {
                assert_eq!(request.headers()["x-sp-zv"], SP);
                assert_eq!(request.headers()["user-agent"], AGENT);
                if url.path().ends_with("key.bin") {
                    self.base.join("/key.bin").expect("fixture key URL")
                } else if url.path().ends_with("master.m3u8") {
                    assert!(!request.headers().contains_key("x-auth-token"));
                    self.hls.clone()
                } else {
                    assert!(!request.headers().contains_key("x-auth-token"));
                    let relative = url.path().splitn(5, '/').nth(4).expect("HLS child path");
                    Url::parse(&format!(
                        "{}/{relative}",
                        self.hls.as_str().trim_end_matches(".m3u8")
                    ))
                    .expect("fixture child URL")
                }
            }
            _ => {
                assert_eq!(url.origin(), self.base.origin(), "fixture origin only");
                url
            }
        };
        *request.uri_mut() = target.as_str().parse().expect("fixture URI");
        let mut response = self.inner.open(request).await?;
        if target.path().ends_with(".m3u8") || target.path().contains(".m3u8/") {
            let body = TryStreamExt::try_collect::<Vec<_>>(response.into_body()).await?;
            let text = String::from_utf8(body.concat()).expect("playlist UTF-8");
            // Relative children retain the production origin so key policy matching stays load-bearing.
            let token = self
                .hls
                .path_segments()
                .expect("the HLS fixture has a path")
                .next_back()
                .expect("the HLS fixture names its token")
                .trim_end_matches(".m3u8");
            let text = text.replace(&format!("{token}/"), "");
            response = Response::new(Box::pin(stream::once(async { Ok(Bytes::from(text)) })));
        }
        Ok(response)
    }
}

fn encrypt_key(seed: &str) -> Bytes {
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    for byte in seed.bytes() {
        hash = (hash ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3);
    }
    let mut state = hash.wrapping_add(0x9e37_79b9_7f4a_7c15);
    state = (state ^ (state >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    state = (state ^ (state >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    state ^= state >> 31;
    let encryption = aes128_encryption();
    let key: Vec<_> = (0..16)
        .map(|i| {
            u8::from_str_radix(&encryption.key_hex[i * 2..i * 2 + 2], 16)
                .expect("fixture key is hex")
        })
        .collect();
    let mut wire = Vec::new();
    for (index, plain) in key.into_iter().enumerate() {
        state ^= index as u64;
        state ^= state >> 12;
        state ^= state << 25;
        state ^= state >> 27;
        state = state.wrapping_mul(0x2545_f491_4f6c_dd1d);
        let byte = plain
            .wrapping_add(state.to_be_bytes()[0])
            .rotate_left(u32::from(state.to_le_bytes()[0] & 7));
        wire.push(byte);
        state ^= u64::from(byte);
    }
    Bytes::from(wire)
}

pub(super) fn rows(rig: &Rig) -> Vec<BTreeMap<String, String>> {
    let source = rig
        .ui
        .library
        .source(rig.ui.library.index_of("zvuk").expect("mounted Zvuk"))
        .expect("the registered source is mounted");
    source
        .rows(None)
        .iter()
        .filter_map(|row| row.drag().cloned())
        .collect()
}

fn select_playlist(rig: &mut Rig) {
    let row = rig
        .ui
        .library
        .tree()
        .iter()
        .position(|row| row.label == "Zvuk")
        .expect("Zvuk tree node");
    assert_eq!(rig.ui.library.tree()[row].expanded, Some(true));
    let row = rig
        .ui
        .library
        .tree()
        .iter()
        .position(|row| row.label == "Playlists")
        .expect("playlists node");
    rig.ui.library.toggle(row);
    rig.until("account and playlists", Rig::DEADLINE, Rig::frame, |rig| {
        rig.ui
            .library
            .tree()
            .iter()
            .any(|row| row.label == "Playlist")
    });
    let row = rig
        .ui
        .library
        .tree()
        .iter()
        .position(|row| row.label == "Playlist")
        .expect("the listed playlist has a tree row");
    rig.ui.library.select(row);
    rig.until("resolved playlist", Rig::DEADLINE, Rig::frame, |rig| {
        rows(rig).len() == 2
            && rows(rig)
                .iter()
                .all(|row| Playable::try_from(row.clone()).is_ok())
    });
}

fn sounding(rig: &mut Rig, deck: usize) {
    rig.until(
        "catalogue audio reaches the host",
        Rig::DEADLINE,
        Rig::frame,
        |rig| {
            rig.queues[deck]
                .playback_view()
                .position
                .is_some_and(|p| p > 0.1)
        },
    );
    let mut capture = Capture::default();
    crate::engine::mock::render_into(rig, 1024, &mut capture);
    assert!(
        capture.samples().iter().any(|sample| sample.abs() > 0.001),
        "audible output"
    );
}

#[kithara::test(native, tokio, timeout(Long))]
#[case::native(platform = [default, apple], DecoderBackend::default())]
#[case::software(platform = apple, DecoderBackend::Symphonia)]
async fn playlist_account_drm_decks_and_quality_share_the_app_pipeline(
    #[case] backend: DecoderBackend,
) {
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    kithara_integration_tests::apple_warmup::warm_if_apple(backend);
    let server = PrivateTestServer::start().await;
    let helper = server.helper();
    let hls = helper
        .create_hls(packaged_ladder_encrypted())
        .await
        .unwrap();
    let requests = Requests::default();
    let catalogue = Catalogue {
        requests: requests.clone(),
        high: helper.streamhq(SignalAsset::MP3_SINE880_30S),
        flac: helper.signal(SignalAsset::FLAC_SINE440_60S),
    };
    let routes = Router::new()
        .route("/api/v1/graphql/", post(graphql))
        .route("/key.bin", get(key))
        .with_state(catalogue);
    let transport = Routed {
        inner: helper.modeled_transport(routes),
        base: helper.base_url().clone(),
        hls: hls.master_url(),
    };
    let rig = OffThread::spawn("zvuk-app", move || {
        let runtime = Builder::new_multi_thread()
            .worker_threads(2)
            .max_blocking_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let (release, held) = mpsc::channel();
        let barrier = task::spawn_blocking_on(runtime.handle(), move || {
            held.recv().expect("release account restoration");
        });
        let cache = TestTempDir::new();
        let path = cache.path().join("app.yaml");
        std::fs::write(
            &path,
            format!(
                r#"
playlist: {{tracks: []}}
assets_store: {{backend: {{kind: memory}}}}
audio:
  decoder:
    backend: {backend}
queue:
  settings:
    crossfade:
      duration: {{ unit: seconds, value: 0.0 }}
drm:
  providers:
    - name: synthetic-zvuk
      domains: [zvuk.com, "*.zvuk.com"]
      cipher_key: {CIPHER}
      headers:
        User-Agent: {AGENT}
        X-SP-ZV: {SP}
sources:
  zvuk: {{user_agent: {AGENT}}}
"#
            ),
        )
        .unwrap();
        let document = Config::load(Some(&path), None).unwrap();
        let shutdown = CancelToken::root();
        let pools = pools::build(&PoolsSection::default()).unwrap();
        let net =
            HttpClient::new_with_transport(NetOptions::default(), transport, shutdown.child());
        let secrets = Secrets::new(Store::new());
        secrets.set("zvuk", TOKEN).unwrap();
        let environment = Environment::new(runtime.handle().clone(), net.clone(), secrets);
        let entry = serde_yaml_ng::from_str(&format!("user_agent: {AGENT}")).unwrap();
        let registration =
            (Source::FACTORY.register)(&environment, Context::new(shutdown.child(), entry))
                .unwrap();
        let grant = registration.granted().unwrap().clone();
        assert!(grant.token().is_none(), "account restore is still queued");
        let config = AppConfig::assemble()
            .document(&document)
            .pools(pools)
            .net(net)
            .grants(slice::from_ref(&grant))
            .shutdown(shutdown)
            .runtime(runtime.handle().clone())
            .call()
            .unwrap();
        let key = Url::parse("https://cdn-hls-slicer.zvuk.com/drm2/track/101/key.bin").unwrap();
        assert!(
            !config
                .drm
                .registry()
                .prepare(&key)
                .unwrap()
                .headers
                .contains_key("X-Auth-Token")
        );
        release.send(()).unwrap();
        drop(barrier);
        let host = pools::host(HostConfig::offline(config.worker.pools().clone()).build()).unwrap();
        let rig = Rig::configured(runtime, &config, vec![registration], host);
        Ok::<_, Infallible>(rig)
    })
    .await
    .unwrap();
    rig.call(|rig| {
        select_playlist(rig);
        let initial = rows(rig);
        for (index, letter) in [(0, "a"), (1, "b")] {
            let expected = Playable::try_from(initial[index].clone()).unwrap();
            rig.send(
                &format!("deck-{letter}/drop"),
                ControlAction::Record(initial[index].clone()),
            );
            assert_eq!(rig.pump().len(), 1);
            rig.until(
                "dropped track becomes current",
                Rig::DEADLINE,
                Rig::frame,
                |rig| {
                    rig.queues[index].current().is_some_and(|track| {
                        track.url.as_deref() == Some(expected.source.as_str())
                            && track.status == TrackStatus::Consumed
                    })
                },
            );
            sounding(rig, index);
        }
        for row in ["variant-0", "auto", "variant-1", "auto"] {
            let previous = rig.queues[0].current().unwrap().id;
            rig.send("deck-a/stream/cell", ControlAction::Activate);
            rig.send(
                &format!("deck-a/stream/{row}/pick"),
                ControlAction::Activate,
            );
            assert_eq!(rig.apply().len(), 1, "{row} sends its quality command");
            rig.until(
                "quality source accepted",
                Rig::DEADLINE,
                Rig::frame,
                |rig| {
                    let track = rig.queues[0].current().unwrap();
                    assert_eq!(track.id, previous);
                    !track.source_changing
                        && !track.source_failed
                        && rig.flag(&format!(
                            "deck.stream.variant_active@deck=a,variant={}",
                            row.strip_prefix("variant-").unwrap_or(row)
                        ))
                },
            );
            sounding(rig, 0);
        }
        rig.ui
            .library
            .write("zvuk", "adaptive_streaming", &WriteValue::Trigger);
        let manual = Playable::try_from(rows(rig)[0].clone()).unwrap();
        assert!(manual.source.contains("streamhq"));
        rig.ui
            .library
            .write("zvuk", "adaptive_streaming", &WriteValue::Trigger);
        let adaptive = Playable::try_from(rows(rig)[0].clone()).unwrap();
        assert!(adaptive.source.contains("/drm2/"));
        rig.send("deck-a/drop", ControlAction::Record(initial[1].clone()));
        rig.pump();
        let expected = Playable::try_from(initial[1].clone()).unwrap();
        rig.until(
            "second playlist track replaces the first",
            Rig::DEADLINE,
            Rig::frame,
            |rig| {
                rig.queues[0].current().is_some_and(|track| {
                    track.url.as_deref() == Some(expected.source.as_str())
                        && track.status == TrackStatus::Consumed
                })
            },
        );
        sounding(rig, 0);
    })
    .await;
    rig.close().await;
    let seen = requests.0.lock();
    for operation in [
        "KitharaPlaylists",
        "KitharaPlaylist",
        "KitharaStreams",
        "key",
    ] {
        assert!(
            seen.iter().any(|seen| seen == operation),
            "missing {operation}"
        );
    }
    drop(seen);
}
