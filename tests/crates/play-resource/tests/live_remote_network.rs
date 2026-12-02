#![cfg(not(target_arch = "wasm32"))]
#![forbid(unsafe_code)]

//! The two `resource_regressions` cases that read a real remote stream instead
//! or the prepared catalogue snapshot: one through `Resource` directly, one through the full
//! player and queue flow the GUI uses. Their local mirrors stay in
//! `resource_regressions.rs`; remote MP3 cases need the internet, and `zvq.me` URLs
//! need the corporate VPN on top.
//!
//! Compiled only into `network_manual`, which needs the `network-manual` feature.
use std::num::NonZeroUsize;

use kithara::{
    assets::{AssetStore, StorageBackend},
    audio::ReadOutcome,
    decode::DecoderBackend,
    download::{Downloader, DownloaderConfig},
    host::HostConfig,
    net::{HttpClient, NetOptions},
    platform::{
        CancelToken, time,
        time::{Duration, Instant},
    },
    play::{PlayWorker, PlayWorkerConfig, ResourceConfig, ResourceSrc},
    queue::{TrackSource, Transition},
};
use kithara_integration_tests::{
    hls_fixture::create_test_downloader, offline::OfflinePlayer, test_server::TestServerHelper,
};
use kithara_test_utils::{TestTempDir, temp_dir};
use tracing::debug;

use crate::bufpool_ext::{Pools, TestPools, pools};

fn asset_store(temp_dir: &TestTempDir, ephemeral: bool, pools: Pools) -> AssetStore<TestPools> {
    if ephemeral {
        AssetStore::builder(pools)
            .backend(StorageBackend::Memory)
            .cache_capacity(NonZeroUsize::new(4).expect("nonzero"))
            .max_assets(8)
            .build()
    } else {
        AssetStore::builder(pools)
            .backend(StorageBackend::Disk {
                root: temp_dir.path().to_path_buf(),
            })
            .build()
    }
}

/// Live remote streams through `ResourceConfig` — same code path as kithara-app.
/// No hint, no extension manipulation — exactly what the app does.
///
/// MP3 requests need the Zvuk CDN route. Plain HLS uses the build-time
/// decrypted catalogue snapshot; cold preparation requires production credentials.
// flash(false): live-internet sockets are invisible to the flash engine; virtual
// sleep/deadline would outrun the real download and fail spuriously.
#[kithara::test(
    tokio,
    flash(false),
    timeout(Duration::from_secs(30)),
    hang_timeout_secs(10)
)]
#[case::zvuk_160997949_mp3_symphonia(platform = not(android), "https://cdn-edge.zvq.me/track/streamhq?id=160997949", DecoderBackend::Symphonia)]
#[case::zvuk_160997949_mp3_apple(platform = apple, "https://cdn-edge.zvq.me/track/streamhq?id=160997949", DecoderBackend::Apple)]
#[case::zvuk_160997949_mp3_android(platform = android, "https://cdn-edge.zvq.me/track/streamhq?id=160997949", DecoderBackend::Android)]
#[case::prepared_zvuk_112355726_hls_symphonia(platform = not(android), "/assets/hls-zvuk-112355726/master.m3u8", DecoderBackend::Symphonia)]
#[case::prepared_zvuk_112355726_hls_apple(platform = apple, "/assets/hls-zvuk-112355726/master.m3u8",
        DecoderBackend::Apple
    )]
#[case::prepared_zvuk_112355726_hls_android(platform = android, "/assets/hls-zvuk-112355726/master.m3u8", DecoderBackend::Android)]
#[case::zvuk_27390231_symphonia(platform = not(android), "https://cdn-edge.zvq.me/track/streamhq?id=27390231", DecoderBackend::Symphonia)]
#[case::zvuk_27390231_apple(platform = apple, "https://cdn-edge.zvq.me/track/streamhq?id=27390231",
        DecoderBackend::Apple
    )]
#[case::zvuk_27390231_android(platform = android, "https://cdn-edge.zvq.me/track/streamhq?id=27390231", DecoderBackend::Android)]
#[case::zvuk_151585912_symphonia(platform = not(android), "https://cdn-edge.zvq.me/track/streamhq?id=151585912", DecoderBackend::Symphonia)]
#[case::zvuk_151585912_apple(platform = apple, "https://cdn-edge.zvq.me/track/streamhq?id=151585912",
        DecoderBackend::Apple
    )]
#[case::zvuk_151585912_android(platform = android, "https://cdn-edge.zvq.me/track/streamhq?id=151585912", DecoderBackend::Android)]
#[case::zvuk_125475417_symphonia(platform = not(android), "https://cdn-edge.zvq.me/track/streamhq?id=125475417", DecoderBackend::Symphonia)]
#[case::zvuk_125475417_apple(platform = apple, "https://cdn-edge.zvq.me/track/streamhq?id=125475417",
        DecoderBackend::Apple
    )]
