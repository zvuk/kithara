#![cfg(not(target_arch = "wasm32"))]
#![forbid(unsafe_code)]

use kithara::{
    host::HostConfig,
    platform::{sync::Arc, time::Duration},
    play::{PlayWorker, PlayWorkerConfig, Position, ResourceConfig, ResourcePrep, ResourceSrc},
    queue::{Queue, QueueConfig, QueueControl, TrackSource, TrackStatus},
};
use kithara_integration_tests::{
    Content, Delivery, FixtureBehavior, TestServerHelper,
    event::TestEvent,
    hls_fixture::create_test_downloader,
    kithara,
    offline::{
        LOCAL_LOAD_DEADLINE, OfflinePlayer, OfflinePlayerOptions, OfflineQueue, QueueTicker,
        RENDER_PACE,
    },
    served_mp3,
    waits::{wait_for_loader_done_event, wait_for_position_event},
};
use kithara_test_fixtures::assets;
use kithara_test_utils::{temp_dir, wait_until};
use url::Url;

use crate::{
    bufpool_ext::pools,
    first_pcm::{BLOCK_FRAMES, SAMPLE_RATE, assert_first_pcm},
};

#[kithara::test(tokio, timeout(Heavy))]
#[kithara::flash(io)]
#[case::held_seek(0, &[410], false)]
#[case::latest_seek(0, &[200, 410], false)]
#[case::initial_position(410, &[], false)]
#[case::reopened(410, &[], true)]
async fn commands_before_the_load_lands_reach_the_first_pcm(
    #[case] initial_ms: u64,
    #[case] seeks_ms: &[u64],
    #[case] reopen: bool,
) {
    let wav = assets::marked_sine_wav_a440_6s();
    let server = TestServerHelper::new().await;
    let gate = server.register_behavior(FixtureBehavior {
        delivery: Delivery::Gated { after_bytes: 0 },
        content: Content::StaticBytes {
            bytes: Arc::new(wav.bytes().to_vec()),
            content_type: Some("audio/wav"),
        },
    });
    let mut initial = Position::from_millis(initial_ms);
    for session in 0..=usize::from(reopen) {
        let harness = OfflinePlayer::with_sample_rate(
            OfflinePlayerOptions::builder()
                .downloader(create_test_downloader())
                .block_on_underrun(true)
                .crossfade_duration(0.0)
                .build(),
            SAMPLE_RATE,
        )
        .await;
        let queue = harness.player();
        let mut events = queue.subscribe::<TestEvent>();
        let source = gate.child_url("initial-position.wav").to_string();
        let id = harness
            .with_queue(move |queue| queue.append_at(source, initial))
            .await
            .expect("append the supplied initial position");
        if session == 0 {
            wait_until(LOCAL_LOAD_DEADLINE, "source body held before open", || {
                gate.body_pending() > 0
            })
            .await
            .expect("the server gates the real resource load");
            assert_ne!(
                queue.track(id).expect("queued source").status,
                TrackStatus::Loaded
            );
        }
        let target = seek_through(&harness, seeks_ms, initial).await;
        harness.with_queue(QueueControl::play).await;
        gate.release_body();
        wait_for_loader_done_event(&mut events, queue, id, LOCAL_LOAD_DEADLINE)
            .await
            .expect("the released resource loads");

        initial = assert_first_pcm(
            || harness.render(BLOCK_FRAMES),
            || harness.deck_snapshot(),
            wav.bytes(),
            target,
        )
        .await;
        assert_eq!(queue.current().map(|track| track.id), Some(id));
        harness.close().await;
    }
}

async fn seek_through(harness: &OfflinePlayer, seeks_ms: &[u64], mut target: Position) -> Position {
    for &millis in seeks_ms {
        target = Position::from_millis(millis);
        harness
            .with_queue(move |queue| queue.seek(target.as_secs_f64()))
            .await
            .expect("accept seek before the first PCM");
    }
    target
}

/// `play()` issued before the current track's load has landed must still
/// start that track once the load completes.
///
/// The ordering is structural, not timed. `append` only spawns the loader
/// task on a current-thread runtime. With no `.await` before `play()`, the
/// loader has not run a single step.
///
/// Before the fix, `play()` saw an empty slot and dropped the intent.
/// When the load landed, the track sat loaded and silent forever. The first
/// player only escaped because the first `start_stream` blocked `play()`.
#[kithara::test(tokio, timeout(Heavy), platform = all)]
async fn play_issued_before_the_load_lands_still_starts_the_track(
    #[future(awt)] served_mp3: (TestServerHelper, Url),
) {
    let (_helper, url) = served_mp3;

    let temp = temp_dir();
    let store = kithara_integration_tests::disk_asset_store(temp.path());
    let session_pools = pools();
    let session = HostConfig::offline(session_pools.clone()).build();
    let player = ResourcePrep::builder()
        .worker(PlayWorker::new(
            PlayWorkerConfig::builder(session_pools.clone()).build(),
        ))
        .build();
    let queue = OfflineQueue::paced(
        session,
        Queue::new(
            QueueConfig::builder()
                .prep(player)
                .store(store.clone())
                .build(),
        ),
        RENDER_PACE,
    )
    .await
    .expect("create product offline queue");
    let queue_for_tick = queue.control();
    let mut tick_handle = QueueTicker::spawn(queue_for_tick, Duration::from_millis(50));
    let downloader = create_test_downloader();
    let cfg = ResourceConfig::for_src(ResourceSrc::parse(url.as_str()).expect("valid fixture URL"))
        .downloader(downloader)
        .store(store)
        .build();

    let mut rx = queue.subscribe();
    queue
        .run(move |q| q.append(TrackSource::Config(Box::new(cfg))))
        .await
        .expect("append play-before-load track");
    queue.run(QueueControl::play).await;

    let position = wait_for_position_event(&mut rx, &queue, 0.2, Duration::from_secs(60))
        .await
        .expect(
            "a play() issued while the current track was still loading must start that track \
             once its load lands",
        );
    assert!(
        position >= 0.2,
        "playback must advance past 0.2s, got {position}"
    );

    tick_handle.stop().await;
    queue.close().await;
}
