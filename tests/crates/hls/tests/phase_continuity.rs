use std::num::{NonZeroU32, NonZeroUsize};

use kithara::{
    abr::AbrMode,
    assets::{AssetStore, StorageBackend},
    audio::{AudioConfig, AudioControl, AudioRead, AudioSession},
    decode::DecoderBackend,
    hls::{Hls, HlsConfig},
    platform::{CancelToken, time::Duration},
    play::{PlayWorker, PlayWorkerConfig, TrackConfig},
    stream::AudioCodec,
};
#[cfg(any(target_os = "android", target_os = "ios", target_os = "macos"))]
use kithara_integration_tests::auto;
use kithara_integration_tests::{
    CreatedHls, HlsFixtureBuilder, TestServerHelper,
    bufpool_ext::{TestPools, pools},
    fixture_protocol::{
        GaplessEncoding, PackagedAudioRequest, PackagedAudioSource, PackagedSignal,
    },
    hls_fixture::create_test_downloader,
    hls_server::aes128_encryption,
    phase_continuity::{CHANNELS, FREQ_HZ, SAMPLE_RATE, SinePhaseSpec, scripted_phase_scan},
};
use kithara_test_utils::TestTempDir;
use tracing::{info, warn};

const SEGMENT_DURATION_SECS: f64 = 2.0;
const SEGMENTS_PER_VARIANT: usize = 30;
const VARIANT_COUNT: usize = 3;
/// Highest-quality variant index. Production zvuk masters put FLAC lossless
/// on the top variant above the AAC ladder; [`Fixture::AacWithFlacTop`]
/// mirrors that and `Manual(TOP_VARIANT)` selects it.
const TOP_VARIANT: usize = VARIANT_COUNT - 1;

#[derive(Debug, Clone, Copy)]
enum Codec {
    AacLc,
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    AacHe,
    AacHeV2,
    Flac,
}

#[derive(Debug, Clone, Copy)]
enum Fixture {
    /// One codec across all variants.
    Single(Codec),
    /// AAC on the lower variants + FLAC lossless on the top variant, the same
    /// 440 Hz sine encoded into every variant. Mirrors production masters where
    /// "switch to highest quality" is a cross-codec AAC→FLAC variant change.
    AacWithFlacTop,
    /// HE-AAC v2 on the lower variants + FLAC on the top variant, every
    /// variant padded by the same encoder delay and declaring its whole
    /// leading delay in an MP4 edit list.
    EditListedHeV2WithFlacTop,
    UndeclaredHeV2WithFlacTop,
    NativeEditListedHeV2WithFlacTop,
}

fn e2e(mode: AbrMode) -> Vec<(AbrMode, f64)> {
    vec![(mode, 0.0)]
}

#[cfg(any(target_os = "macos", target_os = "ios"))]
mod apple {
    use kithara::abr::AbrMode;
    use kithara_integration_tests::{CreatedHls, TestServerHelper};

    use super::{Codec, Fixture, phase_server};

    /// Single seek, no variant change (legacy `*_1seek` coverage).
    pub(super) fn one_seek() -> Vec<(AbrMode, f64)> {
        vec![(AbrMode::manual(0), 0.0), (AbrMode::manual(0), 0.5)]
    }

    #[kithara::fixture]
    pub(super) async fn he_v1_source() -> (TestServerHelper, CreatedHls) {
        phase_server(Fixture::Single(Codec::AacHe), None, false).await
    }
}

/// Play the lower variant through the first half, then switch to the top
/// variant and play to the end. On [`Fixture::AacWithFlacTop`] this is the
/// production "switch to highest quality" AAC→FLAC change.
fn switch_to_top_mid() -> Vec<(AbrMode, f64)> {
    vec![
        (AbrMode::manual(0), 0.0),
        (AbrMode::manual(TOP_VARIANT), 0.5),
    ]
}

