#![cfg(not(any(target_os = "android", target_os = "ios")))]
#![cfg(not(target_arch = "wasm32"))]

use kithara::{
    abr::AbrMode,
    assets::{AssetStore, FlushHub, FlushPolicy, StorageBackend},
    decode::DecoderBackend,
    download::{Downloader, DownloaderConfig},
    host::HostConfig,
    net::NetOptions,
    platform::{
        CancelToken,
        time::{Duration, Instant, WallInstant},
    },
    play::{PlayWorker, PlayWorkerConfig, policy::DomainKeyPolicy},
    queue::{Queue, QueueConfig, QueueControl, Transition},
};
use kithara_app::{
    config::{AppConfig, AppDrm},
    pools::{PoolsSection, build as app_pools},
};
use kithara_integration_tests::{
    TestServerHelper,
    fixture_protocol::DelayRule,
    kithara, mixed_codec_ladder_encrypted,
    offline::{OfflineQueue, QueueTicker, RENDER_PACE, app_track_source},
    waits::{
        wait_for_loaded_event, wait_for_position_at_least, wait_for_position_event,
        wait_for_position_near_event,
    },
};
use kithara_test_utils::{TestTempDir, Xorshift64, temp_dir};
use url::Url;

/// Local mirror of the `track_plays_end_to_end` seek scenario.
/// Loads, plays past 0.5s, and runs three seed-42 seeks. Each seek must land
/// near target and resume progress. This hung on CDN with `AbrMode::manual(2)`.
///
/// Variant 2 is the top AAC variant, below the FLAC variant used by auto.
///
/// `app_track_source` mirrors `kithara-app` `build_source` using shared
/// `AppConfig` resources, so only the network differs from e2e. Data and
/// uniform latency do NOT reproduce the stall. A mid-body stall does, pinned
/// by `playlist_stall_fails_load` and kithara-net `*_when_body_stalls` tests.
/// This mirror pins healthy playback across decoder and ABR axes.
async fn drm_source(delay_ms: Option<u64>) -> (TestServerHelper, Url) {
    let helper = TestServerHelper::new().await;
    let mut builder = mixed_codec_ladder_encrypted();
    if let Some(delay_ms) = delay_ms {
        builder = builder.push_delay_rule(DelayRule {
            delay_ms,
            ..DelayRule::default()
        });
    }
    let created = helper
        .create_hls(builder)
        .await
        .expect("create encrypted HLS fixture");
    let url = created.master_url();
    (helper, url)
}

#[kithara::fixture]
async fn drm_track() -> (TestServerHelper, Url) {
    drm_source(None).await
}

#[kithara::fixture]
async fn delayed_drm_track() -> (TestServerHelper, Url) {
    drm_source(Some(150)).await
}

