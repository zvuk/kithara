#![cfg(not(target_arch = "wasm32"))]

use std::{collections::HashSet, num::NonZeroU32};

use kithara::{
    abr::{AbrEvent, AbrMode},
    assets::{AssetStore, StorageBackend},
    audio::AudioEvent,
    download::{Downloader, DownloaderConfig, DownloaderEvent},
    events::{EventBus, EventReceiver, ScopeLabel, TrackId},
    hls::HlsConfigPatch,
    host::{HostConfig, HostSettings, Tap},
    net::{NetError, NetOptions, RetryPolicy},
    platform::{
        CancelToken,
        sync::Arc,
        time::{Duration, timeout},
    },
    play::{ResourceConfig, ResourceSrc},
    queue::{AdvanceReason, Queue, QueueConfig, QueueControl, QueueEvent, TrackSource, Transition},
};
use kithara_integration_tests::{
    Content, CreatedHls, Delivery, FixtureBehavior, HlsFixtureBuilder, PrivateTestServer, abr_fast,
    auto,
    bufpool_ext::pools,
    event::TestEvent,
    kithara,
    offline::{OfflineQueue, QueueTicker, assert_playhead_tracks_renderer, audio_clock_pace},
    test_server::{NetworkMode, SegmentGateHandle},
    waits::{wait_for_event, wait_for_loader_done_event},
};
use kithara_test_fixtures::{
    fixtures::tone_mp3,
    signal::{SAW_PERIOD, deinterleave_left, goertzel_magnitude},
};
use kithara_test_utils::{TestTempDir, temp_dir, wait_until};
use url::Url;

async fn wait_for_target_position(
    events: &mut EventReceiver<TestEvent>,
    target: TrackId,
    min_secs: f64,
    deadline: Duration,
) -> Result<f64, String> {
    timeout(deadline, async {
        loop {
            let envelope = events
                .recv()
                .await
                .map_err(|error| format!("target {target:?} progress observer failed: {error}"))?;
            if envelope.meta.track != Some(target) {
                continue;
            }
            if let TestEvent::Audio(AudioEvent::PlaybackProgress { position_ms, .. }) =
                envelope.event
            {
                let position = Duration::from_millis(position_ms).as_secs_f64();
                if position >= min_secs {
                    return Ok(position);
                }
            }
        }
    })
    .await
    .map_err(|_| format!("target {target:?} did not reach {min_secs}s in {deadline:?}"))?
}

#[kithara::test(tokio)]
async fn replay_progress_ignores_other_tracks() {
    let bus = EventBus::new(8);
    let mut events = bus.subscribe::<TestEvent>();
    let target = TrackId::allocate();
    for (track, position_ms) in [(TrackId::allocate(), 9_000), (target, 2_000)] {
        bus.scoped_labeled(ScopeLabel {
            track: Some(track),
            ..ScopeLabel::default()
        })
        .publish(AudioEvent::PlaybackProgress {
            position_ms,
            total_ms: None,
            buffered_ms: None,
        });
    }
    assert_eq!(
        wait_for_target_position(&mut events, target, 1.0, Duration::from_secs(1)).await,
        Ok(2.0)
    );
}

#[kithara::test(tokio)]
async fn replay_progress_rejects_lagged_observers() {
    let bus = EventBus::new(1);
    let mut events = bus.subscribe::<TestEvent>();
    let target = TrackId::allocate();
    let source = bus.scoped_labeled(ScopeLabel {
        track: Some(target),
        ..ScopeLabel::default()
    });
    for position_ms in [1_000, 2_000] {
        source.publish(AudioEvent::PlaybackProgress {
            position_ms,
            total_ms: None,
            buffered_ms: None,
        });
    }
    assert!(
        wait_for_target_position(&mut events, target, 1.0, Duration::from_secs(1))
            .await
            .is_err()
    );
}

fn hls_look_ahead(bytes: u64) -> HlsConfigPatch {
    let mut patch = HlsConfigPatch::default();
    patch.look_ahead_bytes = Some(bytes);
    patch
}

