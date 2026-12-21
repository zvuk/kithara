#![cfg(not(target_arch = "wasm32"))]

use kithara::{
    abr::AbrMode,
    assets::{AssetStore, StorageBackend},
    download::{Downloader, DownloaderConfig, DownloaderEvent},
    hls::HlsConfigPatch,
    net::{HttpClient, NetOptions, RetryPolicy},
    platform::{
        CancelToken,
        sync::Arc,
        time::{self, Duration},
    },
    play::{ResourceConfig, ResourceSrc},
    queue::{QueueControl, TrackSource, Transition},
};
use kithara_integration_tests::{
    Content, Delivery, FixtureBehavior, PrivateTestServer,
    bufpool_ext::{TestPools, pools},
    event::TestEvent,
    kithara,
    offline::{QueueTicker, open_paced_queue},
    test_server::{BehaviorHandle, NetworkMode},
    waits::{wait_for_event, wait_for_loader_done_event, wait_for_position_event},
};
use kithara_test_fixtures::hls::long_plain;
use kithara_test_utils::{TestTempDir, temp_dir, wait_until};

fn hls_look_ahead(bytes: u64) -> HlsConfigPatch {
    let mut patch = HlsConfigPatch::default();
    patch.look_ahead_bytes = Some(bytes);
    patch
}

/// Core resumes playback on its own after connectivity returns. This test
/// guards that contract; staying offline pins playback at starvation.
///
/// The `hls/` fixture has 37 segments (222 s, ~50 KiB each), exceeding
/// look-ahead so outages happen mid-playback. The narrow window drains fast
/// enough to avoid timeouts; 256 KiB outlasted waits in ~1 of 5 runs.
const LOOK_AHEAD_BYTES: u64 = 64 * 1024;
/// Wide enough that an outage catches several fetches mid-body, which is
/// what a device does and what the narrow window above deliberately avoids.
const PACED_LOOK_AHEAD_BYTES: u64 = 1024 * 1024;
const MIN_RESUME_PROGRESS_SECS: f64 = 1.0;
struct NetworkRestore<'a>(&'a PrivateTestServer);

impl Drop for NetworkRestore<'_> {
    fn drop(&mut self) {
        self.0.set_network_mode(NetworkMode::Online);
    }
}

#[kithara::test(tokio, multi_thread, flash(false), timeout(Heavy))]
async fn playback_resumes_after_network_returns(
    temp_dir: TestTempDir,
    #[future(awt)] offline_source: (PrivateTestServer, String),
) {
    // A private server: this test takes the network down, and the switch covers
    // every data route on whichever server it runs against.
    let (server, url) = offline_source;
    resumes_after_outage(
        temp_dir,
        &server,
        url,
        LOOK_AHEAD_BYTES,
        NetworkMode::Unavailable,
        None,
        &[],
    )
    .await;
}

/// Same contract using the error class a device produces in airplane mode.
///
/// [`playback_resumes_after_network_returns`] returns HTTP `503`. Airplane
/// mode has no server, so fetches fail with `NetError::Network` or `Timeout`.
/// Both errors are transient, so playback must resume either way.
#[kithara::test(tokio, multi_thread, flash(false), timeout(Heavy))]
async fn playback_resumes_after_transport_failure(
    temp_dir: TestTempDir,
    #[future(awt)] offline_source: (PrivateTestServer, String),
) {
    let (server, url) = offline_source;
    resumes_after_outage(
        temp_dir,
        &server,
        url,
        LOOK_AHEAD_BYTES,
        NetworkMode::TransportFailure,
        None,
        &[],
    )
    .await;
}

/// Same contract with paced segments and look-ahead for parallel fetches.
///
/// [`playback_resumes_after_network_returns`] uses loopback and 64 KiB, leaving
/// one fetch in flight that retries after recovery. Wider device windows leave
/// partial bodies open during outages, which permanently stranded playback on
/// iOS.
#[kithara::test(tokio, multi_thread, flash(false), timeout(Heavy))]
async fn playback_resumes_after_network_returns_with_paced_segments(
    temp_dir: TestTempDir,
    #[future(awt)] paced_source: (PrivateTestServer, String, Vec<BehaviorHandle>),
) {
    let (server, url, gates) = paced_source;
    resumes_after_outage(
        temp_dir,
        &server,
        url,
        PACED_LOOK_AHEAD_BYTES,
        NetworkMode::Unavailable,
        None,
        &gates,
    )
    .await;
}

/// A seek during an outage must not prevent track recovery.
///
/// Models dragging the playhead past the buffered window while offline. Every
/// needed segment fails immediately. When connectivity returns, playback must
/// resume without another seek or track switch.
#[kithara::test(tokio, multi_thread, flash(false), timeout(Heavy))]
async fn playback_resumes_after_seek_during_outage(
    temp_dir: TestTempDir,
    #[future(awt)] paced_source: (PrivateTestServer, String, Vec<BehaviorHandle>),
) {
    /// Far enough past the buffered window that the landing segment has to be
    /// fetched, which during an outage means fetched and failed.
    const SEEK_AHEAD_SECS: f64 = 30.0;

    let (server, url, gates) = paced_source;
    resumes_after_outage(
        temp_dir,
        &server,
        url,
        PACED_LOOK_AHEAD_BYTES,
        NetworkMode::TransportFailure,
        Some(SEEK_AHEAD_SECS),
        &gates,
    )
    .await;
}

