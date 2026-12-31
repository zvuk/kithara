#![cfg(not(target_arch = "wasm32"))]

use std::num::NonZeroU32;

use kithara::{
    abr::AbrMode,
    assets::{AssetStore, FlushHub, FlushPolicy, StorageBackend},
    decode::DecoderBackend,
    download::{Downloader, DownloaderConfig},
    host::{HostConfig, HostSettings},
    net::{HttpClient, NetOptions},
    platform::{
        CancelToken,
        time::{Duration, Instant, WallInstant, sleep},
    },
    play::{PlayWorker, PlayWorkerConfig},
    queue::TrackSource,
};
use kithara_app::{
    config::AppConfig,
    pools::{PoolsSection, build as app_pools},
};
use kithara_integration_tests::{
    bufpool_ext::pools as test_pools,
    disk_asset_store, kithara,
    offline::{OfflinePlayer, app_drm, app_track_source, prod_document},
    swallow_detector::assert_no_committed_swallow,
    usdt_trace,
};
use kithara_test_utils::TestTempDir;
use tracing::info;

use super::prod_network::PROD_DRM_TRACK;

const OUT_RATE: u32 = 44_100;
const BLOCK_FRAMES: usize = 512;
/// Playhead advances ~0.1 s per `PlayheadWrite::advance` event.
/// A larger single forward step is the swallow bug (`app.log` saw +10.4 s).
const MAX_COMMITTED_STEP_SECS: f64 = 1.5;

#[kithara::test(tokio, flash(false), timeout(Network))]
#[case::symphonia(DecoderBackend::Symphonia)]
#[case::apple(platform = apple, DecoderBackend::Apple)]
async fn zvuk_prod_flac_no_swallow(#[case] backend: DecoderBackend) {
    const BLOCKS_PER_WINDOW: usize = 8;
    /// Play long enough to cover the "skip recurs every ~30 s" window observed
    /// in production (app.log 2026-05-27).
    const PLAY_SECS: f64 = 90.0;
    const COMMIT_DEADLINE: Duration = Duration::from_secs(10);

    #[cfg(any(target_os = "macos", target_os = "ios"))]
    kithara_integration_tests::apple_warmup::warm_if_apple(backend).await;

    let pools = app_pools(&PoolsSection::default()).expect("build app pool region");
    let net = NetOptions::builder().is_insecure(true).build();
    let client = HttpClient::new(net, pools.clone(), CancelToken::never());
    let downloader = Downloader::new(
        DownloaderConfig::for_client(client.clone())
            .runtime(kithara::platform::tokio::runtime::Handle::current())
            .build(),
    );
    let flush_hub = FlushHub::new(CancelToken::never(), FlushPolicy::default());
    let shutdown = CancelToken::never();
    let document = prod_document();
    let temp = TestTempDir::new();
    let store = AssetStore::builder(pools.clone())
        .cancel(shutdown.child())
        .backend(StorageBackend::Disk {
            root: temp.path().join("app"),
        })
        .flush_hub(flush_hub)
        .layouts(document.asset_layouts())
        .build();
    let worker = PlayWorker::new(
        PlayWorkerConfig::builder(pools)
            .cancel(shutdown.child())
            .build(),
    );
    let config = AppConfig::builder()
        .drm(app_drm(&document, &client, &shutdown))
        .net(client)
        .downloader(downloader)
        .shutdown(shutdown)
        .worker(worker)
        .store(store)
        .build();
    let TrackSource::Config(cfg) = app_track_source(
        PROD_DRM_TRACK,
        &config,
        disk_asset_store(temp.path().join("playback")),
        backend,
        AbrMode::Auto(None),
        Some("t0"),
    ) else {
        panic!("expected an HLS config source for {PROD_DRM_TRACK}");
    };

    let trace = usdt_trace::scope();

    let player = OfflinePlayer::new(
        HostConfig::offline(test_pools())
            .settings(
                HostSettings::builder()
                    .sample_rate(NonZeroU32::new(OUT_RATE).expect("output rate is non-zero"))
                    .build(),
            )
            .build(),
    )
    .await;
    let id = player.load_config(*cfg).await;
    player
        .render_until_current(id, BLOCK_FRAMES, WallInstant::now() + COMMIT_DEADLINE)
        .await;

    // User scenario: switch quality to Lossless once. Pin the FLAC variant
    // (by codec/container, else the highest-bandwidth variant) and leave it -
    // no further ABR, no seeks.
    let abr = player
        .player()
        .current_abr_handle()
        .expect("HLS track exposes an ABR handle");
    let variants = abr.variants();
    let is_flac = |s: &Option<String>| {
        s.as_deref()
            .is_some_and(|c| c.to_ascii_lowercase().contains("flac"))
    };
    let flac_idx = variants
        .iter()
        .find(|v| is_flac(&v.codecs) || is_flac(&v.container))
        .or_else(|| variants.iter().max_by_key(|v| v.bandwidth_bps.unwrap_or(0)))
        .map_or_else(
            || panic!("no lossless/top variant among {} variants", variants.len()),
            |v| v.variant_index.get(),
        );
    abr.set_mode(AbrMode::manual(flac_idx))
        .unwrap_or_else(|e| panic!("pin lossless variant {flac_idx} failed: {e:?}"));
    info!(
        flac_idx,
        variant_count = variants.len(),
        "pinned Lossless (FLAC) variant"
    );

    // Pace each render window at ~1x wall clock so the real-time deadline is
    // exercised - the condition under which the playhead swallows.
    let window_secs = (BLOCKS_PER_WINDOW * BLOCK_FRAMES) as f64 / f64::from(OUT_RATE);
    let windows = (PLAY_SECS / window_secs).ceil() as u64;
    for _ in 0..windows {
        let started = Instant::now();
        for _ in 0..BLOCKS_PER_WINDOW {
            let _ = player.render(BLOCK_FRAMES).await;
        }
        let elapsed = started.elapsed().as_secs_f64();
        if window_secs > elapsed {
            sleep(Duration::from_secs_f64(window_secs - elapsed)).await;
        }
    }

    assert_no_committed_swallow(
        &trace.events(),
        Duration::from_secs_f64(MAX_COMMITTED_STEP_SECS),
    );
    player.close().await;
}