/// Eight scripted seeks with variant switches at every step (increasing
/// fractions partition the track, so total read ≈ one pass). Replaces the
/// legacy `*_10seek` random cycling with a deterministic, switch-heavy script.
fn multi_switch() -> Vec<(AbrMode, f64)> {
    vec![
        (AbrMode::manual(0), 0.05),
        (AbrMode::manual(TOP_VARIANT), 0.18),
        (AbrMode::manual(1), 0.31),
        (AbrMode::manual(TOP_VARIANT), 0.44),
        (AbrMode::manual(0), 0.57),
        (AbrMode::manual(TOP_VARIANT), 0.70),
        (AbrMode::manual(1), 0.83),
        (AbrMode::manual(TOP_VARIANT), 0.93),
    ]
}

/// Eight scripted seeks that keep `mode` constant (Auto stays Auto): replaces
/// the legacy auto `*_10seek` which seeked without switching variants.
#[cfg(any(target_os = "android", target_os = "macos", target_os = "ios"))]
fn seeks_no_switch(mode: AbrMode) -> Vec<(AbrMode, f64)> {
    (1..=8).map(|i| (mode, f64::from(i) * 0.11)).collect()
}

fn build_fixture(fixture: Fixture, bit_rate: Option<u64>, drm: bool) -> HlsFixtureBuilder {
    let b = HlsFixtureBuilder::new()
        .variant_count(VARIANT_COUNT)
        .segments_per_variant(SEGMENTS_PER_VARIANT)
        .segment_duration_secs(SEGMENT_DURATION_SECS);
    let b = match fixture {
        Fixture::Single(Codec::AacLc) => {
            b.packaged_audio_sine_aac_lc(SAMPLE_RATE, CHANNELS, FREQ_HZ)
        }
        #[cfg(any(target_os = "macos", target_os = "ios"))]
        Fixture::Single(Codec::AacHe) => b.packaged_audio_signal_aac_he(
            SAMPLE_RATE,
            CHANNELS,
            PackagedSignal::Sine { freq_hz: FREQ_HZ },
        ),
        Fixture::Single(Codec::AacHeV2) => b.packaged_audio_signal_aac_he_v2(
            SAMPLE_RATE,
            CHANNELS,
            PackagedSignal::Sine { freq_hz: FREQ_HZ },
        ),
        Fixture::Single(Codec::Flac) => b.packaged_audio_sine_flac(SAMPLE_RATE, CHANNELS, FREQ_HZ),
        Fixture::AacWithFlacTop => b
            .packaged_audio_sine_aac_lc(SAMPLE_RATE, CHANNELS, FREQ_HZ)
            .override_variant_codec(TOP_VARIANT, AudioCodec::Flac),
        Fixture::EditListedHeV2WithFlacTop | Fixture::NativeEditListedHeV2WithFlacTop => b
            .packaged_audio(PackagedAudioRequest {
                codec: AudioCodec::AacHeV2,
                gapless_encoding: GaplessEncoding::Edts,
                bit_rate: Some(32_000),
                encoder_delay: if matches!(fixture, Fixture::EditListedHeV2WithFlacTop) {
                    NonZeroU32::new(2_112)
                } else {
                    None
                },
                start_frame: None,
                timescale: Some(SAMPLE_RATE),
                trailing_delay: None,
                source: PackagedAudioSource::Signal(PackagedSignal::Sine { freq_hz: FREQ_HZ }),
                variant_overrides: Vec::new(),
                channels: CHANNELS,
                sample_rate: SAMPLE_RATE,
            })
            .override_variant_codec(TOP_VARIANT, AudioCodec::Flac),
        Fixture::UndeclaredHeV2WithFlacTop => b
            .packaged_audio_signal_aac_he_v2(
                SAMPLE_RATE,
                CHANNELS,
                PackagedSignal::Sine { freq_hz: FREQ_HZ },
            )
            .override_variant_codec(TOP_VARIANT, AudioCodec::Flac),
    };
    let b = b.packaged_audio_bit_rate(bit_rate);
    if drm {
        b.encryption(aes128_encryption())
    } else {
        b
    }
}

async fn phase_server(
    fixture: Fixture,
    bit_rate: Option<u64>,
    drm: bool,
) -> (TestServerHelper, CreatedHls) {
    let helper = TestServerHelper::new().await;
    let created = helper
        .create_hls(build_fixture(fixture, bit_rate, drm))
        .await
        .expect("create sine HLS fixture");

    (helper, created)
}

