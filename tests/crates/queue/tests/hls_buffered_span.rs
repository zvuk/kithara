#![cfg(not(target_arch = "wasm32"))]

use kithara::{
    abr::AbrMode,
    assets::{AssetStore, StorageBackend},
    download::{Downloader, DownloaderConfig},
    hls::{HlsConfigPatch, HlsEvent},
    host::HostConfig,
    net::NetOptions,
    platform::{
        CancelToken,
        time::{self, Duration},
    },
    play::{ResourceConfig, ResourceSrc},
    queue::{PlaybackView, Queue, QueueConfig, QueueControl, TrackSource, Transition},
};
use kithara_integration_tests::{
    HlsFixtureBuilder, TestServerHelper,
    event::TestEvent,
    kithara,
    offline::{OfflineQueue, QueueTicker, RENDER_PACE},
    waits::{wait_for_event, wait_for_loader_done_event, wait_for_position_near_event},
};
use kithara_test_utils::{TestTempDir, temp_dir};

use crate::bufpool_ext::{TestPools, pools};

const MIN_BUFFERED_FRACTION: f64 = 0.95;
const FORWARD_SEEK_SECS: f64 = 6.0;
const BACKWARD_SEEK_MAX_POS_SECS: f64 = 1.0;

async fn wait_for_playing_view(
    queue: &QueueControl<TestPools>,
    deadline: Duration,
    max_position_secs: Option<f64>,
) -> Result<PlaybackView, String> {
    const MIN_SETTLED_DURATION_SECS: f64 = 7.5;

    time::timeout(deadline, async {
        loop {
            let view = queue.playback_view();
            let duration_ready = view
                .duration
                .is_some_and(|duration| duration >= MIN_SETTLED_DURATION_SECS);
            let position_ready = max_position_secs
                .is_none_or(|max_pos| view.position.is_some_and(|position| position <= max_pos));
            if view.playing && duration_ready && position_ready {
                return view;
            }
            time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .map_err(|_| {
        format!(
            "playback never reached a playing view within {deadline:?} (last={:?})",
            queue.playback_view()
        )
    })
}

#[kithara::test(tokio, multi_thread, timeout(Long))]
async fn hls_download_fills_the_buffer_bar_and_survives_backward_seek(temp_dir: TestTempDir) {
    const LOOK_AHEAD_BYTES: u64 = 8 * 1024 * 1024;

    let helper = TestServerHelper::new().await;
    let fixture = helper
        .create_hls(
            HlsFixtureBuilder::new()
                .variant_count(1)
                .segments_per_variant(4)
                .segment_duration_secs(2.0)
                .packaged_audio_aac_lc(44_100, 2),
        )
        .await
        .expect("create four-segment HLS fixture");
    let url = fixture.master_url();

    let pools = pools();
    let downloader = Downloader::new(
        DownloaderConfig::for_client(TestServerHelper::shared_client(
            NetOptions::default(),
            CancelToken::never(),
        ))
        .runtime(kithara::platform::tokio::runtime::Handle::current())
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
    let queue = OfflineQueue::paced(
        HostConfig::offline(pools).build(),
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

    let mut hls = HlsConfigPatch::default();
    hls.look_ahead_bytes = Some(LOOK_AHEAD_BYTES);
    let cfg = ResourceConfig::for_src(ResourceSrc::parse(url.as_str()).expect("valid HLS URL"))
        .downloader(downloader)
        .initial_abr_mode(AbrMode::manual(0))
        .hls(hls)
        .store(store)
        .build();

    let mut ticker = QueueTicker::spawn(queue.control(), Duration::from_millis(20));
    let mut rx = queue.subscribe();
    let mut cache_rx = queue.subscribe();
    let id = queue
        .run(move |q| q.append(TrackSource::Config(Box::new(cfg))))
        .await
        .expect("append HLS track");
    queue
        .run(move |q| q.select(id, Transition::None))
        .await
        .expect("select HLS track");
    wait_for_loader_done_event(&mut rx, &queue, id, Duration::from_secs(30))
        .await
        .unwrap_or_else(|error| panic!("precondition: {error}"));
    queue.run(QueueControl::play).await;

    wait_for_event(
        &mut cache_rx,
        "HLS stream completing segment cache",
        |event| matches!(event, TestEvent::Hls(HlsEvent::CacheComplete { .. })),
        Duration::from_secs(30),
    )
    .await
    .unwrap_or_else(|error| panic!("precondition: {error}"));

    queue
        .run(QueueControl::tick)
        .await
        .expect("publish the completed HLS cache through the queue owner");

    let initial_view = wait_for_playing_view(&queue, Duration::from_secs(30), None)
        .await
        .unwrap_or_else(|error| panic!("precondition: {error}"));
    let duration = initial_view.duration.unwrap_or_default();
    let initial_buffered = initial_view.buffered.unwrap_or(0.0);
    assert!(
        initial_buffered >= duration * MIN_BUFFERED_FRACTION,
        "all HLS segments are cached, but PlaybackView.buffered reported only \
         {initial_buffered:.3}s of {duration:.3}s (position={:?})",
        initial_view.position
    );

    queue
        .run(move |q| q.seek(FORWARD_SEEK_SECS))
        .await
        .expect("forward seek");
    let forward_pos = wait_for_position_near_event(
        &mut rx,
        &queue,
        FORWARD_SEEK_SECS,
        0.5,
        Duration::from_secs(15),
    )
    .await
    .unwrap_or_else(|error| panic!("forward seek to {FORWARD_SEEK_SECS}s: {error}"));
    assert!(
        forward_pos >= FORWARD_SEEK_SECS - 0.5,
        "forward seek landed too early at {forward_pos:.2}s"
    );

    queue
        .run(move |q| q.seek(0.0))
        .await
        .expect("backward seek");
    let backward_pos = wait_for_position_near_event(
        &mut rx,
        &queue,
        0.0,
        BACKWARD_SEEK_MAX_POS_SECS,
        Duration::from_secs(15),
    )
    .await
    .unwrap_or_else(|error| panic!("backward seek to 0s: {error}"));
    assert!(
        backward_pos <= BACKWARD_SEEK_MAX_POS_SECS,
        "backward seek did not return near 0s: {backward_pos:.2}s"
    );

    let post_seek_view = wait_for_playing_view(
        &queue,
        Duration::from_secs(15),
        Some(BACKWARD_SEEK_MAX_POS_SECS),
    )
    .await
    .unwrap_or_else(|error| panic!("post-backward-seek view: {error}"));
    let post_seek_buffered = post_seek_view.buffered.unwrap_or(0.0);
    assert!(
        post_seek_buffered >= duration * MIN_BUFFERED_FRACTION,
        "backward seek collapsed PlaybackView.buffered to {post_seek_buffered:.3}s of \
         {duration:.3}s (position={:?}) even though all segments are cached",
        post_seek_view.position
    );

    queue
        .run(QueueControl::clear)
        .await
        .expect("the queue clears");
    ticker.stop().await;
    queue.close().await;
}
