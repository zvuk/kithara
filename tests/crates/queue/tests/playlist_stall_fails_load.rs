#![cfg(not(target_arch = "wasm32"))]

use kithara::{
    assets::{AssetStore, StorageBackend},
    download::{Downloader, DownloaderConfig},
    events::{EventReceiver, TrackId},
    host::HostConfig,
    net::{NetOptions, RetryPolicy},
    platform::{
        CancelToken,
        sync::Arc,
        time::{Duration, Instant, timeout},
    },
    play::{PlayWorker, PlayWorkerConfig, ResourceConfig, ResourceSrc},
    queue::{Queue, QueueConfig, QueueControl, QueueEvent, TrackSource, TrackStatus, Transition},
};
use kithara_integration_tests::{
    Content, Delivery, FixtureBehavior, TestServerHelper,
    event::TestEvent,
    kithara,
    offline::{OfflineQueue, QueueTicker, RENDER_PACE},
};
use kithara_test_utils::{TestTempDir, temp_dir};
use url::Url;

use crate::bufpool_ext::{TestPools, pools};

async fn wait_for_failed(
    rx: &mut EventReceiver<TestEvent>,
    queue: &QueueControl<TestPools>,
    id: TrackId,
    deadline: Duration,
) -> Result<String, String> {
    if let Some(entry) = queue.track(id)
        && let TrackStatus::Failed(err) = &entry.status
    {
        return Ok(err.clone());
    }
    let start = Instant::now();
    while start.elapsed() < deadline {
        match timeout(Duration::from_millis(500), rx.recv())
            .await
            .map(|r| r.map(|env| env.event))
        {
            Ok(Ok(TestEvent::Queue(QueueEvent::TrackStatusChanged { id: tid, status })))
                if tid == id =>
            {
                match status {
                    TrackStatus::Failed(err) => return Ok(err),
                    TrackStatus::Loaded => {
                        return Err("track loaded from a stalled playlist".into());
                    }
                    TrackStatus::Pending
                    | TrackStatus::Loading
                    | TrackStatus::Slow
                    | TrackStatus::Consumed
                    | TrackStatus::Cancelled => {}
                }
            }
            _ => {}
        }
    }
    Err(format!(
        "track neither failed nor loaded within {deadline:?} — load hung on the stalled playlist"
    ))
}

/// A master-playlist GET whose body stalls after the first bytes (headers
/// sent, connection open, no further data — the throttling-CDN shape) must
/// fail the track load with a typed error within the net budget
/// (`inactivity_timeout` × retries), never park it in `Loading` forever.
/// Pins the production hang where `Resource::new` blocked indefinitely on
/// an unbounded playlist body read.
#[kithara::test(tokio, timeout(Duration::from_secs(60)))]
#[case::portable(; cfg(not(android)))]
#[case::android(platform = android)]
async fn stalled_master_playlist_fails_load(
    temp_dir: TestTempDir,
    #[future(awt)] stalled_playlist: (TestServerHelper, Url),
) {
    let (_helper, url) = stalled_playlist;

    let net = NetOptions::builder()
        .inactivity_timeout(Duration::from_millis(200))
        .retry_policy(
            RetryPolicy::builder()
                .max_retries(1)
                .base_delay(Duration::from_millis(1))
                .max_delay(Duration::from_millis(10))
                .build(),
        )
        .build();
    let pools = pools();
    let downloader = Downloader::new(
        DownloaderConfig::for_client(TestServerHelper::shared_client(net, CancelToken::never()))
            .runtime(kithara::platform::tokio::runtime::Handle::current())
            .build(),
    );

    let session = HostConfig::offline(pools.clone()).build();
    let player = kithara::play::ResourcePrep::builder()
        .worker(PlayWorker::new(
            PlayWorkerConfig::builder(pools.clone()).build(),
        ))
        .build();
    let queue = OfflineQueue::paced(
        session,
        Queue::new(QueueConfig::builder().prep(player).build()),
        RENDER_PACE,
    )
    .await
    .expect("create product offline queue");
    let mut tick_handle = QueueTicker::spawn(queue.control(), Duration::from_millis(50));

    let cfg = ResourceConfig::for_src(ResourceSrc::parse(url.as_str()).expect("valid URL"))
        .downloader(downloader)
        .store(
            AssetStore::builder(pools)
                .backend(StorageBackend::Disk {
                    root: temp_dir.path().to_path_buf(),
                })
                .build(),
        )
        .build();

    let mut rx = queue.subscribe();
    let id = queue
        .run(move |q| q.append(TrackSource::Config(Box::new(cfg))))
        .await
        .expect("append stalled playlist track");
    let _ = queue.run(move |q| q.select(id, Transition::None)).await;

    let err = wait_for_failed(&mut rx, &queue, id, Duration::from_secs(30))
        .await
        .unwrap_or_else(|e| panic!("{e}"));
    assert!(!err.is_empty(), "Failed status must carry a typed error");

    tick_handle.stop().await;
    queue.close().await;
}

#[kithara::fixture]
async fn stalled_playlist() -> (TestServerHelper, Url) {
    let helper = TestServerHelper::new().await;
    let playlist = b"#EXTM3U\n#EXT-X-STREAM-INF:PROGRAM-ID=1,BANDWIDTH=66005\nindex.m3u8\n";
    let handle = helper.register_behavior(FixtureBehavior {
        content: Content::StaticBytes {
            bytes: Arc::new(playlist.to_vec()),
            content_type: Some("application/vnd.apple.mpegurl"),
        },
        delivery: Delivery::StallAfter { after_bytes: 8 },
    });
    let url = handle.child_url("master.m3u8");
    (helper, url)
}