async fn run_case(
    fixture: Fixture,
    backend: DecoderBackend,
    ephemeral: bool,
    drm: bool,
    scenario: Vec<(AbrMode, f64)>,
    server: (TestServerHelper, CreatedHls),
) {
    run_case_paced(fixture, backend, ephemeral, drm, scenario, server, None).await;
}

/// `run_case` with an optional consumer pace: a real sleep after every
/// 128-frame read, emulating the full-suite CPU contention where the
/// consumer lags the producer and the outlet ring fills. Used by the
/// paced diagnostic cases to reproduce the load-gated recreate-seam
/// drift in isolation.
async fn run_case_paced(
    fixture: Fixture,
    backend: DecoderBackend,
    ephemeral: bool,
    drm: bool,
    scenario: Vec<(AbrMode, f64)>,
    server: (TestServerHelper, CreatedHls),
    pace: Option<Duration>,
) {
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    kithara_integration_tests::apple_warmup::warm_if_apple(backend);

    let (_helper, created) = server;

    let temp_dir = TestTempDir::new();
    let cancel = CancelToken::never();
    let pools = pools();
    let store = if ephemeral {
        AssetStore::builder(pools.clone())
            .backend(StorageBackend::Memory)
            .cache_capacity(NonZeroUsize::new(SEGMENTS_PER_VARIANT + 10).expect("nonzero"))
            .build()
    } else {
        AssetStore::builder(pools.clone())
            .backend(StorageBackend::Disk {
                root: temp_dir.path().into(),
            })
            .build()
    };
    let initial_mode = scenario.first().map_or_else(AbrMode::default, |&(m, _)| m);
    let hls_config = HlsConfig::for_url(created.master_url())
        .downloader(create_test_downloader())
        .store(store)
        .pools(pools.clone())
        .cancel(cancel)
        .initial_abr_mode(initial_mode)
        .build();
    // Keep HLS scan nonblocking: readiness is observed through Frames/Pending,
    // not through the blocking read watchdog's wall-clock budget.
    let audio_config = AudioConfig::<Hls<TestPools>>::for_stream(hls_config)
        .decoder(
            kithara::audio::AudioDecoderConfig::builder()
                .backend(backend)
                .build(),
        )
        .build();
    let worker = PlayWorker::new(PlayWorkerConfig::builder(pools).build());
    let mut audio = kithara_integration_tests::mock::load_audio(
        &worker,
        (audio_config, TrackConfig::default()),
    )
    .await
    .expect("create Audio<Stream<Hls>>");
    audio.preload().expect("preload HLS phase scanner");

    let total_secs = audio
        .duration()
        .expect("HLS sine fixture should report duration")
        .as_secs_f64();
    info!(
        ?fixture,
        ?backend,
        ?initial_mode,
        ephemeral,
        drm,
        steps = scenario.len(),
        total_secs,
        "fixture ready"
    );
    assert!(
        total_secs > 30.0 && total_secs < 120.0,
        "fixture duration out of sane range: {total_secs:.1}s",
    );
    let total_frames_truth =
        num_traits::cast::<f64, u64>(total_secs * f64::from(SAMPLE_RATE)).unwrap_or(u64::MAX);

    let aspec = audio.spec();
    assert_eq!(aspec.sample_rate.get(), SAMPLE_RATE);
    assert_eq!(u32::from(aspec.channels()), u32::from(CHANNELS));

    let abr_handle = audio.abr_handle();
    let abr_variants = abr_handle.as_ref().map_or(0, |h| h.variants().len());
    assert_eq!(
        abr_variants, VARIANT_COUNT,
        "fixture should expose {VARIANT_COUNT} variants, got {abr_variants}",
    );

    let sine = SinePhaseSpec::default_440();
    let mut current = initial_mode;
    let drifts = scripted_phase_scan(
        &mut audio,
        sine,
        total_frames_truth,
        &scenario,
        pace,
        |&mode| {
            if mode != current {
                if let Some(h) = abr_handle.as_ref()
                    && let Err(e) = h.set_mode(mode)
                {
                    warn!(?e, ?mode, "variant switch failed");
                }
                current = mode;
            }
        },
    )
    .await;

    assert!(
        drifts.is_empty(),
        "phase continuity broken on {} scan(s) (fixture={fixture:?} backend={backend:?} drm={drm}): {drifts:?}",
        drifts.len(),
    );
}

