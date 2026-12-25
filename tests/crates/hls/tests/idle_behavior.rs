use std::{
    fs,
    path::Path,
    sync::atomic::{AtomicBool, Ordering},
};

use kithara::{
    assets::{AssetStore, StorageBackend},
    audio::{AudioConfig, AudioControl},
    events::EventBus,
    hls::{AbrMode, Hls, HlsConfig},
    platform::{
        sync::Arc,
        time::{self, Duration},
        tokio::sync::broadcast::error::RecvError,
    },
    play::{PlayWorker, PlayWorkerConfig, TrackConfig},
};
use kithara_integration_tests::{
    CreatedHls, HlsFixtureBuilder, TestServerHelper,
    bufpool_ext::{TestPools, pools},
    event::TestEvent,
    hls_fixture::create_test_downloader,
    hls_server::packaged_hls,
};
use kithara_test_utils::{TestTempDir, temp_dir};

/// Install a panic hook that flips `flag` when a panic message contains
/// `marker`. It runs on every thread to catch audio worker panics that the
/// test thread misses. The previous hook stays chained so `cargo nextest`
/// prints the original stderr trace.
fn arm_panic_marker(marker: &'static str) -> Arc<AtomicBool> {
    let flag = Arc::new(AtomicBool::new(false));
    let flag_clone = Arc::clone(&flag);
    let prev = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let msg = info.to_string();
        if msg.contains(marker) {
            flag_clone.store(true, Ordering::SeqCst);
        }
        prev(info);
    }));
    flag
}

/// Bug #1 reproducer: an idle `Audio<Stream<Hls>>` must not trip
/// `HangWatchdogObserver`. After `preload()` returns, the PCM ring (~10
/// chunks) fills. Without a consumer, `DecoderNode::tick` returns
/// `TickResult::Waiting` and the scheduler reports `PassOutcome::Waiting`.
/// `HangWatchdogObserver::on_event` ticks on each report and panics at
/// `KITHARA_HANG_TIMEOUT_SECS=2`.
///
/// A direct `audio.read()` still drains the pre-filled ring after the worker
/// dies, hiding the panic from `Audio`. The global panic hook catches that
/// panic on any thread.
#[kithara::test(tokio, native, serial, timeout(Long), hang_timeout_secs(2))]
async fn idle_does_not_panic_hang_detector(
    #[future(awt)] packaged_hls: CreatedHls,
    temp_dir: TestTempDir,
) {
    let watchdog_fired = arm_panic_marker("HangDetector");

    let hls = packaged_hls;
    let pools = pools();
    let worker = PlayWorker::new(PlayWorkerConfig::builder(pools.clone()).build());
    let hls_config = HlsConfig::for_url(hls.master_url())
        .downloader(create_test_downloader())
        .store(
            AssetStore::builder(pools.clone())
                .backend(StorageBackend::Disk {
                    root: temp_dir.path().to_path_buf(),
                })
                .build(),
        )
        .pools(pools)
        .initial_abr_mode(AbrMode::manual(0))
        .build();

    let mut audio = kithara_integration_tests::mock::load_audio(
        &worker,
        (
            AudioConfig::<Hls<TestPools>>::for_stream(hls_config).build(),
            TrackConfig::default(),
        ),
    )
    .await
    .expect("audio creation");

    // Mirror the user-facing app: opening the audio handle implicitly
    // arms its scheduler slot through `preload()`. After that no consumer
    // pulls - exactly the "idle player" state where the watchdog must
    // not panic.
    let _ = audio.preload();

    // Absence-over-time assertion: the watchdog firing is not an event we
    // can recv - it flips `watchdog_fired` through the global panic hook. So we
    // let a bounded window (6s = 3× the 2s budget) elapse with nothing to
    // resolve. The audio worker is itself a flash participant: idle, it
    // re-polls on its own virtual `thread_sleep` deadlines, emitting
    // `SchedulerEvent::Waiting` and ticking `HangDetector` against the
    // virtual clock. Under flash this collapses to ~0 wall while still
    // advancing the virtual clock past the budget, giving the broken path
    // the full window to fire before we read the flag.
    let _ = time::timeout(Duration::from_secs(6), std::future::pending::<()>()).await;

    assert!(
        !watchdog_fired.load(Ordering::SeqCst),
        "HangWatchdogObserver panicked in the audio worker while the \
         player was idle (no consumer pulling). The scheduler keeps \
         producing TickResult::Waiting once the PCM ring is full; \
         hang_observer.rs ticks the watchdog on Waiting and panics at \
         the configured budget. This is the user-visible idle hang."
    );
}

