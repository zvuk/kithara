#![cfg(not(target_arch = "wasm32"))]

use std::num::{NonZeroU32, NonZeroUsize};

use kithara::{
    abr::{AbrHandle, AbrMode},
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
    phase_continuity::{
        CHANNELS, FREQ_HZ, SAMPLE_RATE, ScriptedScanOutcome, SinePhaseSpec, scripted_phase_scan,
    },
};
use kithara_test_utils::TestTempDir;
use tracing::info;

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
    Single(Codec),
    /// AAC on the lower variants + FLAC lossless on the top variant, the same
    /// 440 Hz sine encoded into every variant. Mirrors production masters where
    /// "switch to highest quality" is a cross-codec AAC->FLAC variant change.
    AacWithFlacTop,
    /// HE-AAC v2 on lower variants and FLAC on the top variant.
    /// Every variant uses the same encoder delay and declares its leading
    /// delay in an MP4 edit list.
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

    pub(super) fn one_seek() -> Vec<(AbrMode, f64)> {
        vec![(AbrMode::manual(0), 0.0), (AbrMode::manual(0), 0.5)]
    }

    #[kithara::fixture]
    pub(super) async fn he_v1_source() -> (TestServerHelper, CreatedHls) {
        phase_server(Fixture::Single(Codec::AacHe), None, false).await
    }
}

fn switch_to_top_mid() -> Vec<(AbrMode, f64)> {
    vec![
        (AbrMode::manual(0), 0.0),
        (AbrMode::manual(TOP_VARIANT), 0.5),
    ]
}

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

fn assert_case_outcome(
    fixture: Fixture,
    backend: DecoderBackend,
    drm: bool,
    scenario: &[(AbrMode, f64)],
    abr_handle: Option<&AbrHandle>,
    outcome: &ScriptedScanOutcome,
) {
    if let Some((AbrMode::Manual(expected_variant), _)) = scenario.last() {
        let expected = expected_variant.get();
        let actual = abr_handle
            .expect("HLS fixture must expose an ABR handle")
            .current_variant_index();
        assert_eq!(
            actual,
            Some(expected),
            "HLS stream must switch to requested manual variant (fixture={fixture:?} backend={backend:?} drm={drm})",
        );
        assert!(
            outcome.measured_variants.contains(&expected),
            "decoded PCM must include measured audio from variant {expected} \
             (measured={:?}, fixture={fixture:?} backend={backend:?} drm={drm})",
            outcome.measured_variants,
        );
    }
    let requests_aac_to_flac = matches!(
        fixture,
        Fixture::AacWithFlacTop | Fixture::EditListedHeV2WithFlacTop
    ) && scenario
        .windows(2)
        .any(|pair| pair[0].0 == AbrMode::manual(0) && pair[1].0 == AbrMode::manual(TOP_VARIANT));
    if requests_aac_to_flac {
        assert!(
            outcome.seam_transitions.contains(&(0, TOP_VARIANT)),
            "cross-codec test must observe consecutive PCM transition 0 -> {TOP_VARIANT} \
             without resetting continuity (transitions={:?}, fixture={fixture:?} backend={backend:?} drm={drm})",
            outcome.seam_transitions,
        );
    }
    assert!(
        outcome.drifts.is_empty(),
        "phase continuity broken on {} scan(s) (fixture={fixture:?} backend={backend:?} drm={drm}): {:?}",
        outcome.drifts.len(),
        outcome.drifts,
    );
}

/// `run_case` with optional consumer pacing: sleeps after every 128-frame
/// read. This models CPU contention where the consumer lags and the outlet
/// ring fills. Paced diagnostic cases use it to isolate recreate-seam drift.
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
    kithara_integration_tests::apple_warmup::warm_if_apple(backend).await;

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
            .segment_reservation(0)
            .build()
    };
    let initial_mode = scenario.first().map_or_else(AbrMode::default, |&(m, _)| m);
    let store_for_close = store.clone();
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
    let outcome = scripted_phase_scan(
        &mut audio,
        sine,
        total_frames_truth,
        &scenario,
        pace,
        |&mode| {
            if mode != current {
                abr_handle
                    .as_ref()
                    .expect("HLS fixture must expose an ABR handle")
                    .set_mode(mode)
                    .unwrap_or_else(|e| panic!("variant switch to {mode:?} failed: {e}"));
                current = mode;
                if let AbrMode::Manual(target) = mode {
                    return Some(target.get());
                }
            }
            None
        },
    )
    .await;

    assert_case_outcome(
        fixture,
        backend,
        drm,
        &scenario,
        abr_handle.as_ref(),
        &outcome,
    );
    drop(abr_handle);
    drop(audio);
    {
        let mut released = kithara::platform::tokio::task::spawn_sync(move || {
            worker
                .shutdown_and_join()
                .expect("phase scan worker teardown");
            store_for_close.close()
        })
        .await
        .expect("phase scan teardown task");
        assert!(
            released.changed().await.is_err(),
            "phase scan cache release"
        );
    }
}