/// Hold later media bodies after their first bytes, leaving initial decoder
/// preparation immediate and the outage ordering controlled by the test.
fn paced_master(server: &PrivateTestServer) -> (String, Vec<BehaviorHandle>) {
    const SEGMENT_PREFIX_BYTES: usize = 3 * 1024;

    const VARIANT: &str = "index-slq-a1.m3u8";
    const INITIALIZATION: &str = "init-slq-a1.mp4";
    const PLAYLIST_TYPE: Option<&'static str> = Some("application/vnd.apple.mpegurl");

    let bundle = long_plain();
    let playlist_resource = bundle
        .get(&format!("/hls/{VARIANT}"))
        .expect("generated HLS variant");
    let playlist = std::fs::read_to_string(playlist_resource.path())
        .expect("read the generated packaged variant");

    let mut rewritten = Vec::new();
    let mut gates = Vec::new();
    let mut segment = 0;
    for line in playlist.split('\n') {
        if line.starts_with("#EXT-X-MAP:") {
            let init = server.helper().asset(&format!("hls/{INITIALIZATION}"));
            rewritten.push(line.replace(INITIALIZATION, init.as_str()));
        } else if !line.is_empty() && !line.starts_with('#') {
            let resource = bundle
                .get(&format!("/hls/{line}"))
                .expect("generated HLS segment");
            let bytes = std::fs::read(resource.path()).expect("read a generated packaged segment");
            let handle = server.helper().register_behavior(FixtureBehavior {
                content: Content::StaticBytes {
                    bytes: Arc::new(bytes),
                    content_type: None,
                },
                delivery: if segment < 2 {
                    Delivery::Range
                } else {
                    Delivery::Gated {
                        after_bytes: SEGMENT_PREFIX_BYTES,
                    }
                },
            });
            rewritten.push(handle.child_url(line).to_string());
            if segment >= 2 {
                gates.push(handle);
            }
            segment += 1;
        } else {
            rewritten.push(line.to_string());
        }
    }

    let media = server.helper().register_behavior(FixtureBehavior {
        content: Content::StaticBytes {
            bytes: Arc::new(rewritten.join("\n").into_bytes()),
            content_type: PLAYLIST_TYPE,
        },
        delivery: Delivery::Normal,
    });
    let master = format!(
        "#EXTM3U\n#EXT-X-STREAM-INF:PROGRAM-ID=1,BANDWIDTH=66005,CODECS=\"mp4a.40.2\"\n{}\n",
        media.child_url(VARIANT)
    );
    let handle = server.helper().register_behavior(FixtureBehavior {
        content: Content::StaticBytes {
            bytes: Arc::new(master.into_bytes()),
            content_type: PLAYLIST_TYPE,
        },
        delivery: Delivery::Normal,
    });
    (handle.child_url("master.m3u8").to_string(), gates)
}

/// Wait until playback stops advancing and return that position.
///
/// `AudioEvent::UnderrunStarted` cannot be used here. A terminal read error
/// skips underrun bookkeeping, so a stranded track never emits it. A stalled
/// position is observable either way.
async fn wait_for_stalled_position(
    queue: &QueueControl<TestPools>,
    timeout: Duration,
) -> Result<f64, String> {
    /// Below one PCM callback's worth of media time: real playback advances by
    /// far more between polls, so this separates "stopped" from "slow".
    const PROGRESS_EPSILON_SECS: f64 = 0.01;
    const POLL: Duration = Duration::from_millis(200);
    /// Two seconds of stillness. A single unchanged pair can straddle one
    /// scheduling gap; a run of them cannot.
    const STILL_POLLS: u32 = 10;

    let polls = (timeout.as_millis() / POLL.as_millis()).max(1);
    let mut furthest = queue.position_seconds().unwrap_or(0.0);
    let mut still = 0;
    for _ in 0..polls {
        time::sleep(POLL).await;
        let now = queue.position_seconds().unwrap_or(0.0);
        if now > furthest + PROGRESS_EPSILON_SECS {
            furthest = now;
            still = 0;
        } else {
            still += 1;
            if still >= STILL_POLLS {
                return Ok(furthest);
            }
        }
    }
    Err(format!(
        "playback kept advancing for {timeout:?}, reaching {furthest:.3}s"
    ))
}