/// Count files under `root`, excluding the asset store `_index/` directory.
/// That directory holds availability, LRU, and pin snapshots from the flush
/// hub, not prefetched media.
fn count_files_recursive(root: &Path) -> usize {
    let mut count = 0;
    let Ok(entries) = fs::read_dir(root) else {
        return 0;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            if path.file_name().is_some_and(|n| n == "_index") {
                continue;
            }
            count += count_files_recursive(&path);
        } else {
            count += 1;
        }
    }
    count
}

/// Bug #2 reproducer: `HlsVariant::dispatch` used to drain the full rebuilt
/// queue without checking reader position. An idle `Audio` handle then cached
/// the entire variant on disk.
///
/// Checks that `HlsConfig::look_ahead_bytes` caps idle prefetch to roughly
/// `look_ahead_bytes / segment_size` segments. Manual mode pins variant 0 to
/// exclude ABR-switch noise. The generous upper bound catches missing caps,
/// not tight tuning.
#[kithara::test(tokio, native, serial, timeout(Long))]
async fn idle_prefetch_is_capped(
    temp_dir: TestTempDir,
    #[future(awt)] capped_hls: (TestServerHelper, url::Url),
) {
    const LOOK_AHEAD_BYTES: u64 = 128 * 1024;
    let (_server, url) = capped_hls;
    // Shared bus so the downloader's per-fetch `DownloaderEvent`s reach a
    // root subscriber here - the real signal that prefetch is or is not
    // still running.
    let bus = EventBus::new(8192);
    let mut rx = bus.subscribe::<TestEvent>();
    let pools = pools();
    let worker = PlayWorker::new(PlayWorkerConfig::builder(pools.clone()).build());
    let hls_config = HlsConfig::for_url(url)
        .downloader(create_test_downloader())
        .store(
            AssetStore::builder(pools.clone())
                .backend(StorageBackend::Disk {
                    root: temp_dir.path().to_path_buf(),
                })
                .build(),
        )
        .pools(pools)
        .initial_abr_mode(AbrMode::manual(0))
        .download_batch_size(1)
        .look_ahead_bytes(LOOK_AHEAD_BYTES)
        .events(bus.clone())
        .build();

    let _audio = kithara_integration_tests::mock::load_audio(
        &worker,
        (
            AudioConfig::<Hls<TestPools>>::for_stream(hls_config)
                .events(bus.clone())
                .build(),
            TrackConfig::default(),
        ),
    )
    .await
    .expect("audio creation");

    /// Wait for prefetch quiescence using `DownloaderEvent` signals
    /// (Enqueued, Started, Completed). Events reset the window while fetching
    /// runs under the `look_ahead` cap. At the cap, dispatch stops and no more
    /// events arrive. A quiet window means idle. Under flash, wall time is
    /// near zero while the virtual clock jumps to the deadline.
    const SETTLE_WINDOW: Duration = Duration::from_secs(3);
    // An event arrived inside the window - a downloader one means prefetch
    // is still active, any other is ignored - or Lagged, which also means
    // "events are flowing": keep waiting. The bus closing or the settle
    // window elapsing with no event means prefetch has gone quiescent.
    while let Ok(Ok(_) | Err(RecvError::Lagged(_))) = time::timeout(SETTLE_WINDOW, rx.recv()).await
    {
    }

    let files = count_files_recursive(temp_dir.path());

    /// Measured: the cap honored lands 10 files, and a look-ahead wide
    /// enough to cover the whole variant lands 28. The budget sits between
    /// them with room on both sides. The `_index/` dir (availability.bin /
    /// lru.bin / pins.bin written by the asset store's flush hub) is
    /// bookkeeping, not prefetched media, so it is excluded from the count.
    const PREFETCH_FILE_CAP: usize = 15;
    assert!(
        files <= PREFETCH_FILE_CAP,
        "expected idle prefetch capped at <={PREFETCH_FILE_CAP} files \
         with look_ahead_bytes={LOOK_AHEAD_BYTES} over a {SEGMENTS}-segment \
         variant, got {files} files on disk — HlsVariant::dispatch is \
         draining the full segment queue without honoring the byte-ahead cap"
    );
}

const SEGMENTS: usize = 24;

#[kithara::fixture]
async fn capped_hls() -> (TestServerHelper, url::Url) {
    let server = TestServerHelper::new().await;
    // A variant long enough that "stopped at the cap" and "drained the
    // whole thing" cannot be confused. One variant at the encoder's
    // default 128 kbit/s puts roughly 32 KiB in each 2 s segment, so the
    // look-ahead below buys a handful of them out of SEGMENTS - the gap
    // is wide enough that the exact segment size does not matter.
    let created = server
        .create_hls(
            HlsFixtureBuilder::new()
                .variant_count(1)
                .segments_per_variant(SEGMENTS)
                .segment_duration_secs(2.0)
                .variant_bandwidths(vec![128_000])
                .packaged_audio_aac_lc(44_100, 2),
        )
        .await
        .expect("create the capped-prefetch fixture");
    let url = created.master_url();
    (server, url)
}
