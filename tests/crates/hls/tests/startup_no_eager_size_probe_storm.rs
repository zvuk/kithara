use kithara::{
    assets::{AssetStore, StorageBackend},
    audio::{AudioConfig, AudioRead, ReadOutcome},
    decode::DecoderBackend,
    hls::{AbrMode, Hls, HlsConfig},
    platform::{CancelToken, time::Duration, tokio::task::spawn_blocking},
    play::{PlayWorker, PlayWorkerConfig, TrackConfig},
    stream::{AudioCodec, ContainerFormat, MediaInfo},
};
use kithara_integration_tests::{
    CreatedHls, HlsFixtureBuilder, TestServerHelper,
    bufpool_ext::{TestPools, pools},
    fixture_protocol::DataMode,
    hls_fixture::create_test_downloader,
};
use kithara_test_utils::TestTempDir;
use tracing::info;

const VARIANT_COUNT: usize = 3;
const SEGMENTS_PER_VARIANT: usize = 6;
const ACTIVE_VARIANT: usize = 0;
const SAMPLE_RATE: u32 = 44_100;
const CHANNELS: u16 = 2;

#[derive(Clone, Copy, Debug)]
enum StartupFixture {
    WavFileLike,
    FlacFmp4,
}

impl StartupFixture {
    fn build(self) -> HlsFixtureBuilder {
        let builder = HlsFixtureBuilder::new()
            .variant_count(VARIANT_COUNT)
            .segments_per_variant(SEGMENTS_PER_VARIANT)
            .segment_duration_secs(0.25)
            .variant_bandwidths(vec![128_000, 192_000, 256_000]);
        match self {
            Self::WavFileLike => builder.data_mode(DataMode::SawWav {
                sample_rate: SAMPLE_RATE,
                channels: CHANNELS,
            }),
            Self::FlacFmp4 => builder.packaged_audio_flac(SAMPLE_RATE, CHANNELS),
        }
    }

    const fn media_info(self) -> MediaInfo {
        match self {
            Self::WavFileLike => MediaInfo::builder()
                .maybe_codec(Some(AudioCodec::Pcm))
                .maybe_container(Some(ContainerFormat::Wav))
                .build(),
            Self::FlacFmp4 => MediaInfo::builder()
                .maybe_codec(Some(AudioCodec::Flac))
                .maybe_container(Some(ContainerFormat::Fmp4))
                .build(),
        }
    }
}

/// Guard for the S13 lazy-size startup contract.
///
/// Startup must not issue eager size probes for either file-like WAV or
/// segment-aware fMP4. Exact sizes are resolved only when a seek/read path
/// actually needs them.
#[kithara::test(tokio, native, serial, timeout(Duration::from_secs(30)))]
#[case::wav_file_like(StartupFixture::WavFileLike, wav_startup().await; cfg(not(android)))]
#[case::flac_fmp4(StartupFixture::FlacFmp4, flac_startup().await; cfg(not(android)))]
#[cfg(not(target_arch = "wasm32"))]
#[case::android_wav_file_like(platform = android, StartupFixture::WavFileLike, wav_startup().await)]
#[case::android_flac_fmp4(platform = android, StartupFixture::FlacFmp4, flac_startup().await)]
async fn startup_issues_no_eager_size_probe_storm(
    #[case] fixture: StartupFixture,
    #[case] prepared: (TestServerHelper, CreatedHls),
) {
    let (helper, created) = prepared;
    let url = created.master_url();
    info!(
        ?fixture,
        %url,
        variants = VARIANT_COUNT,
        segments = SEGMENTS_PER_VARIANT,
        "HLS server ready"
    );

    let temp_dir = TestTempDir::new();
    let cancel = CancelToken::never();
    let pools = pools();
    let worker = PlayWorker::new(
        PlayWorkerConfig::builder(pools.clone())
            .cancel(cancel.clone())
            .build(),
    );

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
        .cancel(cancel)
        .initial_abr_mode(AbrMode::manual(ACTIVE_VARIANT))
        .build();

    let config = (
        AudioConfig::<Hls<TestPools>>::for_stream(hls_config)
            .media_info(fixture.media_info())
            .decoder(
                kithara::audio::AudioDecoderConfig::builder()
                    .backend(DecoderBackend::default())
                    .build(),
            )
            .build(),
        TrackConfig::builder().block_on_underrun(true).build(),
    );

    // NOTE: this is the historical storm seam. Keep creation and first-frame
    // decode ahead of the counter read so both construction-time and startup
    // read-time probes are visible.
    let mut audio = kithara_integration_tests::mock::load_audio(&worker, config)
        .await
        .expect("create Audio<Stream<Hls>> pipeline");

    // NOTE: drive to the first decoded frame without a sleep, so the active
    // variant prefix is loaded before reading counters.
    let audio = spawn_blocking(move || {
        let mut buf = vec![0.0f32; 4096];
        match audio.read(&mut buf) {
            Ok(ReadOutcome::Frames { count, .. }) => {
                info!(frames = count.get(), "first decoded audio frame");
            }
            Ok(ReadOutcome::Pending { .. }) => {
                panic!("read returned Pending with block_on_underrun before first frame");
            }
            Ok(ReadOutcome::Eof { .. }) => {
                panic!("read returned Eof before any frame");
            }
            Err(e) => panic!("read error before first frame: {e}"),
        }
        audio
    })
    .await
    .expect("spawn_blocking first-frame read panicked");
    drop(audio);

    let total = helper.total_size_probe_count(&created);
    let active = helper.variant_size_probe_count(&created, ACTIVE_VARIANT);
    let non_active: Vec<u64> = (0..VARIANT_COUNT)
        .filter(|&v| v != ACTIVE_VARIANT)
        .map(|v| helper.variant_size_probe_count(&created, v))
        .collect();

    info!(
        total,
        active,
        ?non_active,
        "size-probe counts before first audio"
    );

    let storm_bound =
        u64::try_from(VARIANT_COUNT * SEGMENTS_PER_VARIANT).expect("small fixture size");

    // NOTE: no all-variant storm.
    assert!(
        total < storm_bound,
        "eager size-probe storm: server saw {total} size-probes before first audio \
         for {fixture:?} \
         (active variant {ACTIVE_VARIANT} = {active}, non-active = {non_active:?}); \
         expected < {storm_bound} (= {VARIANT_COUNT} variants * {SEGMENTS_PER_VARIANT} segments). \
         The startup estimator is probing every segment of every variant.",
    );

    assert_eq!(
        total, 0,
        "HLS startup must not issue eager size-probes before first audio \
         for {fixture:?} \
         (active variant {ACTIVE_VARIANT} = {active}, non-active = {non_active:?})",
    );

    // NOTE: non-active variants must never be probed at startup.
    let non_active_total: u64 = non_active.iter().sum();
    assert_eq!(
        non_active_total, 0,
        "non-active variants received {non_active_total} size-probes before first audio \
         (per-variant = {non_active:?}); expected 0 — only the active variant's prefix \
         should resolve. The startup estimator is probing inactive variants.",
    );
}

async fn startup(fixture: StartupFixture) -> (TestServerHelper, CreatedHls) {
    let helper = TestServerHelper::new().await;
    let created = helper
        .create_hls(fixture.build())
        .await
        .expect("create HLS fixture");
    (helper, created)
}

#[kithara::fixture]
async fn wav_startup() -> (TestServerHelper, CreatedHls) {
    startup(StartupFixture::WavFileLike).await
}

#[kithara::fixture]
async fn flac_startup() -> (TestServerHelper, CreatedHls) {
    startup(StartupFixture::FlacFmp4).await
}
