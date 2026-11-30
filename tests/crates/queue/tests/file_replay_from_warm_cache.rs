#![cfg(not(target_arch = "wasm32"))]
#![forbid(unsafe_code)]

use std::path::Path;

use kithara::{
    abr::AbrMode,
    assets::{AssetStore, FlushHub, FlushPolicy, StorageBackend},
    decode::DecoderBackend,
    download::{Downloader, DownloaderConfig},
    host::HostConfig,
    net::NetOptions,
    platform::{CancelToken, sync::Arc, time::Duration},
    play::{PlayWorker, PlayWorkerConfig, ResourceConfig, ResourceSrc},
    queue::{Queue, QueueConfig, QueueControl, TrackSource, Transition},
};
use kithara_integration_tests::{
    HlsFixtureBuilder, TestServerHelper, kithara,
    offline::{OfflineQueue, QueueTicker, RENDER_PACE},
    waits::{wait_for_loader_done, wait_for_position_at_least},
};
use kithara_test_fixtures::SignalAsset;
use kithara_test_utils::{TestTempDir, temp_dir};
use url::Url;

use crate::bufpool_ext::{TestPools, pools};

struct Session {
    queue: OfflineQueue<TestPools>,
    downloader: Downloader,
    store: AssetStore<TestPools>,
    flush_hub: Arc<FlushHub>,
    tick: QueueTicker,
}

impl Session {
    async fn close(self) {
        let Self {
            queue,
            downloader,
            store,
            flush_hub,
            mut tick,
        } = self;
        tick.stop().await;
        drop(downloader);
        drop(store);
        drop(flush_hub);
        queue.close().await;
    }
}

