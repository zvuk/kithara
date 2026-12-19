#![cfg(not(target_arch = "wasm32"))]
#![forbid(unsafe_code)]

use kithara::{
    host::HostConfig,
    platform::time::Duration,
    play::{PlayWorker, PlayWorkerConfig, ResourceConfig, ResourceSrc},
    queue::{Queue, QueueConfig, TrackSource},
};
use kithara_integration_tests::{
    TestServerHelper,
    hls_fixture::create_test_downloader,
    kithara,
    offline::{OfflineQueue, QueueTicker, RENDER_PACE},
    served_mp3,
    waits::wait_for_position_event,
};
use kithara_test_utils::temp_dir;
use url::Url;

use crate::bufpool_ext::pools;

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
    let player = kithara::play::ResourcePrep::builder()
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
    queue.run(kithara::queue::QueueControl::play).await;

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