// The track must outlast the look-ahead, so the outage reaches an uncached segment.
const VARIANT_SEGMENTS: usize = 24;
const SEGMENT_SECS: f64 = 3.0;
// One AAC segment fits; prefetch cannot hide the failing tail in a fully cached track.
const LOOK_AHEAD_BYTES: u64 = 64 * 1024;
const SAMPLE_RATE: u32 = 44_100;
const PLAY_BEFORE_FAILURE_SECS: f64 = 1.0;
const MIN_RECOVERY_PROGRESS_SECS: f64 = 5.0;
// A skipped segment is a 3 s jump; consecutive progress reports sit far below this.
const MAX_PROGRESS_STEP_MS: u64 = 1_500;

struct Sources {
    server: PrivateTestServer,
    target: CreatedHls,
    next: Url,
    fetches: [SegmentGateHandle; 2],
}

struct NetworkRestore<'a>(&'a PrivateTestServer);

impl Drop for NetworkRestore<'_> {
    fn drop(&mut self) {
        self.0.set_network_mode(NetworkMode::Online);
    }
}

/// Real HTTP retry and inactivity timers share the wall clock with the paced host.
#[kithara::test(tokio, multi_thread, flash(false), timeout(Heavy))]
#[case::manual(false, NetworkMode::Unavailable)]
#[case::auto_http(true, NetworkMode::Unavailable)]
#[case::auto_transport(true, NetworkMode::TransportFailure)]
async fn transient_failure_does_not_kill_the_track(
    #[case] adaptive: bool,
    #[case] outage: NetworkMode,
    temp_dir: TestTempDir,
    #[future(awt)] transient_sources: Sources,
) {
    let Sources {
        server,
        target,
        next: fallback_url,
        fetches,
    } = transient_sources;
    let target_url = target.master_url();
    let failed_segment = target.segment_url(0, 1);
    let fetch = &fetches[0];

    let pools = pools();
    let retry = RetryPolicy::builder()
        .max_retries(3)
        .base_delay(Duration::from_millis(10))
        .max_delay(Duration::from_millis(200))
        .build();
    let net = if adaptive {
        NetOptions::builder().retry_policy(retry).build()
    } else {
        NetOptions::builder()
            .inactivity_timeout(Duration::from_millis(500))
            .retry_policy(retry)
            .build()
    };
    let downloader = Downloader::new(
        DownloaderConfig::for_client(server.helper().modeled_client(net, CancelToken::never()))
            .runtime(kithara::platform::tokio::runtime::Handle::current())
            .abr_settings(abr_fast())
            .build(),
    );
    let store = AssetStore::builder(pools.clone())
        .backend(StorageBackend::Disk {
            root: temp_dir.path().into(),
        })
        .build();
    let player = kithara::play::ResourcePrep::builder()
        .worker(kithara::play::PlayWorker::new(
            kithara::play::PlayWorkerConfig::builder(pools.clone()).build(),
        ))
        .build();
    let host = HostConfig::offline(pools)
        .settings(
            HostSettings::builder()
                .sample_rate(NonZeroU32::new(SAMPLE_RATE).expect("sample rate"))
                .build(),
        )
        .build();
    let pace = audio_clock_pace(&host);
    let queue = OfflineQueue::paced(
        host,
        Queue::new(
            QueueConfig::builder()
                .prep(player)
                .store(store.clone())
                .build(),
        ),
        pace,
    )
    .await
    .expect("create product offline queue");

    let mut rx = queue.subscribe();
    let mut fetch_events = queue.subscribe();
    let target_downloader = downloader.clone();
    let target_store = store.clone();
    let target = queue
        .run(move |q| {
            q.append(TrackSource::Config(Box::new(
                ResourceConfig::for_src(
                    ResourceSrc::parse(target_url.as_str()).expect("valid HLS URL"),
                )
                .downloader(target_downloader)
                .initial_abr_mode(if adaptive {
                    auto(0)
                } else {
                    AbrMode::manual(0)
                })
                .hls(hls_look_ahead(LOOK_AHEAD_BYTES))
                .store(target_store)
                .build(),
            )))
        })
        .await
        .expect("append target track");
    // A next track is what an auto-skip would move to. Without it the queue
    // has nowhere to go and the regression could not show itself.
    let fallback = queue
        .run(move |q| {
            q.append(TrackSource::Config(Box::new(
                ResourceConfig::for_src(
                    ResourceSrc::parse(fallback_url.as_str()).expect("valid fallback URL"),
                )
                .downloader(downloader)
                .store(store)
                .build(),
            )))
        })
        .await
        .expect("append fallback track");

    let mut ticker = QueueTicker::spawn(queue.control(), Duration::from_millis(20));
    queue
        .run(move |q| q.select(target, Transition::None))
        .await
        .expect("select target track");
    wait_for_loader_done_event(&mut rx, &queue, target, Duration::from_secs(30))
        .await
        .unwrap_or_else(|error| panic!("precondition: target load failed: {error}"));
    queue.run(QueueControl::play).await;

    let before_failure = wait_for_target_position(
        &mut rx,
        target,
        PLAY_BEFORE_FAILURE_SECS,
        Duration::from_secs(30),
    )
    .await
    .unwrap_or_else(|error| panic!("precondition: {error}"));
    assert_eq!(
        queue.current().map(|entry| entry.id),
        Some(target),
        "playback must remain on the selected track before the injected fault"
    );

    let fetch_budget = if adaptive {
        Duration::from_secs(30)
    } else {
        Duration::from_secs(1)
    };
    wait_until(fetch_budget, "the held segment request", || {
        fetch.requested() > 0
    })
    .await
    .expect("the outage has a segment request to fail");
    if adaptive {
        wait_until(
            Duration::from_secs(30),
            "the incoming variant fetch",
            || {
                assert_eq!(
                    queue.current().map(|entry| entry.id),
                    Some(target),
                    "Auto must retain the current track while preparing its variant"
                );
                fetches[1].requested() > 0
            },
        )
        .await
        .expect("Auto prepares another variant");
        wait_for_event(
            &mut rx,
            "the outgoing track reaching the held segment",
            |event| match event {
                TestEvent::Item(kithara::queue::ItemEvent::PlaybackStalled { id, .. }) => {
                    *id == target
                }
                TestEvent::Queue(QueueEvent::TrackLoadFailed { id, .. }) if *id == target => {
                    panic!("the pending variant switch must not fail the active track")
                }
                TestEvent::Queue(QueueEvent::CurrentTrackChanged { id: Some(id) })
                    if *id != target =>
                {
                    panic!("the pending variant switch advanced to another track")
                }
                TestEvent::Player(kithara::play::PlayerEvent::ItemDidPlayToEnd { .. }) => {
                    panic!("the pending variant switch published a false end")
                }
                _ => false,
            },
            Duration::from_secs(30),
        )
        .await
        .expect("the outgoing reader waits on the failing segment");
        assert_eq!(
            queue
                .current_abr_handle()
                .expect("adaptive track")
                .current_variant_index(),
            Some(0),
            "the failing fetch belongs to the pending variant switch"
        );
    }
    server.set_network_mode(outage);
    let restore = NetworkRestore(&server);
    fetch.release();
    let mut failed_requests = HashSet::new();
    wait_for_event(
        &mut fetch_events,
        "the selected segment failing during the outage",
        |event| match event {
            TestEvent::Downloader(DownloaderEvent::RequestEnqueued {
                request_id, url, ..
            }) if *url == failed_segment => {
                failed_requests.insert(*request_id);
                false
            }
            TestEvent::Downloader(DownloaderEvent::RetryExhausted {
                request_id, error, ..
            }) if adaptive && failed_requests.contains(request_id) => {
                assert!(
                    error.can_answer_later(),
                    "the injected error must remain recoverable: {error}"
                );
                match outage {
                    NetworkMode::Unavailable => assert!(
                        matches!(error.cause(), NetError::Status { status, .. } if status.get() == 503),
                        "HTTP outage must exhaust with HTTP 503, got: {error}"
                    ),
                    NetworkMode::TransportFailure => assert!(
                        matches!(error.cause(), NetError::Network(_)),
                        "transport outage must exhaust with NetError::Network, got: {error}"
                    ),
                    NetworkMode::Online => panic!("unexpected outage mode: Online"),
                }
                true
            }
            TestEvent::Downloader(DownloaderEvent::FirstByte {
                request_id,
                status: 503,
                ..
            }) => !adaptive && failed_requests.contains(request_id),
            _ => false,
        },
        Duration::from_secs(30),
    )
    .await
    .expect("the outage reaches the intended HLS fetch");
    if adaptive {
        wait_for_event(
            &mut fetch_events,
            "HLS redispatching the recoverable segment",
            |event| match event {
                TestEvent::Downloader(DownloaderEvent::RequestEnqueued {
                    request_id, url, ..
                }) => *url == failed_segment && !failed_requests.contains(request_id),
                TestEvent::Queue(QueueEvent::TrackLoadFailed { id, .. }) if *id == target => {
                    panic!("a transient fetch permanently failed the current track")
                }
                TestEvent::Player(kithara::play::PlayerEvent::ItemDidPlayToEnd { .. }) => {
                    panic!("a transient fetch became a false end")
                }
                _ => false,
            },
            Duration::from_secs(30),
        )
        .await
        .expect("a spent HTTP budget leaves recoverable work in the HLS plan");
    }
    let mut recovery_events = queue.subscribe();
    // The recovery subscription only sees events after it is created, so the
    // first post-recovery report has to be measured against the playhead that
    // was already on screen.
    let pre_recovery_position_ms = u64::try_from(
        Duration::from_secs_f64(
            queue
                .position_seconds()
                .expect("playhead before recovery")
                .max(0.0),
        )
        .as_millis(),
    )
    .unwrap_or(u64::MAX);
    drop(restore);
    if adaptive {
        fetches[1].release();
    }

    let recovery_target = before_failure + MIN_RECOVERY_PROGRESS_SECS;
    let mut skipped_to: Option<TrackId> = None;
    let mut switched = !adaptive;
    let mut continued = false;
    let mut last_progress_ms = Some(pre_recovery_position_ms);
    let mut max_step_ms = 0_u64;
    let outcome = wait_for_event(
        &mut recovery_events,
        "playback carrying on past the transient failure",
        |event| match event {
            TestEvent::Abr(AbrEvent::VariantApplied { from, to, .. })
                if from.get() == 0 && to.get() == 1 =>
            {
                switched = true;
                continued
            }
            TestEvent::Queue(QueueEvent::CurrentTrackAdvance {
                reason: AdvanceReason::NaturalEof | AdvanceReason::TrackFailed,
                ..
            })
            | TestEvent::Player(kithara::play::PlayerEvent::ItemDidPlayToEnd { .. }) => {
                skipped_to = Some(target);
                true
            }
            TestEvent::Queue(QueueEvent::TrackLoadFailed { id, .. }) if *id == target => {
                skipped_to = Some(target);
                true
            }
            TestEvent::Queue(QueueEvent::CurrentTrackChanged { id: Some(id) })
                if *id == fallback =>
            {
                skipped_to = Some(fallback);
                true
            }
            TestEvent::Audio(AudioEvent::PlaybackProgress { position_ms, .. }) => {
                if let Some(last) = last_progress_ms.replace(*position_ms) {
                    max_step_ms = max_step_ms.max(position_ms.abs_diff(last));
                }
                continued =
                    Duration::from_millis(*position_ms) >= Duration::from_secs_f64(recovery_target);
                continued && switched
            }
            _ => false,
        },
        Duration::from_secs(60),
    )
    .await;

    assert!(
        skipped_to.is_none(),
        "a transient failure at {before_failure:.3}s permanently failed the current \
         track and the queue auto-skipped away from it"
    );
    outcome.unwrap_or_else(|error| {
        panic!(
            "the track survived a transient failure at {before_failure:.3}s but \
             playback never reached {recovery_target:.3}s: {error}"
        )
    });

    assert!(
        max_step_ms <= MAX_PROGRESS_STEP_MS,
        "playback position jumped by {max_step_ms}ms across the failure and recovery; \
         a recovered track must continue from the same media position without skipping"
    );
    assert!(
        switched,
        "Auto must commit a variant switch after the recoverable fetch failure"
    );
    assert_eq!(queue.current().map(|entry| entry.id), Some(target));
    queue
        .run(QueueControl::tick)
        .await
        .expect("publish the position before observation");
    let spec = queue.host().spec().await;
    let capacity = usize::try_from(SAMPLE_RATE).expect("sample rate fits usize")
        * usize::from(spec.channels())
        * 2;
    let mut tap = queue
        .host()
        .attach_tap(Tap::Output, capacity)
        .await
        .expect("capture the paced renderer output");
    let before_metrics = queue.metrics();
    let control = queue.control();
    let ((mut tap, before), start) = queue
        .host()
        .observe(move || {
            drop(tap.drain());
            (tap, control.position_seconds().expect("current position"))
        })
        .await;
    let mut output = Vec::new();
    wait_until(
        Duration::from_secs(30),
        "one second of paced recovered output",
        || {
            tap.drain_into(&mut output);
            queue.host().position().saturating_sub(start) >= u64::from(SAMPLE_RATE)
        },
    )
    .await
    .expect("the sole paced renderer advances through the observation window");
    queue
        .run(QueueControl::tick)
        .await
        .expect("publish the rendered position");
    let control = queue.control();
    let ((tap, output, after), end) = queue
        .host()
        .observe(move || {
            tap.drain_into(&mut output);
            (
                tap,
                output,
                control.position_seconds().expect("current position"),
            )
        })
        .await;
    assert_eq!(tap.drops(), 0, "the output tap retains every sample");
    drop(tap);
    assert_eq!(
        output.len(),
        usize::try_from(end - start).expect("observation frames fit usize")
            * usize::from(spec.channels()),
        "the passive tap covers the observed render window"
    );
    let after_metrics = queue.metrics();
    assert_eq!(
        after_metrics.underruns(),
        before_metrics.underruns(),
        "paced recovery observation must not introduce underruns"
    );
    assert_playhead_tracks_renderer(
        after - before,
        end - start,
        spec,
        &format!(
            "transient recovery; underruns {} -> {}",
            before_metrics.underruns(),
            after_metrics.underruns()
        ),
    );
    let left = deinterleave_left(&output, 2);
    let source_frequency = f64::from(SAMPLE_RATE)
        / f64::from(u32::try_from(SAW_PERIOD).expect("fixture period fits u32"));
    assert!(
        goertzel_magnitude(&left, source_frequency, SAMPLE_RATE)
            > goertzel_magnitude(&left, 440.0, SAMPLE_RATE),
        "the recovered track must render its sawtooth PCM rather than the other track's 440 Hz tone"
    );

    queue
        .run(move |q| q.select(fallback, Transition::None))
        .await
        .expect("select the other track");
    wait_for_loader_done_event(&mut rx, &queue, fallback, Duration::from_secs(30))
        .await
        .expect("the other track loads");
    queue
        .run(move |q| q.select(target, Transition::None))
        .await
        .expect("reselect the recovered track");
    wait_for_loader_done_event(&mut rx, &queue, target, Duration::from_secs(30))
        .await
        .expect("the recovered track remains selectable");
    let replay_start = queue.position_seconds().expect("selected track position");
    let mut replay_events = queue.subscribe();
    queue.run(QueueControl::play).await;
    wait_for_target_position(
        &mut replay_events,
        target,
        replay_start + PLAY_BEFORE_FAILURE_SECS,
        Duration::from_secs(30),
    )
    .await
    .expect("the same track plays again");
    assert_eq!(queue.current().map(|entry| entry.id), Some(target));

    queue
        .run(QueueControl::clear)
        .await
        .expect("the queue clears");
    ticker.stop().await;
    queue.close().await;
    drop(temp_dir);
}

#[kithara::fixture]
async fn transient_sources(tone_mp3: &'static [u8]) -> Sources {
    // A private server: the blip below takes every data route down, so sharing
    // one with parallel siblings would fail them instead.
    let server = PrivateTestServer::start().await;
    let helper = server.helper();
    let target = helper
        .create_hls(
            HlsFixtureBuilder::new()
                .variant_count(2)
                .variant_bandwidths(vec![10_000, 50_000])
                .segments_per_variant(VARIANT_SEGMENTS)
                .segment_duration_secs(SEGMENT_SECS)
                .packaged_audio_aac_lc(SAMPLE_RATE, 2),
        )
        .await
        .expect("create the ladder the blip lands on");
    let fetches = [
        helper.register_segment_gate(target.token(), 0, 1),
        helper.register_segment_gate(target.token(), 1, 0),
    ];
    let fallback_fixture = helper.register_behavior(FixtureBehavior {
        content: Content::StaticBytes {
            bytes: Arc::new(tone_mp3.to_vec()),
            content_type: Some("audio/mpeg"),
        },
        delivery: Delivery::Range,
    });
    let fallback_url = fallback_fixture.child_url("fallback.mp3");

    Sources {
        server,
        target,
        next: fallback_url,
        fetches,
    }
}