async fn build_session(cache_path: &Path) -> Session {
    // Own the flush hub so the test can drive a synchronous durable
    // checkpoint (`flush_now`) instead of guessing at the background
    // worker's debounce with a timer.
    let flush_hub = FlushHub::new(CancelToken::never(), FlushPolicy::default());
    let pools = pools();
    let store = AssetStore::builder(pools.clone())
        .backend(StorageBackend::Disk {
            root: cache_path.to_path_buf(),
        })
        .flush_hub(Arc::clone(&flush_hub))
        .build();
    let player = kithara::play::ResourcePrep::builder()
        .worker(PlayWorker::new(
            PlayWorkerConfig::builder(pools.clone()).build(),
        ))
        .build();
    let queue = OfflineQueue::paced(
        HostConfig::offline(pools.clone()).build(),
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
    let tick = QueueTicker::spawn(queue.control(), Duration::from_millis(50));
    let downloader = Downloader::new(
        DownloaderConfig::for_client(TestServerHelper::shared_client(
            NetOptions::default(),
            CancelToken::never(),
        ))
        .runtime(kithara::platform::tokio::runtime::Handle::current())
        .build(),
    );
    Session {
        queue,
        downloader,
        store,
        flush_hub,
        tick,
    }
}

fn track_source(url: &Url, session: &Session) -> TrackSource<TestPools> {
    let cfg = ResourceConfig::for_src(ResourceSrc::parse(url.as_str()).expect("valid fixture URL"))
        .downloader(session.downloader.clone())
        .store(session.store.clone())
        .decoder(
            kithara::audio::AudioDecoderConfig::builder()
                .backend(DecoderBackend::default())
                .build(),
        )
        .initial_abr_mode(AbrMode::Auto(None))
        .build();
    TrackSource::Config(Box::new(cfg))
}

async fn play_one_session(url: &Url, cache_path: &Path, min_play_secs: f64, label: &str) {
    let mut session = build_session(cache_path).await;
    let id = session
        .queue
        .run({
            let source = track_source(url, &session);
            move |q| q.append(source)
        })
        .await
        .expect("append replay track");
    wait_for_loader_done(&session.queue, id, Duration::from_secs(30))
        .await
        .unwrap_or_else(|e| panic!("[{label}] load: {e}"));
    session
        .queue
        .run(move |q| q.select(id, Transition::None))
        .await
        .expect("select after load");
    session.queue.run(QueueControl::play).await;
    wait_for_position_at_least(&session.queue, min_play_secs, Duration::from_secs(15))
        .await
        .unwrap_or_else(|e| panic!("[{label}] play: {e}"));
    session.tick.stop().await;
    // Durable checkpoint: returns only once the on-disk indexes
    // (availability / lru / pins) are committed, so the next warm-cache
    // session observes a fully-written cache. This is a state-completion
    // wait, not a timer.
    session
        .flush_hub
        .flush_now()
        .unwrap_or_else(|e| panic!("[{label}] flush: {e}"));
    session.close().await;
}

/// Drives the player through the production restart sequence: download
/// the track once into a cache dir, drop the player, then build a fresh
/// player against the **same** cache dir and try to play the track
/// again. Mirrors the prod scenario `cargo run -p kithara-app → quit →
/// cargo run -p kithara-app` with persistent cache.
///
/// `mp3_with_extension` (URL `track.mp3`) is the **control** — replay
/// works today because the URL path carries `.mp3` and downstream code
/// can fall back to an extension-based mime hint. Keep it green so the
/// fix for the no-extension case doesn't regress this happy path.
///
/// `mp3_no_extension` (URL `streamhq?name=track.mp3`) is the **failing
/// case** — production track URLs on `cdn-edge.zvq.me/track/streamhq?id=*`
/// have no extension in the path, so the second session has nothing to
/// derive the codec from once the HTTP `Content-Type` header is gone.
/// Currently red: `TrackStatus::Failed("Probe failed: could not detect
/// codec")`.
///
/// `hls` exercises the HLS branch in the same restart shape so we catch
/// any regression in `track_replay_after_switch.rs`-adjacent code paths
/// when the cold-replay fix lands.
#[kithara::test(tokio, multi_thread, timeout(Duration::from_secs(180)))]
#[case::mp3_with_extension(mp3_with_extension().await; cfg(not(android)))]
#[case::mp3_no_extension(mp3_no_extension().await; cfg(not(android)))]
#[case::hls(hls().await; cfg(not(android)))]
#[case::android_mp3_with_extension(platform = android, mp3_with_extension().await)]
#[case::android_mp3_no_extension(platform = android, mp3_no_extension().await)]
#[case::android_hls(platform = android, hls().await)]
async fn file_replay_from_warm_cache(#[case] source: (TestServerHelper, Url)) {
    let (_helper, url) = source;

    let temp: TestTempDir = temp_dir();
    let cache_path = temp.path().to_path_buf();

    // session-1 ends with a synchronous durable `flush_now`, so by the
    // time it returns the cache is fully committed to disk; the warm
    // session below observes the written file directly (no flush timer).
    play_one_session(&url, &cache_path, 1.5, "session-1 cold cache").await;

    play_one_session(&url, &cache_path, 0.5, "session-2 warm cache").await;
}

#[derive(Clone, Copy, Debug)]
enum WarmReplayKind {
    Mp3WithExtension,
    Mp3NoExtension,
    Hls,
}

async fn replay_source(kind: WarmReplayKind) -> (TestServerHelper, Url) {
    let helper = TestServerHelper::new().await;
    let url = match kind {
        WarmReplayKind::Mp3WithExtension => helper.signal(SignalAsset::MP3_SINE880_48K_162S),
        WarmReplayKind::Mp3NoExtension => helper.streamhq(SignalAsset::MP3_SINE880_48K_162S),
        WarmReplayKind::Hls => {
            let builder = HlsFixtureBuilder::new()
                .variant_count(1)
                .segments_per_variant(8)
                .segment_duration_secs(2.0)
                .packaged_audio_aac_lc(44_100, 2);
            helper
                .create_hls(builder)
                .await
                .expect("create local HLS fixture")
                .master_url()
        }
    };
    (helper, url)
}

#[kithara::fixture]
async fn mp3_with_extension() -> (TestServerHelper, Url) {
    replay_source(WarmReplayKind::Mp3WithExtension).await
}

#[kithara::fixture]
async fn mp3_no_extension() -> (TestServerHelper, Url) {
    replay_source(WarmReplayKind::Mp3NoExtension).await
}

#[kithara::fixture]
async fn hls() -> (TestServerHelper, Url) {
    replay_source(WarmReplayKind::Hls).await
}