#[kithara::test(
    tokio,
    native,
    serial,
    timeout(Duration::from_secs(25)),
    hang_timeout_secs(1),
    tracing(
        "info,kithara_render::lane=debug,render_refill=trace,kithara_hls=debug,kithara_decode=debug"
    )
)]
#[case::aac_he_v1_apple_eph_manual_multi(platform = apple, Fixture::Single(Codec::AacHe),
        DecoderBackend::Apple,
        true,
        false,
        multi_switch(),
        None,
        apple::he_v1_source().await,
    )]
#[case::sentinel_aac_he_v2_apple_eph_manual_multi(platform = apple, Fixture::Single(Codec::AacHeV2),
        DecoderBackend::Apple,
        true,
        false,
        multi_switch(),
        None,
        he_source().await,
    )]
#[case::aac_he_v2_apple_eph_manual_e2e(platform = apple, Fixture::Single(Codec::AacHeV2),
        DecoderBackend::Apple,
        true,
        false,
        e2e(AbrMode::manual(0)),
        None,
        he_source().await,
    )]
#[case::aac_lc_apple_eph_manual_multi(platform = apple, Fixture::Single(Codec::AacLc),
        DecoderBackend::Apple,
        true,
        false,
        multi_switch(),
        Some(320_000),
        aac_high_source().await,
    )]
#[case::aac_lc_apple_eph_manual_e2e(platform = apple, Fixture::Single(Codec::AacLc),
        DecoderBackend::Apple,
        true,
        false,
        e2e(AbrMode::manual(0)),
        Some(320_000),
        aac_high_source().await,
    )]
#[case::flac_apple_eph_manual_multi(platform = apple, Fixture::Single(Codec::Flac),
        DecoderBackend::Apple,
        true,
        false,
        multi_switch(),
        None,
        flac_source().await,
    )]
#[case::flac_apple_eph_manual_e2e(platform = apple, Fixture::Single(Codec::Flac),
        DecoderBackend::Apple,
        true,
        false,
        e2e(AbrMode::manual(0)),
        None,
        flac_source().await,
    )]
#[case::aac_he_v2_symphonia_eph_manual_multi(platform = not(android), Fixture::Single(Codec::AacHeV2),
    DecoderBackend::Symphonia,
    true,
    false,
    multi_switch(),
    None,
        he_source().await)]
#[case::aac_he_v2_symphonia_eph_manual_e2e(platform = not(android), Fixture::Single(Codec::AacHeV2),
    DecoderBackend::Symphonia,
    true,
    false,
    e2e(AbrMode::manual(0)),
    None,
        he_source().await)]
#[case::aac_lc_symphonia_eph_manual_multi(platform = not(android), Fixture::Single(Codec::AacLc),
    DecoderBackend::Symphonia,
    true,
    false,
    multi_switch(),
    Some(320_000),
        aac_high_source().await)]
#[case::aac_lc_symphonia_eph_manual_e2e(platform = not(android), Fixture::Single(Codec::AacLc),
    DecoderBackend::Symphonia,
    true,
    false,
    e2e(AbrMode::manual(0)),
    Some(320_000),
        aac_high_source().await)]
#[case::aac_lc_default_eph_manual_e2e_android(platform = android,
    Fixture::Single(Codec::AacLc),
    DecoderBackend::default(),
    true,
    false,
    e2e(AbrMode::manual(0)),
    Some(320_000),
        aac_high_source().await)]
#[case::aac_he_v2_apple_eph_auto_multi(platform = apple, Fixture::Single(Codec::AacHeV2),
        DecoderBackend::Apple,
        true,
        false,
        seeks_no_switch(auto(1)),
        None,
        he_source().await,
    )]