#[kithara::test(
    tokio,
    native,
    serial,
    timeout(Long),
    hang_timeout_secs(1),
    tracing("info,kithara_render::lane=debug,kithara_hls=debug,kithara_decode=debug")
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

#[kithara::test(native, tokio, timeout(Heavy), platform = not(android))]
async fn phase_continuity_hls_undeclared_he_v2_seek_into_flac() {
    use kithara::{audio::Audio, platform::sync::Arc, stream::mock::NoopWorkerWake};
    use kithara_integration_tests::phase_continuity::{
        READ_FRAMES_AFTER_SEEK, TOLERANCE_SAMPLES, check_against_previous, check_source_continuity,
        phase_jump_samples, read_chunk_async,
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
        let window_samples = READ_FRAMES_AFTER_SEEK * channels;
        let mut anchor = None;
        while anchor.is_none() {
            let chunk = read_chunk_async(&mut audio, "HE v2 reference")
                .await
                .expect("HE v2 PCM");
            let span = chunk.meta.source_geometry().expect("HE v2 source geometry");
            let origin = chunk
                .meta
                .media_origin
                .expect("resolved HE v2 content zero");
            assert!(!origin.is_zero());
            let content_seconds = span.seconds_at(0).expect("source time") - origin.as_secs_f64();
            if content_seconds < 0.25 {
                continue;
            }
            let window = chunk.samples.len().min(window_samples);
            assert!(
                check_against_previous(
                    &mut anchor,
                    content_seconds,
                    &chunk.samples[..window],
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
            read_chunk_async(&mut audio, "apply FLAC selection")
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
            let chunk = read_chunk_async(&mut audio, "FLAC seek phase")
                .await
                .expect("FLAC PCM");
            let span = chunk.meta.source_geometry().expect("FLAC source geometry");
            assert_eq!(
                chunk.samples.len() % channels,
                0,
                "FLAC PCM sample count is not a whole number of frames",
            );
            let frames = (chunk.samples.len() / channels) as u64;
            assert_eq!(
                u64::from(chunk.meta.frames),
                frames,
                "FLAC chunk metadata frame count differs from PCM samples",
            );
            if previous.is_none() {
                assert_eq!(span.position_at(0), Some(target), "FLAC seek landing");
            }
            let origin = chunk.meta.media_origin.expect("FLAC content zero");
            assert_eq!(origin, Duration::ZERO);
            let seconds = check_source_continuity(
                &mut previous,
                span,
                origin,
                frames,
                sine,
                "FLAC seek phase",
            );
            let window = chunk.samples.len().min(window_samples);
            assert!(
                check_against_previous(
                    &mut flac_reference,
                    seconds,
                    &chunk.samples[..window],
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

/// Late-track switch script for the paced pin below.
/// Recreate-seam duplicates occurred on the 0.83 and 0.93 commits, so this
/// scan covers only that tail.
fn late_switches() -> Vec<(AbrMode, f64)> {
    vec![
        (AbrMode::manual(0), 0.78),
        (AbrMode::manual(1), 0.83),
        (AbrMode::manual(TOP_VARIANT), 0.93),
    ]
}

/// Paced pin for the load-gated recreate-seam duplicate (`resume_target`
/// compared to `decode_head` in `execute_recreation`). Uses the seams from
/// `multi_switch`, but sleeps after each read so `committed` lags the producer
/// as under CPU contention.
#[kithara::test(tokio, native, serial, timeout(Heavy), hang_timeout_secs(10))]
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

/// Pins content-time phase continuity across cross-codec switches and
/// HE-AAC v2 seeks on HLS streams.
///
/// Content time (source position minus `media_origin`) must stay continuous
/// and keep the 440 Hz tone phase. Covers plain and AES-128 AAC-LC to FLAC,
/// edit-listed HE-AAC v2 to FLAC, and Apple HE-AAC v2 seeks.
#[kithara::test(tokio, native, serial, timeout(Long), hang_timeout_secs(1))]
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
#[case::cross_codec_switch_android_drm(platform = android,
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
#[case::cross_codec_switch_android_plain(platform = android,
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
async fn phase_continuity_hls_codec_seam(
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
