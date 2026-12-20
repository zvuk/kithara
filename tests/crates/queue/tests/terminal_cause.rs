#![cfg(not(target_arch = "wasm32"))]

use std::collections::HashSet;

use kithara::{
    abr::AbrMode,
    audio::AudioEvent,
    download::{DownloaderEvent, RequestMethod},
    hls::HlsConfigPatch,
    platform::{sync::Arc, time::Duration, tokio::sync::broadcast::error::TryRecvError},
    play::{ResourceConfig, ResourceSrc},
    queue::{AdvanceReason, QueueControl, QueueEvent, TrackSource, TrackStatus, Transition},
};
use kithara_integration_tests::{
    Content, Delivery, FixtureBehavior, HlsFixtureBuilder, PrivateTestServer,
    event::TestEvent,
    fixture_protocol::{HlsRouteKind, HttpErrorRule, PcmPattern},
    kithara,
    offline::DiskQueue,
    waits::wait_for_event,
};
use kithara_test_fixtures::fixtures::tone_mp3;
use kithara_test_utils::{TestTempDir, temp_dir};

const SAMPLE_RATE: u32 = 44_100;

#[kithara::test(tokio, multi_thread, flash(false), timeout(Heavy))]
#[case::natural_end_without_crossfade(None)]
#[case::permanent_refusal(Some(403))]
async fn finite_streams_publish_their_terminal_cause(
    #[case] refusal: Option<u16>,
    temp_dir: TestTempDir,
    tone_mp3: &'static [u8],
) {
    let server = PrivateTestServer::start().await;
    let helper = server.helper();
    let errors = refusal
        .into_iter()
        .map(|status| HttpErrorRule {
            kind: HlsRouteKind::Segment,
            segment_eq: Some(1),
            status,
            ..Default::default()
        })
        .collect();
    let source = helper
        .create_hls(
            HlsFixtureBuilder::new()
                .variant_count(2)
                .variant_bandwidths(vec![10_000, 50_000])
                .segments_per_variant(6)
                .segment_duration_secs(2.0)
                .packaged_audio_per_variant_pcm_aac_lc(
                    SAMPLE_RATE,
                    2,
                    vec![PcmPattern::Ascending; 2],
                )
                .error_rules(errors),
        )
        .await
        .expect("registered finite AAC ladder");
    let next_source = helper.register_behavior(FixtureBehavior {
        content: Content::StaticBytes {
            bytes: Arc::new(tone_mp3.to_vec()),
            content_type: Some("audio/mpeg"),
        },
        delivery: Delivery::Range,
    });
    let mut rig = DiskQueue::builder(temp_dir.path())
        .crossfade_seconds(0.0)
        .open()
        .await;
    let queue = &rig.queue;
    let mut events = queue.subscribe();
    let forbidden = [source.segment_url(0, 1), source.segment_url(1, 1)];
    let downloader = helper.modeled_downloader();
    let config = ResourceConfig::for_src(ResourceSrc::Url(source.master_url()))
        .initial_abr_mode(AbrMode::Auto(None))
        .hls({
            let mut patch = HlsConfigPatch::default();
            patch.look_ahead_bytes = Some(64 * 1024);
            patch
        })
        .downloader(downloader.clone())
        .store(rig.store.clone())
        .build();
    let next_config = ResourceConfig::for_src(ResourceSrc::Url(next_source.child_url("next.mp3")))
        .downloader(downloader)
        .store(rig.store.clone())
        .build();
    let target = queue
        .run(move |q| q.append(TrackSource::Config(Box::new(config))))
        .await
        .expect("append target");
    let next = queue
        .run(move |q| q.append(TrackSource::Config(Box::new(next_config))))
        .await
        .expect("append successor");
    let _ = queue.run(move |q| q.select(target, Transition::None)).await;
    queue.run(QueueControl::play).await;
    let mut attempts = [0; 2];
    let mut requests = HashSet::new();
    let mut observed_refusal = false;
    let mut max_position_ms = 0_u64;
    let mut advances = 0;
    let mut failures = 0;
    let mut ends = 0;
    let expected_reason = if refusal.is_some() {
        AdvanceReason::TrackFailed
    } else {
        AdvanceReason::NaturalEof
    };
    wait_for_event(
        &mut events,
        "the finite source publishing its terminal cause",
        |event| {
            match event {
                TestEvent::Downloader(DownloaderEvent::RequestEnqueued {
                    request_id,
                    url,
                    method: RequestMethod::Get,
                    ..
                }) => {
                    if let Some(index) = forbidden.iter().position(|candidate| candidate == url) {
                        attempts[index] += 1;
                        requests.insert(*request_id);
                    }
                }
                TestEvent::Downloader(DownloaderEvent::FirstByte {
                    request_id, status, ..
                }) if refusal == Some(*status) && requests.contains(request_id) => {
                    observed_refusal = true;
                }
                TestEvent::Downloader(DownloaderEvent::RequestRetrying { request_id, .. })
                    if refusal.is_some() =>
                {
                    assert!(
                        !requests.contains(request_id),
                        "403 must not consume a retry loop"
                    );
                }
                TestEvent::Audio(AudioEvent::PlaybackProgress { position_ms, .. })
                    if advances == 0 =>
                {
                    max_position_ms = max_position_ms.max(*position_ms);
                }
                TestEvent::Player(kithara::play::PlayerEvent::ItemDidPlayToEnd { item }) => {
                    assert_eq!(
                        item.id(),
                        target,
                        "EOF must identify the ending queue entry"
                    );
                    ends += 1;
                }
                TestEvent::Queue(QueueEvent::TrackLoadFailed { id, .. }) if *id == target => {
                    failures += 1;
                }
                TestEvent::Queue(QueueEvent::CurrentTrackAdvance {
                    id: Some(id),
                    reason,
                }) if *id == next => {
                    assert_eq!(
                        *reason, expected_reason,
                        "the queue must preserve the actual terminal cause"
                    );
                    advances += 1;
                }
                _ => {}
            }
            advances > 0 && (refusal.is_none() || failures > 0)
        },
        Duration::from_secs(30),
    )
    .await
    .unwrap_or_else(|error| {
        panic!(
            "terminal cause missing: {error}; current={:?}, position={:?}, cache_exists={}",
            queue.current(),
            queue.position_seconds(),
            temp_dir.path().exists()
        )
    });
    let _ = queue.render(512).await;
    queue
        .run(QueueControl::tick)
        .await
        .expect("queue processes EOF");
    queue.run(QueueControl::pause).await;
    queue
        .run(QueueControl::tick)
        .await
        .expect("queue settles terminal receipts");
    loop {
        match events.try_recv() {
            Ok(event) => match event.event {
                TestEvent::Queue(QueueEvent::CurrentTrackAdvance { id: Some(id), .. })
                    if id == next =>
                {
                    advances += 1;
                }
                TestEvent::Player(kithara::play::PlayerEvent::ItemDidPlayToEnd { item }) => {
                    assert_eq!(
                        item.id(),
                        target,
                        "EOF must identify the ending queue entry"
                    );
                    ends += 1;
                }
                TestEvent::Queue(QueueEvent::TrackLoadFailed { id, .. }) if id == target => {
                    failures += 1;
                }
                _ => {}
            },
            Err(TryRecvError::Empty | TryRecvError::Closed) => break,
            Err(TryRecvError::Lagged(skipped)) => {
                panic!("terminal event observer lagged by {skipped} events");
            }
        }
    }
    if refusal.is_some() {
        assert!(
            observed_refusal,
            "permanent refusal case must observe the correlated HTTP status"
        );
    } else {
        assert!(
            max_position_ms >= 11_000,
            "natural EOF must reach the 12s fixture end, stopped early at {max_position_ms}ms"
        );
    }
    assert_eq!(advances, 1, "each terminal cause advances exactly once");
    assert_eq!(
        ends,
        usize::from(refusal.is_none()),
        "the item-end notification must match the source termination"
    );
    assert_eq!(
        failures,
        usize::from(refusal.is_some()),
        "a refusal remains a failure"
    );
    assert_eq!(queue.current().map(|entry| entry.id), Some(next));
    let status = queue.track(target).expect("entry remains visible").status;
    if refusal.is_some() {
        assert!(attempts.contains(&1));
        assert!(
            attempts.iter().all(|count| *count <= 1),
            "a forbidden segment is not re-dispatched: {attempts:?}"
        );
        assert!(matches!(status, TrackStatus::Failed(_)));
    } else {
        assert_eq!(status, TrackStatus::Consumed);
    }
    assert!(
        temp_dir.path().exists(),
        "the cache root outlives every store owner"
    );
    rig.ticker.stop().await;
    rig.queue.close().await;
    drop(rig.store);
    drop(temp_dir);
}