#[case::aac_he_v2_apple_eph_manual_v1_e2e(platform = apple, Fixture::Single(Codec::AacHeV2),
        DecoderBackend::Apple,
        true,
        false,
        e2e(AbrMode::manual(1)),
        None,
        he_source().await,
    )]
#[case::aac_he_v2_apple_mmap_manual_multi(platform = apple, Fixture::Single(Codec::AacHeV2),
        DecoderBackend::Apple,
        false,
        false,
        multi_switch(),
        None,
        he_source().await,
    )]
#[case::prod_flac_top_sustained_symphonia(platform = not(android), Fixture::AacWithFlacTop,
    DecoderBackend::Symphonia,
    true,
    false,
    e2e(AbrMode::manual(TOP_VARIANT)),
    None,
        mixed_source().await)]
#[case::prod_flac_top_sustained_default_android(platform = android,
    Fixture::AacWithFlacTop,
    DecoderBackend::default(),
    true,
    false,
    e2e(AbrMode::manual(TOP_VARIANT)),
    None,
        mixed_source().await)]
#[case::flac_only_top_sustained_symphonia(platform = not(android), Fixture::Single(Codec::Flac),
    DecoderBackend::Symphonia,
    true,
    false,
    e2e(AbrMode::manual(TOP_VARIANT)),
    None,
        flac_source().await)]
#[case::flac_only_top_sustained_default_android(platform = android,
    Fixture::Single(Codec::Flac),
    DecoderBackend::default(),
    true,
    false,
    e2e(AbrMode::manual(TOP_VARIANT)),
    None,
        flac_source().await)]
#[case::aac_he_v2_android_eph_manual_multi(platform = android,
        Fixture::Single(Codec::AacHeV2),
        DecoderBackend::Android,
        true,
        false,
        multi_switch(),
        None,
        he_source().await)]
#[case::aac_he_v2_android_eph_manual_e2e(platform = android,
        Fixture::Single(Codec::AacHeV2),
        DecoderBackend::Android,
        true,
        false,
        e2e(AbrMode::manual(0)),
        None,
        he_source().await)]
#[case::aac_lc_android_eph_manual_multi(platform = android,
        Fixture::Single(Codec::AacLc),
        DecoderBackend::Android,
        true,
        false,
        multi_switch(),
        Some(320_000),
        aac_high_source().await)]
#[case::flac_android_eph_manual_multi(platform = android,
        Fixture::Single(Codec::Flac),
        DecoderBackend::Android,
        true,
        false,
        multi_switch(),
        None,
        flac_source().await)]
#[case::aac_he_v2_android_eph_auto_multi(platform = android,
        Fixture::Single(Codec::AacHeV2),
        DecoderBackend::Android,
        true,
        false,
        seeks_no_switch(auto(1)),
        None,
        he_source().await)]
async fn phase_continuity_hls(
    #[case] fixture: Fixture,
    #[case] backend: DecoderBackend,
    #[case] ephemeral: bool,
    #[case] drm: bool,
    #[case] scenario: Vec<(AbrMode, f64)>,
    #[case] _bit_rate: Option<u64>,
    #[case] server: (TestServerHelper, CreatedHls),
) {
    run_case(fixture, backend, ephemeral, drm, scenario, server).await;
}