async fn resumes_after_outage(
    temp_dir: TestTempDir,
    server: &PrivateTestServer,
    url: String,
    look_ahead_bytes: u64,
    outage: NetworkMode,
    seek_ahead: Option<f64>,
    gates: &[BehaviorHandle],
) {
    const PLAY_BEFORE_OUTAGE_SECS: f64 = 1.0;

    let pools = pools();
    let net = NetOptions::builder()
        .inactivity_timeout(Duration::from_millis(500))
        .retry_policy(
            RetryPolicy::builder()
                .max_retries(3)
                .base_delay(Duration::from_millis(10))
                .max_delay(Duration::from_millis(200))
                .build(),
        )
        .build();
    let downloader = Downloader::new(
        DownloaderConfig::for_client(HttpClient::new(net, pools.clone(), CancelToken::never()))
            .runtime(kithara::platform::tokio::runtime::Handle::current())
            .build(),
    );
    let store = AssetStore::builder(pools.clone())
        .backend(StorageBackend::Disk {
            root: temp_dir.path().into(),
        })
        .build();
    let queue = open_paced_queue(pools, store.clone()).await;
    let cfg = ResourceConfig::for_src(ResourceSrc::parse(url.as_str()).expect("valid HLS URL"))
        .downloader(downloader)
        .initial_abr_mode(AbrMode::manual(0))
        .hls(hls_look_ahead(look_ahead_bytes))
        .store(store)
        .build();

    let mut ticker = QueueTicker::spawn(queue.control(), Duration::from_millis(20));
    let mut rx = queue.subscribe();
    let id = queue
        .run(move |q| q.append(TrackSource::Config(Box::new(cfg))))
        .await
        .expect("append offline-resume track");
    queue
        .run(move |q| q.select(id, Transition::None))
        .await
        .expect("select HLS track");
    wait_for_loader_done_event(&mut rx, &queue, id, Duration::from_secs(30))
        .await
        .unwrap_or_else(|error| panic!("precondition: {error}"));
    queue.run(move |q| q.play()).await;

    let before_outage = wait_for_position_event(
        &mut rx,
        &queue,
        PLAY_BEFORE_OUTAGE_SECS,
        Duration::from_secs(30),
    )
    .await
    .unwrap_or_else(|error| panic!("precondition: {error}"));

    if !gates.is_empty() {
        wait_until(
            Duration::from_secs(1),
            "multiple partial segment bodies",
            || gates.iter().filter(|gate| gate.body_pending() > 0).count() >= 2,
        )
        .await
        .expect("the outage catches multiple segment bodies after their prefixes");
    }
    server.set_network_mode(outage);
    let _network_restore = NetworkRestore(&server);
    for gate in gates {
        gate.release_body();
    }
    wait_for_event(
        &mut rx,
        "a segment fetch observing the offline server",
        |event| {
            matches!(
                event,
                TestEvent::Downloader(
                    DownloaderEvent::FirstByte { status: 503, .. }
                        | DownloaderEvent::RequestFailed { .. }
                        | DownloaderEvent::RetryExhausted { .. }
                )
            )
        },
        Duration::from_secs(30),
    )
    .await
    .unwrap_or_else(|error| {
        panic!(
            "precondition: {error}; the look-ahead window never needed a further \
             segment, so no outage was ever observed"
        )
    });

    // The seek belongs here: the outage is already observed, so the segments the
    // new position needs are asked for with the network down.
    let seek_target = if let Some(ahead) = seek_ahead {
        let target = queue.position_seconds().unwrap_or(0.0) + ahead;
        queue
            .run(move |q| q.seek(target))
            .await
            .expect("seek during an outage must be accepted");
        Some(target)
    } else {
        None
    };

    // Resumption is only meaningful once playback has genuinely run dry.
    // Without this the buffered look-ahead carries the position past the
    // resume target on its own and the assertion below passes vacuously.
    let starved_at = wait_for_stalled_position(&queue, Duration::from_secs(60))
        .await
        .unwrap_or_else(|error| {
            panic!(
                "precondition: {error}; the buffer never ran dry while the network was \
                 down, so there was nothing for the recovery to resume from"
            )
        });
    server.set_network_mode(NetworkMode::Online);

    // After a seek the position the outage left behind says nothing about where
    // playback must continue: the landing point does.
    let resume_target = seek_target.unwrap_or(starved_at) + MIN_RESUME_PROGRESS_SECS;
    let resumed_at =
        wait_for_position_event(&mut rx, &queue, resume_target, Duration::from_secs(30))
            .await
            .unwrap_or_else(|error| {
                panic!(
                    "connectivity returned after starving at {starved_at:.3}s (outage began at {before_outage:.3}s), but \
                 playback never reached {resume_target:.3}s: {error}"
                )
            });
    assert!(
        resumed_at >= resume_target,
        "playback stayed at {resumed_at:.3}s after the network returned \
         (starved at {starved_at:.3}s, outage began at {before_outage:.3}s)"
    );

    queue.run(|q| q.clear()).await.expect("the queue clears");
    ticker.stop().await;
    queue.close().await;
}

#[kithara::fixture]
async fn offline_source() -> (PrivateTestServer, String) {
    let server = PrivateTestServer::start().await;
    let url = server.helper().asset("hls/master.m3u8").to_string();
    (server, url)
}

#[kithara::fixture]
async fn paced_source() -> (PrivateTestServer, String, Vec<BehaviorHandle>) {
    let server = PrivateTestServer::start().await;
    let (url, gates) = paced_master(&server);
    (server, url, gates)
}