#[case::zvuk_125475417_android(platform = android, "https://cdn-edge.zvq.me/track/streamhq?id=125475417", DecoderBackend::Android)]
async fn live_remote_resource_decodes_with_duration(
    #[case] url: &str,
    #[case] backend: DecoderBackend,
    temp_dir: TestTempDir,
) {
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    kithara_integration_tests::apple_warmup::warm_if_apple(backend);

    let server = TestServerHelper::new().await;
    let source_url = server
        .base_url()
        .join(url)
        .expect("catalogue or prepared source URL");
    let url = source_url.as_str();

    let pools = pools();
    let store = asset_store(&temp_dir, true, pools.clone());
    let net = NetOptions::builder()
        .inactivity_timeout(Duration::from_secs(25))
        .build();
    let downloader = Downloader::new(
        DownloaderConfig::for_client(HttpClient::new(net, pools.clone(), CancelToken::never()))
            .runtime(kithara::platform::tokio::runtime::Handle::current())
            .build(),
    );
    let config: ResourceConfig<TestPools> =
        ResourceConfig::for_src(ResourceSrc::parse(url).expect("valid URL"))
            .store(store)
            .downloader(downloader)
            .decoder(
                kithara::audio::AudioDecoderConfig::builder()
                    .backend(backend)
                    .build(),
            )
            .build();

    let mut resource = kithara_integration_tests::mock::open_resource(
        &config,
        &PlayWorker::new(PlayWorkerConfig::builder(pools).build()),
        kithara::play::TrackConfig::default(),
    )
    .await
    .unwrap_or_else(|e| panic!("{url}: Resource::new failed: {e}"));

    let duration = resource.duration();
    assert!(
        duration.is_some(),
        "{url}: duration must be reported (got None)"
    );
    let dur_secs = duration.expect("checked").as_secs_f64();
    assert!(
        dur_secs > 30.0,
        "{url}: expected duration > 30s for a real track, got {dur_secs:.1}s"
    );

    let deadline = Instant::now() + Duration::from_secs(20);
    let mut samples = 0usize;
    let mut buf = [0.0f32; 4096];
    loop {
        match resource.read(&mut buf) {
            Ok(ReadOutcome::Frames { count, .. }) => {
                let count = count.get();
                if count > 0 {
                    samples += count;
                }
            }
            Ok(ReadOutcome::Eof { .. }) => break,
            Ok(ReadOutcome::Pending { .. }) => {}
            Err(e) => panic!("{url}: decode error: {e}"),
        }
        if resource.position() >= Duration::from_secs(2) {
            break;
        }
        assert!(
            Instant::now() <= deadline,
            "{url}: timed out waiting for PCM data (pos={:?}, samples={samples})",
            resource.position()
        );
        time::sleep(Duration::from_millis(5)).await;
    }

    assert!(samples > 0, "{url}: must decode PCM samples");
    assert!(
        resource.position() >= Duration::from_secs(2),
        "{url}: must decode at least 2s, got {:?}",
        resource.position()
    );
}

/// Live MP3 metadata through the product queue and player composition.
/// `duration_seconds()` is the observation the GUI reads. These MP3 URLs need
/// the declared network-manual CDN route, without keyserver credentials.
// flash(false): live-internet sockets are invisible to the flash engine; a virtual
// 500ms pacing sleep would elapse before the real metadata fetch completes.
#[kithara::test(
    tokio,
    flash(false),
    timeout(Duration::from_secs(30)),
    hang_timeout_secs(10)
)]
#[case::zvuk_160997949_mp3_symphonia(platform = not(android), "https://cdn-edge.zvq.me/track/streamhq?id=160997949", DecoderBackend::Symphonia)]
#[case::zvuk_160997949_mp3_apple(platform = apple, "https://cdn-edge.zvq.me/track/streamhq?id=160997949", DecoderBackend::Apple)]
#[case::zvuk_160997949_mp3_android(platform = android, "https://cdn-edge.zvq.me/track/streamhq?id=160997949", DecoderBackend::Android)]
#[case::zvuk_125475417_symphonia(platform = not(android), "https://cdn-edge.zvq.me/track/streamhq?id=125475417", DecoderBackend::Symphonia)]
#[case::zvuk_125475417_apple(platform = apple, "https://cdn-edge.zvq.me/track/streamhq?id=125475417",
        DecoderBackend::Apple
    )]
#[case::zvuk_125475417_android(platform = android, "https://cdn-edge.zvq.me/track/streamhq?id=125475417", DecoderBackend::Android)]
async fn player_mp3_duration_matches_app_flow(
    #[case] url: &str,
    #[case] backend: DecoderBackend,
    temp_dir: TestTempDir,
) {
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    kithara_integration_tests::apple_warmup::warm_if_apple(backend);

    let pools = pools();
    let store = asset_store(&temp_dir, true, pools.clone());

    let harness = OfflinePlayer::new(HostConfig::offline(pools).build()).await;
    let player = harness.player();
    let config: ResourceConfig<TestPools> =
        ResourceConfig::for_src(ResourceSrc::parse(url).unwrap())
            .downloader(create_test_downloader())
            .store(store)
            .decoder(
                kithara::audio::AudioDecoderConfig::builder()
                    .backend(backend)
                    .build(),
            )
            .build();
    harness
        .with_queue(move |control| {
            let id = control
                .append(TrackSource::Config(Box::new(config)))
                .expect("append live remote resource");
            control
                .select(id, Transition::Crossfade)
                .expect("select live remote resource");
            control.play();
        })
        .await;

    while player.duration_seconds().is_none() {
        harness.render(512).await;
        time::sleep(Duration::from_millis(20)).await;
    }

    let dur = player.duration_seconds();
    debug!("{url} duration_seconds={dur:?}");
    assert!(
        dur.is_some(),
        "{url}: player.duration_seconds() must not be None"
    );
    let dur_secs = dur.expect("checked");
    assert!(dur_secs > 30.0, "{url}: expected >30s, got {dur_secs:.1}s");
    harness.close().await;
}