/// Compare undeclared seek phase with the same encoded ladder's declared control.
#[kithara::test(native, tokio, timeout(Duration::from_secs(60)), platform = not(android))]
async fn phase_continuity_hls_undeclared_he_v2_seek_into_flac() {
    use kithara::{audio::Audio, platform::sync::Arc, stream::mock::NoopWorkerWake};
    use kithara_integration_tests::phase_continuity::{
        READ_FRAMES_AFTER_SEEK, TOLERANCE_SAMPLES, check_against_previous, check_source_continuity,
        phase_jump_samples, read_block_async,
    };

    let mut responses = Vec::new();
    for fixture in [
        Fixture::NativeEditListedHeV2WithFlacTop,
        Fixture::UndeclaredHeV2WithFlacTop,
    ] {
        let (_helper, created) = phase_server(fixture, Some(64_000), false).await;
        let pools = pools();
        let config = HlsConfig::for_url(created.master_url())
            .downloader(create_test_downloader())
            .store(
                AssetStore::builder(pools.clone())
                    .backend(StorageBackend::Memory)
                    .build(),
            )
            .pools(pools.clone())
            .initial_abr_mode(AbrMode::manual(0))
            .build();
        let config = AudioConfig::<Hls<TestPools>>::for_stream(config)
            .decoder(
                kithara::audio::AudioDecoderConfig::builder()
                    .backend(DecoderBackend::Symphonia)
                    .build(),
            )
            .build();
        let mut audio = Audio::prepare(config, Arc::new(NoopWorkerWake), pools)
            .await
            .expect("HE v2 source");
        let mut activity = audio
            .take_activity_writer()
            .expect("playback activity owner");
        activity.set_playing(true);
        audio.preload().expect("preload");
        let sine = SinePhaseSpec::default_440();
        let channels = usize::from(CHANNELS);
        let mut samples = vec![0.0; READ_FRAMES_AFTER_SEEK * channels];
        let mut anchor = None;
        while anchor.is_none() {
            let (count, span) = read_block_async(&mut audio, &mut samples, "HE v2 reference")
                .await
                .expect("HE v2 PCM");
            let origin = audio.media_origin().expect("resolved HE v2 content zero");
            assert!(!origin.is_zero());
            let content_seconds = span.seconds_at(0).expect("source time") - origin.as_secs_f64();
            if content_seconds < 0.25 {
                continue;
            }
            assert!(
                check_against_previous(
                    &mut anchor,
                    content_seconds,
                    &samples[..count],
                    channels,
                    sine,
                    "HE v2 reference"
                )
                .is_none()
            );
        }
        let abr = audio.abr_handle().expect("adaptive source");
        abr.set_mode(AbrMode::manual(TOP_VARIANT))
            .expect("select FLAC");
        while abr.current_variant_index() != Some(TOP_VARIANT) {
            read_block_async(&mut audio, &mut samples, "apply FLAC selection")
                .await
                .expect("variant selection progresses");
            kithara::platform::tokio::task::yield_now().await;
        }
        let target = Duration::from_secs(30);
        audio.seek(target).expect("seek within FLAC");
        let he_reference = anchor.expect("HE v2 phase reference");
        let mut flac_reference = None;
        let mut previous = None;
        let mut checked = 0;
        while checked < 512 {
            let (count, span) = read_block_async(&mut audio, &mut samples, "FLAC seek phase")
                .await
                .expect("FLAC PCM");
            let frames = u64::try_from(count / channels).expect("read frames");
            if previous.is_none() {
                assert_eq!(span.position_at(0), Some(target), "FLAC seek landing");
            }
            let seconds =
                check_source_continuity(&mut previous, span, frames, sine, "FLAC seek phase");
            let origin = audio.media_origin().expect("FLAC content zero");
            assert_eq!(origin, Duration::ZERO);
            let seconds = seconds - origin.as_secs_f64();
            assert!(
                check_against_previous(
                    &mut flac_reference,
                    seconds,
                    &samples[..count],
                    channels,
                    sine,
                    "HE v2 to FLAC seek"
                )
                .is_none()
            );
            checked += frames;
        }
        assert_eq!(abr.current_variant_index(), Some(TOP_VARIANT));
        activity.set_playing(false);
        responses.push(phase_jump_samples(
            he_reference,
            flac_reference.expect("FLAC phase reference"),
            sine,
        ));
    }
    assert!(
        (responses[0] - responses[1]).abs() <= TOLERANCE_SAMPLES,
        "undeclared seek adds phase displacement beyond declared control: {responses:?}"
    );
}

/// Late-track switch script for the paced pin below: the load-gated
/// recreate-seam duplicates fired on the 0.83/0.93 switch commits, so the
/// paced scan covers only that tail instead of the whole track.
fn late_switches() -> Vec<(AbrMode, f64)> {
    vec![
        (AbrMode::manual(0), 0.78),
        (AbrMode::manual(1), 0.83),
        (AbrMode::manual(TOP_VARIANT), 0.93),
    ]
}