#[kithara_test_utils::kithara::hang_watchdog(ctx = String)]
async fn run_seek_scenario(
    helper: &TestServerHelper,
    url: &Url,
    backend: DecoderBackend,
    abr: AbrMode,
    temp: TestTempDir,
) {
    let wall = WallInstant::now();
    let clock = Instant::now();
    let pools = app_pools(&PoolsSection::default()).expect("build app pool region");
    let net = NetOptions::builder().is_insecure(true).build();
    let client = helper.modeled_client(net, CancelToken::never());
    let downloader = Downloader::new(
        DownloaderConfig::for_client(client.clone())
            .runtime(kithara::platform::tokio::runtime::Handle::current())
            .build(),
    );
    let flush_hub = FlushHub::new(CancelToken::never(), FlushPolicy::default());
    let shutdown = CancelToken::never();
    let store = AssetStore::builder(pools.clone())
        .cancel(shutdown.child())
        .backend(StorageBackend::Disk {
            root: temp.path().to_path_buf(),
        })
        .segment_reservation(0)
        .flush_hub(flush_hub)
        .build();
    let worker = PlayWorker::new(
        PlayWorkerConfig::builder(pools)
            .cancel(shutdown.child())
            .build(),
    );
    let session_pools = worker.pools().clone();
    let config = AppConfig::builder()
        // The fixture serves its own AES-128 keys; no provider claims 127.0.0.1.
        .drm(AppDrm::new(DomainKeyPolicy::new(Vec::new())))
        .net(client)
        .downloader(downloader)
        .shutdown(shutdown)
        .worker(worker.clone())
        .store(store)
        .build();

    let session_config = HostConfig::offline(session_pools).build();
    let player = kithara::play::ResourcePrep::builder()
        .worker(worker)
        .build();
    let queue = OfflineQueue::paced(
        session_config,
        Queue::new(
            QueueConfig::builder()
                .prep(player)
                .store(config.store.clone())
                .downloader(config.downloader.clone())
                .build(),
        ),
        RENDER_PACE,
    )
    .await
    .expect("create product offline queue");
    let mut tick_handle = QueueTicker::spawn(queue.control(), Duration::from_millis(50));

    let source = app_track_source(
        url.as_str(),
        &config,
        config.store.clone(),
        backend,
        abr,
        None,
    );

    let mut rx = queue.subscribe();
    let id = queue
        .run(move |q| q.append(source))
        .await
        .expect("append packaged DRM track");
    wait_for_loaded_event(
        &mut rx,
        &queue,
        id,
        Duration::from_secs(30),
        Duration::from_millis(500),
    )
    .await
    .unwrap_or_else(|e| panic!("load fail: {e}"));

    queue
        .run(move |q| q.select(id, Transition::None))
        .await
        .expect("select");
    queue.run(QueueControl::play).await;
    wait_for_position_at_least(&queue, 0.5, Duration::from_secs(15))
        .await
        .unwrap_or_else(|e| panic!("play fail: {e}"));

    let duration = queue
        .duration_seconds()
        .expect("duration known after Loaded");
    let mut rng = Xorshift64::new(42);
    for i in 0..3 {
        hang_tick!(format!("packaged DRM seek iteration {i}"));
        let target = duration * rng.range_f64(0.05, 0.95);
        // Through the host owner, as the app seeks and as every other
        // control call here does. Called directly, the seek waits for the
        // queue's owner inside the test's own poll.
        let mut seek_rx = queue.subscribe();
        queue.run(move |q| q.seek(target)).await.expect("seek");
        hang_reset!();
        let before =
            wait_for_position_near_event(&mut seek_rx, &queue, target, 1.0, Duration::from_secs(5))
                .await
                .unwrap_or_else(|e| panic!("seek #{i} to {target:.1}s fail: {e}"));
        hang_reset!();
        let after =
            wait_for_position_event(&mut seek_rx, &queue, before + 0.5, Duration::from_secs(5))
                .await
                .unwrap_or_else(|e| panic!("seek #{i} hang: {e}"));
        hang_reset!();
        assert!(
            after - before >= 0.5,
            "seek #{i} hang: {before:.2}→{after:.2}"
        );
    }

    queue.run(move |q| q.remove(id)).await.expect("remove");
    tick_handle.stop().await;
    queue.close().await;
    let worker = config.worker.clone();
    let store = config.store.clone();
    drop(config);
    let mut released = kithara::platform::tokio::task::spawn_sync(move || {
        worker
            .shutdown_and_join()
            .expect("DRM seek worker teardown");
        store.close()
    })
    .await
    .expect("DRM seek teardown task");
    assert!(released.changed().await.is_err(), "DRM seek cache release");
    eprintln!(
        "DRM_SEEK_TIMING wall_ns={} clock_ns={}",
        wall.elapsed().as_nanos(),
        clock.elapsed().as_nanos(),
    );
}

#[kithara::test(
    timeout(Long),
    tracing("kithara_queue=debug,kithara_hls=debug,kithara_audio=debug"),
    tokio
)]
#[case::symphonia_auto(DecoderBackend::Symphonia, AbrMode::Auto(None))]
#[case::symphonia_locked_low(DecoderBackend::Symphonia, AbrMode::manual(0))]
#[case::symphonia_locked_high(DecoderBackend::Symphonia, AbrMode::manual(2))]
#[case::apple_auto(platform = apple, DecoderBackend::Apple, AbrMode::Auto(None))]
#[case::apple_locked_low(platform = apple, DecoderBackend::Apple, AbrMode::manual(0))]
#[case::apple_locked_high(platform = apple, DecoderBackend::Apple, AbrMode::manual(2))]
async fn drm_seek_resumes(
    #[future(awt)] drm_track: (TestServerHelper, Url),
    #[case] backend: DecoderBackend,
    #[case] abr: AbrMode,
    temp_dir: TestTempDir,
) {
    let (helper, url) = drm_track;
    run_seek_scenario(&helper, &url, backend, abr, temp_dir).await;
}

#[kithara::test(
    timeout(Long),
    tracing("kithara_queue=debug,kithara_hls=debug,kithara_audio=debug"),
    tokio
)]
#[case::symphonia_auto(DecoderBackend::Symphonia, AbrMode::Auto(None))]
#[case::symphonia_locked_low(DecoderBackend::Symphonia, AbrMode::manual(0))]
#[case::symphonia_locked_high(DecoderBackend::Symphonia, AbrMode::manual(2))]
#[case::apple_auto(platform = apple, DecoderBackend::Apple, AbrMode::Auto(None))]
#[case::apple_locked_low(platform = apple, DecoderBackend::Apple, AbrMode::manual(0))]
#[case::apple_locked_high(platform = apple, DecoderBackend::Apple, AbrMode::manual(2))]
async fn drm_seek_resumes_delayed_cdn(
    #[future(awt)] delayed_drm_track: (TestServerHelper, Url),
    #[case] backend: DecoderBackend,
    #[case] abr: AbrMode,
    temp_dir: TestTempDir,
) {
    let (helper, url) = delayed_drm_track;
    run_seek_scenario(&helper, &url, backend, abr, temp_dir).await;
}
