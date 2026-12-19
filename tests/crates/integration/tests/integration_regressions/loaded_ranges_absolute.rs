#![cfg(not(target_arch = "wasm32"))]

use kithara::{
    assets::{AssetStore, StorageBackend},
    download::{Downloader, DownloaderConfig, DownloaderEvent},
    file::FileConfigPatch,
    net::NetOptions,
    platform::{CancelToken, sync::Arc, time, time::Duration},
    play::{ResourceConfig, ResourceSrc},
    queue::{QueueControl, TrackSource, Transition},
};
use kithara_integration_tests::{
    Content, Delivery, FixtureBehavior, TestServerHelper,
    bufpool_ext::{TestPools, pools},
    event::TestEvent,
    kithara,
    offline::{QueueTicker, open_paced_queue},
    waits::{wait_for_event, wait_for_loader_done_event},
};
use kithara_test_fixtures::fixtures::tone_mp3;
use kithara_test_utils::{TestTempDir, temp_dir};

/// `PlaybackView::buffered` drives progress bars and must show the full body
/// once cached. The asset store owns cached bytes; the playback view unions
/// them with the decoded frontier.
///
/// The buffer must fit the whole 3 MB fixture without capping mid-way.
const LOOK_AHEAD_BYTES: u64 = 8 * 1024 * 1024;
/// The buffered window exists only while a slot plays, so start the track.
/// Wait for settled duration first. An early estimate makes `buffered ~=
/// duration`, passing falsely under load.
const MIN_SETTLED_DURATION_SECS: f64 = 100.0;
const MIN_BUFFERED_FRACTION_PERCENT: u64 = 80;

/// MP3 duration starts as an estimate and settles after parsing enough bytes.
/// Comparing against the estimate is meaningless.
///
/// `playing` also gates reads because the render pass writes the window.
/// Duration settles earlier from the demuxer, before block one, so waiting on
/// duration alone can expose an unwritten window.
async fn wait_for_playing_settled_duration(
    queue: &QueueControl<TestPools>,
    deadline: Duration,
) -> Result<kithara::queue::PlaybackView, String> {
    time::timeout(deadline, async {
        loop {
            let view = queue.playback_view();
            if view.playing
                && view
                    .duration
                    .is_some_and(|duration| duration >= MIN_SETTLED_DURATION_SECS)
            {
                return view;
            }
            time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .map_err(|_| {
        format!(
            "playback never reached a playing slot with a duration settled above \
             {MIN_SETTLED_DURATION_SECS:.0}s within {deadline:?}"
        )
    })
}

#[kithara::test(tokio, multi_thread, timeout(Heavy))]
async fn progressive_download_fills_the_buffer_bar(tone_mp3: &'static [u8], temp_dir: TestTempDir) {
    const MIN_TRANSFERRED_FRACTION_PERCENT: u64 = 90;

    let helper = TestServerHelper::new().await;
    let handle = helper.register_behavior(FixtureBehavior {
        content: Content::StaticBytes {
            bytes: Arc::new(tone_mp3.to_vec()),
            content_type: Some("audio/mpeg"),
        },
        delivery: Delivery::Range,
    });
    let url = handle.child_url("progressive.mp3");
    let body_len = tone_mp3.len() as u64;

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
    let queue = open_paced_queue(pools, store.clone()).await;
    let mut file = FileConfigPatch::default();
    file.look_ahead_bytes = Some(LOOK_AHEAD_BYTES);
    let cfg = ResourceConfig::for_src(ResourceSrc::parse(url.as_str()).expect("valid fixture URL"))
        .downloader(downloader)
        .file(file)
        .store(store)
        .build();

    let mut ticker = QueueTicker::spawn(queue.control(), Duration::from_millis(20));
    let mut rx = queue.subscribe();
    // Separate subscriber: the warm-up below drains `rx`, and the body can
    // finish transferring before the pause - the completion must not be eaten
    // by the wait that precedes it.
    let mut transfer_rx = queue.subscribe();
    let id = queue
        .run(move |q| q.append(TrackSource::Config(Box::new(cfg))))
        .await
        .expect("append progressive track");
    queue
        .run(move |q| q.select(id, Transition::None))
        .await
        .expect("select progressive track");
    wait_for_loader_done_event(&mut rx, &queue, id, Duration::from_secs(30))
        .await
        .unwrap_or_else(|error| panic!("precondition: {error}"));
    queue.run(move |q| q.play()).await;

    let mut transferred = 0;
    wait_for_event(
        &mut transfer_rx,
        "the progressive body finishing its transfer",
        |event| {
            let TestEvent::Downloader(DownloaderEvent::RequestCompleted {
                bytes_transferred, ..
            }) = event
            else {
                return false;
            };
            transferred = transferred.max(*bytes_transferred);
            transferred.saturating_mul(100)
                >= body_len.saturating_mul(MIN_TRANSFERRED_FRACTION_PERCENT)
        },
        Duration::from_secs(30),
    )
    .await
    .unwrap_or_else(|error| {
        panic!(
            "precondition: {error}; only {transferred} of {body_len} bytes were \
             transferred, so there is no downloaded-but-unplayed span to report"
        )
    });

    let view = wait_for_playing_settled_duration(&queue, Duration::from_secs(30))
        .await
        .unwrap_or_else(|error| panic!("precondition: {error}"));
    let duration = view.duration.unwrap_or_default();
    let buffered = view.buffered.unwrap_or(0.0);
    assert!(
        buffered >= duration * (MIN_BUFFERED_FRACTION_PERCENT as f64 / 100.0),
        "the whole {body_len}-byte body is cached, but the buffered window reports \
         only {buffered:.3}s of {duration:.3}s — there is no surface reporting what is \
         actually downloaded"
    );

    queue
        .run(move |q| q.clear())
        .await
        .expect("the queue clears");
    ticker.stop().await;
    queue.close().await;
}