/// Paced pin for the load-gated recreate-seam duplicate (`resume_target`
/// vs `decode_head` in `execute_recreation`): the same seek+switch seams as
/// `multi_switch`, but the consumer sleeps after every read so `committed`
/// lags the producer the way full-suite CPU contention makes it lag.
#[kithara::test(
    tokio,
    native,
    serial,
    timeout(Duration::from_secs(60)),
    hang_timeout_secs(10)
)]
#[case::aac_lc_symphonia_pace1ms(platform = not(android), Fixture::Single(Codec::AacLc),
    DecoderBackend::Symphonia,
    Some(320_000),
    1,
        aac_high_source().await)]
#[case::aac_lc_android_pace1ms(platform = android,
    Fixture::Single(Codec::AacLc),
    DecoderBackend::default(),
    Some(320_000),
    1,
        aac_high_source().await)]
#[case::aac_he_v2_symphonia_pace1ms(platform = not(android), Fixture::Single(Codec::AacHeV2),
    DecoderBackend::Symphonia,
    None,
    1,
        he_source().await)]
#[case::aac_he_v2_android_pace1ms(platform = android,
    Fixture::Single(Codec::AacHeV2),
    DecoderBackend::default(),
    None,
    1,
        he_source().await)]
async fn phase_continuity_hls_diag_paced(
    #[case] fixture: Fixture,
    #[case] backend: DecoderBackend,
    #[case] _bit_rate: Option<u64>,
    #[case] pace_ms: u64,
    #[case] server: (TestServerHelper, CreatedHls),
) {
    run_case_paced(
        fixture,
        backend,
        true,
        false,
        late_switches(),
        server,
        Some(Duration::from_millis(pace_ms)),
    )
    .await;
}

/// Pins real, uncompensated decoder-warmup phase drifts at HLS seek/switch
/// seams. None of these break within a single steady codec — they surface only
/// where the decoder is repositioned, because the per-codec decode delay is not
/// reflected in the output timeline:
///
/// - **Cross-codec switch** (`cross_codec_switch_*`): switching to the
///   highest-quality variant (AAC→FLAC, mirroring zvuk masters) drops
///   ~1024 samples (one AAC access unit) at the seam. The historical AAC/FLAC
///   default priming differed by 1024 frames, so
///   the seam jumps `≈ 21.878 samples = 1024 mod (44100/440)`. Both backends,
///   with and without DRM.
/// - **Cross-codec switch with edit lists** (`edit_listed_he_v2_to_flac_*`):
///   HE-AAC v2 → FLAC where every variant declares its whole leading delay
///   in `elst`. The source clock still steps back by the outgoing codec delay
///   at the seam (6144 frames on Symphonia, 7106 with the SBR delay on Apple),
///   whether or not the edit list declares it, so the seam ignores the
///   declared content zero.
/// - **In-variant seek** (`he_v2_in_variant_seek_apple`): a plain seek with no
///   variant change in HE-AAC v2 (Apple) drifts ~40 samples post-seek — the
///   SBR/PS warmup applied on the variant-switch recreate path is missing on
///   the plain in-variant seek path.
///
/// `#[ignore]`d, not deleted: acceptance targets for the replanned HLS
/// decoder-warmup / per-codec algo-delay work (decoder owns warmup). Drop the
/// `#[ignore]` when that fix lands. Run with `--run-ignored`.
///
/// NOTE: this does NOT cover the separately reported production symptom — a
/// 1–5 s forward position jump every 10–30 s during sustained FLAC playback on
/// the real-time (cpal) player. That is invisible to offline `Audio::read()`
/// pulls (which spin on `Pending` and never skip content). A player-loop offline
/// repro (`kithara::play::flac_realtime_player_continuity`, driving the real
/// `PlayerProcessor` via `OfflinePlayer::render`) was built and stays green
/// across sustained FLAC, the AAC→FLAC switch, 48 kHz resampling, and forced
/// underruns — so the symptom needs true real-time cpal pressure or the live
/// production stream, not a paced offline pull.
#[kithara::test(
    tokio,
    native,
    serial,
    timeout(Duration::from_secs(25)),
    hang_timeout_secs(1)
)]
#[ignore = "pins real regression — uncompensated decoder warmup at HLS seek/switch seams (cross-codec AAC→FLAC ~1024 samples, HE-AAC v2→FLAC by the codec delay; he_v2 in-variant seek ~40 samples); unignore when HLS decoder-warmup / per-codec algo-delay fix lands"]
#[case::cross_codec_switch_apple_drm(platform = apple, Fixture::AacWithFlacTop,
        DecoderBackend::Apple,
        true,
        switch_to_top_mid(),
        mixed_encrypted_source().await,
    )]
#[case::cross_codec_switch_apple_plain(platform = apple, Fixture::AacWithFlacTop,
        DecoderBackend::Apple,
        false,
        switch_to_top_mid(),
        mixed_high_source().await,
    )]
#[case::cross_codec_switch_symphonia_drm(platform = not(android), Fixture::AacWithFlacTop,
    DecoderBackend::Symphonia,
    true,
    switch_to_top_mid(),
        mixed_encrypted_source().await)]
#[case::cross_codec_androiditch_android_drm(platform = android,
    Fixture::AacWithFlacTop,
    DecoderBackend::default(),
    true,
    switch_to_top_mid(),
        mixed_encrypted_source().await)]
#[case::cross_codec_switch_symphonia_plain(platform = not(android), Fixture::AacWithFlacTop,
    DecoderBackend::Symphonia,
    false,
    switch_to_top_mid(),
        mixed_high_source().await)]
#[case::cross_codec_androiditch_android_plain(platform = android,
    Fixture::AacWithFlacTop,
    DecoderBackend::default(),
    false,
    switch_to_top_mid(),
        mixed_high_source().await)]
#[case::edit_listed_he_v2_to_flac_switch_apple(platform = apple, Fixture::EditListedHeV2WithFlacTop,
        DecoderBackend::Apple,
        false,
        switch_to_top_mid(),
        edit_listed_source().await,
    )]
#[case::edit_listed_he_v2_to_flac_switch_symphonia(platform = not(android), Fixture::EditListedHeV2WithFlacTop,
    DecoderBackend::Symphonia,
    false,
    switch_to_top_mid(),
        edit_listed_source().await)]
#[case::he_v2_in_variant_seek_apple(platform = apple, Fixture::Single(Codec::AacHeV2),
        DecoderBackend::Apple,
        false,
        apple::one_seek(),
        he_source().await,
    )]
async fn phase_continuity_hls_known_warmup_drift(
    #[case] fixture: Fixture,
    #[case] backend: DecoderBackend,
    #[case] drm: bool,
    #[case] scenario: Vec<(AbrMode, f64)>,
    #[case] server: (TestServerHelper, CreatedHls),
) {
    run_case(fixture, backend, true, drm, scenario, server).await;
}

#[kithara::fixture]
async fn he_source() -> (TestServerHelper, CreatedHls) {
    phase_server(Fixture::Single(Codec::AacHeV2), None, false).await
}

#[kithara::fixture]
async fn mixed_high_source() -> (TestServerHelper, CreatedHls) {
    phase_server(Fixture::AacWithFlacTop, Some(320_000), false).await
}

#[kithara::fixture]
async fn mixed_encrypted_source() -> (TestServerHelper, CreatedHls) {
    phase_server(Fixture::AacWithFlacTop, Some(320_000), true).await
}

#[kithara::fixture]
async fn aac_high_source() -> (TestServerHelper, CreatedHls) {
    phase_server(Fixture::Single(Codec::AacLc), Some(320_000), false).await
}

#[kithara::fixture]
async fn flac_source() -> (TestServerHelper, CreatedHls) {
    phase_server(Fixture::Single(Codec::Flac), None, false).await
}

#[kithara::fixture]
async fn edit_listed_source() -> (TestServerHelper, CreatedHls) {
    phase_server(Fixture::EditListedHeV2WithFlacTop, None, false).await
}

#[kithara::fixture]
async fn mixed_source() -> (TestServerHelper, CreatedHls) {
    phase_server(Fixture::AacWithFlacTop, None, false).await
}
