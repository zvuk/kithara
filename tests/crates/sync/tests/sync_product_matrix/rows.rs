use kithara::{audio::DecoderBackend as EventDecoderBackend, decode::DecoderBackend};

use super::{cases::*, harness::*, imports::*, providers::*};

#[kithara::test(native, tokio, multi_thread, serial, timeout(Long))]
#[case::synthetic(synthetic_sources().await, CUE)]
#[case::mp3_distinct(source_mp3_distinct().await, CUE)]
#[case::hls_plain(source_hls_same_plain().await, CUE)]
#[case::hls_drm(source_hls_same_drm().await, CUE)]
#[case::hls_mp3(source_hls_mp3_plain().await, CUE)]
#[case::hls_mp3_drm(source_hls_mp3_drm().await, CUE)]
#[case::ambient_trip_hop(source_ambient_trip_hop_provider().await, CUE)]
#[case::downtempo_house(source_downtempo_house_provider().await, CUE)]
#[case::techno_breakbeat(source_techno_breakbeat_provider().await, CUE)]
#[case::tunnel(tunnel_sources().await, TUNNEL_CUE)]
#[case::zvuk_176114086(zvuk_176114086_sources().await, ZVUK_176114086_PHRASE)]
#[case::library(prepared_sources(Provider::Library(crate::providers::LIBRARY)).await, Start::bar(0))]
#[kithara_test_utils::kithara::hang_watchdog(timeout = Duration::from_secs(5), ctx = String)]
async fn provider_tempo_controls_measure_without_sync(
    #[case] prepared: PreparedSources,
    #[case] start: Start,
) {
    let mut failures = Vec::new();
    for (deck, source) in prepared.paths.iter().enumerate() {
        if prepared.paths[..deck].contains(source) {
            continue;
        }
        // Mp3Distinct already checks the identical local B source and oracle.
        if matches!(prepared.provider(), Provider::HlsMp3(_)) && deck % 2 == 1 {
            continue;
        }
        let mut grid = prepared.beat_grid(deck);
        let native_bpm = grid.as_raw().bpm;
        #[cfg(not(target_os = "android"))]
        let mut reference = prepared.provider().control_reference(deck).map(|asset| {
            kithara_integration_tests::pcm_oracle::prepared_native(&asset)
                .expect("independent native control reference")
        });
        #[cfg(target_os = "android")]
        let mut reference: Option<kithara_integration_tests::pcm_oracle::Audio> = None;
        let wrong_asset = prepared.provider().wrong_control_reference(deck);
        #[cfg(not(target_os = "android"))]
        let mut wrong_source = kithara_integration_tests::pcm_oracle::prepared_native(&wrong_asset)
            .expect("independent wrong-source control reference");
        #[cfg(target_os = "android")]
        let mut wrong_source = kithara_integration_tests::pcm_oracle::prepared(&wrong_asset)
            .expect("independent 48 kHz stereo wrong-source fixture");
        let targets = [native_bpm, 108.0, 120.0, 127.0, 132.0];
        for (index, &target) in targets.iter().enumerate() {
            if targets[..index]
                .iter()
                .any(|previous| previous.to_bits() == target.to_bits())
            {
                continue;
            }
            hang_tick!(format!(
                "{:?}: deck {deck}, native {native_bpm}, target {target}",
                prepared.provider()
            ));
            let (trace, captured) = super::control::capture(
                source.clone(),
                prepared.server.modeled_downloader(),
                48_000,
                native_bpm,
                target,
                prepared.start_seconds(deck, start),
            )
            .await;
            let label = format!(
                "{:?} deck {deck} native {native_bpm} target {target}",
                prepared.provider()
            );
            let analysis_label = label.clone();
            let analysis_source = source.clone();
            let requested_start_seconds = prepared.start_seconds(deck, start);
            let has_score_markers = prepared.provider().has_score_markers();
            let (captured, returned_reference, returned_wrong_source, returned_grid, measured) =
                kithara::platform::tokio::task::spawn_blocking(move || {
                    let label = analysis_label;
                    let source = analysis_source;
                    let measured = reference.as_ref().map_or_else(
                        || captured.observed_content_failures(&wrong_source, &grid),
                        |reference| captured.source_content_failures(reference, &wrong_source, &grid),
                    );
                    if !measured.is_empty() {
                        let diagnostic = serde_json::json!({
                            "label": label,
                            "source": source,
                            "requested_start_seconds": requested_start_seconds,
                            "failures": measured,
                            "flight_events": kithara_test_utils::flight::tail(),
                            "flight_probes": kithara_test_utils::flight::probes_tail(),
                        });
                        eprintln!("ORACLE_CONTROL_FAILURE {diagnostic}");
                        let pcm = captured.pcm.as_slice();
                        let supplemental = if has_score_markers {
                            marked_synchronization_failures(&label, &[pcm], CHANNELS, 48_000, target)
                        } else {
                            synchronization_failures(&label, &[pcm], CHANNELS, 48_000, target)
                        };
                        eprintln!("ORACLE_SUPPLEMENTAL_PEAKS {label}: {supplemental:?}");
                        let (markers, downbeats) =
                            kithara_integration_tests::cochlea::marked_rhythm_markers(pcm, CHANNELS, 48_000);
                        eprintln!(
                            "ORACLE_PCM source={source} start={} markers={markers:?} downbeats={downbeats:?}",
                            requested_start_seconds
                        );
                    }
                    (captured, reference, wrong_source, grid, measured)
                })
                .await
                .expect("provider control reference analysis must join");
            reference = returned_reference;
            wrong_source = returned_wrong_source;
            grid = returned_grid;
            let pcm = captured.pcm.as_slice();
            let artifact = format!(
                "{}-{deck}-{target}",
                kithara_integration_tests::audio_artifact::artifact_label()
            )
            .replace('.', "-");
            if let Some(mut tap) =
                kithara_integration_tests::audio_artifact::AudioArtifactTap::from_env(
                    &artifact, 48_000, CHANNELS,
                )
                .expect("control artifact")
            {
                tap.push(pcm);
                tap.evidence("control", captured.evidence());
                tap.evidence("grid", serde_json::json!(grid.as_raw()));
                tap.evidence(
                    "source",
                    serde_json::json!({
                        "path": source,
                        "start": prepared.start_seconds(deck, start),
                        "native_bpm": native_bpm,
                        "target_bpm": target,
                    }),
                );
            }
            drop(captured);
            drop(trace);
            eprintln!("ORACLE_CONTROL {label}: {measured:?}");
            failures.extend(measured);
            hang_reset!();
        }
    }
    assert!(
        failures.is_empty(),
        "provider tempo controls failed: {failures:?}"
    );
}

#[kithara_test_utils::kithara::hang_watchdog(timeout = Duration::from_secs(5), ctx = String)]
async fn run(case: SyncCase, prepared: PreparedSources, start: Start) {
    run_with_decoder(case, prepared, start, None, 0..case.decks).await;
}

#[kithara_test_utils::kithara::hang_watchdog(timeout = Duration::from_secs(5), ctx = String)]
async fn run_mix_with_decoder(
    case: SyncCase,
    prepared: &PreparedSources,
    start: Start,
    decoder: Option<(DecoderBackend, EventDecoderBackend)>,
    expected_samples: usize,
) -> (Vec<Vec<f32>>, Vec<String>) {
    let provider = prepared.provider();
    let wrong_sources: Vec<_> = (0..case.decks)
        .map(|deck| {
            kithara_integration_tests::pcm_oracle::prepared(&provider.wrong_control_reference(deck))
                .expect("independent wrong-source payload")
        })
        .collect();
    hang_tick!(format!("{} {provider:?}: capturing mix", case.id));
    let mut harness = if let Some((backend, expected)) = decoder {
        let harness =
            ProductHarness::new_with_decoder(case, prepared, start, Audible::Mix, backend).await;
        harness.assert_decoder_backend(expected);
        harness
    } else {
        ProductHarness::new(case, prepared, start, Audible::Mix).await
    };
    harness.run_operations(case).await;
    harness.ride_tempo(case).await;
    let pcm = harness.capture(case).await;
    assert_eq!(
        pcm.len(),
        expected_samples,
        "{} {provider:?}: mix capture must contain six complete beats",
        case.id,
    );
    let mut request_failures = Vec::new();
    request_failures.extend(
        harness
            .physical_mix_failures(case, &pcm, &wrong_sources)
            .await,
    );
    request_failures.extend(harness.grid_binding_failures(case).await);
    request_failures.extend(harness.grid_anchor_failures(case, None).await);
    #[cfg(not(target_os = "android"))]
    let direct_binding = decoder.is_none()
        && matches!(provider, Provider::HlsMp3(_))
        && [TEMPO_DOWN_30.id, SYNC_SEEK_PLAY.id].contains(&case.id);
    #[cfg(not(target_os = "android"))]
    if direct_binding {
        request_failures.extend(harness.grid_anchor_failures(case, Some(2)).await);
    }
    request_failures.append(&mut harness.failures);
    drop(harness);
    #[cfg(not(target_os = "android"))]
    if direct_binding {
        request_failures.extend(synchronization_failures(
            "supplementary PCM",
            &[&pcm],
            CHANNELS,
            case.sample_rate,
            case.final_bpm(),
        ));
    }
    hang_reset!();
    (vec![pcm], request_failures)
}

#[kithara_test_utils::kithara::hang_watchdog(timeout = Duration::from_secs(5), ctx = String)]
async fn run_with_decoder(
    case: SyncCase,
    prepared: PreparedSources,
    start: Start,
    decoder: Option<(DecoderBackend, EventDecoderBackend)>,
    audible_decks: std::ops::Range<usize>,
) {
    let provider = prepared.provider();
    let expected_frames: usize = (f64::from(case.sample_rate) * 60.0 / case.ride.final_bpm() * 6.0)
        .round()
        .as_();
    let expected_samples = expected_frames * usize::from(CHANNELS);
    let (tracks, request_failures) = if case.decks > 1
        && audible_decks == (0..case.decks)
        && provider.has_distinct_deck_signals(case.decks)
    {
        run_mix_with_decoder(case, &prepared, start, decoder, expected_samples).await
    } else {
        let mut tracks = Vec::with_capacity(case.decks);
        let mut request_failures = Vec::new();
        for audible_deck in audible_decks {
            let wrong_source = kithara_integration_tests::pcm_oracle::prepared(
                &provider.wrong_control_reference(audible_deck),
            )
            .expect("independent wrong-source payload");
            hang_tick!(format!(
                "{} {provider:?}: capturing deck {audible_deck}",
                case.id
            ));
            let mut harness = if let Some((backend, expected)) = decoder {
                let harness = ProductHarness::new_with_decoder(
                    case,
                    &prepared,
                    start,
                    Audible::Deck(audible_deck),
                    backend,
                )
                .await;
                harness.assert_decoder_backend(expected);
                harness
            } else {
                ProductHarness::new(case, &prepared, start, Audible::Deck(audible_deck)).await
            };
            harness.run_operations(case).await;
            harness.ride_tempo(case).await;
            let pcm = harness.capture(case).await;
            assert_eq!(
                pcm.len(),
                expected_samples,
                "{} {provider:?}: deck {audible_deck} capture must contain six complete beats",
                case.id,
            );
            request_failures.extend(
                harness
                    .physical_failures(case, audible_deck, &pcm, &wrong_source, None)
                    .await,
            );
            request_failures.extend(harness.grid_binding_failures(case).await);
            request_failures.extend(harness.grid_anchor_failures(case, None).await);
            #[cfg(not(target_os = "android"))]
            let direct_binding = audible_deck == 0
                && decoder.is_none()
                && matches!(provider, Provider::HlsMp3(_))
                && [TEMPO_DOWN_30.id, SYNC_SEEK_PLAY.id].contains(&case.id);
            #[cfg(not(target_os = "android"))]
            if direct_binding {
                request_failures.extend(harness.grid_anchor_failures(case, Some(2)).await);
            }
            request_failures.append(&mut harness.failures);
            drop(harness);
            #[cfg(not(target_os = "android"))]
            if direct_binding {
                request_failures.extend(synchronization_failures(
                    "supplementary PCM",
                    &[&pcm],
                    CHANNELS,
                    case.sample_rate,
                    case.final_bpm(),
                ));
            }
            tracks.push(pcm);
            hang_reset!();
        }
        (tracks, request_failures)
    };
    if !request_failures.is_empty() {
        let track_slices = tracks.iter().map(Vec::as_slice).collect::<Vec<_>>();
        let label = format!("{} {provider:?}", case.id);
        let supplemental = if provider.has_score_markers() {
            marked_synchronization_failures(
                &label,
                &track_slices,
                CHANNELS,
                case.sample_rate,
                case.ride.final_bpm(),
            )
        } else {
            synchronization_failures(
                &label,
                &track_slices,
                CHANNELS,
                case.sample_rate,
                case.ride.final_bpm(),
            )
        };
        eprintln!("ORACLE_SUPPLEMENTAL_PEAKS {label}: {supplemental:?}");
    }
    let failures = request_failures;
    assert!(
        failures.is_empty(),
        "product synchronization assertion failed for {} {provider:?}:\n{}",
        case.id,
        failures.join("\n"),
    );
}

#[kithara::test(native, tokio, multi_thread, serial, timeout(Long))]
#[case::mp3(source_mp3_same().await)]
#[case::drm(source_hls_same_drm().await)]
async fn encoded_rhythmic_controls_reach_the_pcm_oracle(#[case] prepared: PreparedSources) {
    let provider = prepared.provider();
    let mut harness = ProductHarness::new(ONE_DECK, &prepared, CUE, Audible::Deck(0)).await;
    let pcm = harness.capture(ONE_DECK).await;
    let mut failures = synchronization_failures(
        &format!("encoded rhythmic control {provider:?}"),
        &[pcm.as_slice()],
        CHANNELS,
        ONE_DECK.sample_rate,
        START_BPM,
    );
    failures.append(&mut harness.failures);
    assert!(
        failures.is_empty(),
        "encoded rhythmic control {provider:?} failed:\n{}",
        failures.join("\n"),
    );
    drop(harness);
}

#[kithara::test(native, tokio, multi_thread, serial, timeout(Heavy))]
#[case::play_sync_seek(PLAY_SYNC_SEEK, source_synthetic().await)]
#[case::play_seek_sync(PLAY_SEEK_SYNC, source_synthetic().await)]
#[case::seek_play_sync(SEEK_PLAY_SYNC, source_synthetic().await)]
#[case::seek_sync_play(SEEK_SYNC_PLAY, source_synthetic().await)]
#[case::sync_play_seek(SYNC_PLAY_SEEK, source_synthetic().await)]
#[case::sync_seek_play(SYNC_SEEK_PLAY, source_synthetic().await)]
#[case::sequential_sync(SEQUENTIAL_SYNC, source_synthetic().await)]
#[case::paused_sync_then_play(PAUSED_SYNC, source_synthetic().await)]
#[case::tempo_up_120hz(TEMPO_UP_120, source_synthetic().await)]
#[case::tempo_down_30hz(TEMPO_DOWN_30, source_synthetic().await)]
#[case::ambient_trip_hop(AMBIENT_TRIP_HOP_SYNC, source_ambient_trip_hop_provider().await)]
#[case::downtempo_house(DOWNTEMPO_HOUSE_SYNC, source_downtempo_house_provider().await)]
#[case::techno_breakbeat(TECHNO_BREAKBEAT_SYNC, source_techno_breakbeat_provider().await)]
async fn wav_product_rows_reach_the_pcm_oracle(
    #[case] case: SyncCase,
    #[case] provider: PreparedSources,
) {
    run(case, provider, CUE).await;
}

#[kithara::test(native, tokio, multi_thread, serial, timeout(Long))]
#[case::hls_mp3_sync_seek_play(source_hls_mp3_plain().await, SYNC_SEEK_PLAY)]
#[case::hls_mp3_tempo_down_30hz(source_hls_mp3_plain().await, TEMPO_DOWN_30)]
#[case::drm_mp3_sync_seek_play(source_hls_mp3_drm().await, SYNC_SEEK_PLAY)]
#[case::drm_mp3_tempo_down_30hz(source_hls_mp3_drm().await, TEMPO_DOWN_30)]
async fn supplied_grid_product_rows_reach_the_pcm_oracle(
    #[case] provider: PreparedSources,
    #[case] case: SyncCase,
) {
    run(case, provider, CUE).await;
}

#[kithara::test(native, tokio, multi_thread, serial, timeout(Long))]
#[case::hls_same_play_sync_seek(source_hls_same_plain().await, PLAY_SYNC_SEEK)]
#[case::hls_same_play_seek_sync(source_hls_same_plain().await, PLAY_SEEK_SYNC)]
#[case::hls_same_seek_play_sync(source_hls_same_plain().await, SEEK_PLAY_SYNC)]
#[case::hls_same_seek_sync_play(source_hls_same_plain().await, SEEK_SYNC_PLAY)]
#[case::hls_same_sync_play_seek(source_hls_same_plain().await, SYNC_PLAY_SEEK)]
#[case::hls_same_sync_seek_play(source_hls_same_plain().await, SYNC_SEEK_PLAY)]
#[case::hls_same_sequential_sync(source_hls_same_plain().await, SEQUENTIAL_SYNC)]
#[case::hls_same_paused_sync_then_play(source_hls_same_plain().await, PAUSED_SYNC)]
#[case::hls_same_tempo_up_120hz(source_hls_same_plain().await, TEMPO_UP_120)]
#[case::hls_same_tempo_down_30hz(source_hls_same_plain().await, TEMPO_DOWN_30)]
#[case::drm_same_play_sync_seek(source_hls_same_drm().await, PLAY_SYNC_SEEK)]
#[case::drm_same_play_seek_sync(source_hls_same_drm().await, PLAY_SEEK_SYNC)]
#[case::drm_same_seek_play_sync(source_hls_same_drm().await, SEEK_PLAY_SYNC)]
#[case::drm_same_seek_sync_play(source_hls_same_drm().await, SEEK_SYNC_PLAY)]
#[case::drm_same_sync_play_seek(source_hls_same_drm().await, SYNC_PLAY_SEEK)]
#[case::drm_same_sync_seek_play(source_hls_same_drm().await, SYNC_SEEK_PLAY)]
#[case::drm_same_sequential_sync(source_hls_same_drm().await, SEQUENTIAL_SYNC)]
#[case::drm_same_paused_sync_then_play(source_hls_same_drm().await, PAUSED_SYNC)]
#[case::drm_same_tempo_up_120hz(source_hls_same_drm().await, TEMPO_UP_120)]
#[case::drm_same_tempo_down_30hz(source_hls_same_drm().await, TEMPO_DOWN_30)]
#[case::mp3_same_play_sync_seek(source_mp3_same().await, PLAY_SYNC_SEEK)]
#[case::mp3_same_play_seek_sync(source_mp3_same().await, PLAY_SEEK_SYNC)]
#[case::mp3_same_seek_play_sync(source_mp3_same().await, SEEK_PLAY_SYNC)]
#[case::mp3_same_seek_sync_play(source_mp3_same().await, SEEK_SYNC_PLAY)]
#[case::mp3_same_sync_play_seek(source_mp3_same().await, SYNC_PLAY_SEEK)]
#[case::mp3_same_sync_seek_play(source_mp3_same().await, SYNC_SEEK_PLAY)]
#[case::mp3_same_sequential_sync(source_mp3_same().await, SEQUENTIAL_SYNC)]
#[case::mp3_same_paused_sync_then_play(source_mp3_same().await, PAUSED_SYNC)]
#[case::mp3_same_tempo_up_120hz(source_mp3_same().await, TEMPO_UP_120)]
#[case::mp3_same_tempo_down_30hz(source_mp3_same().await, TEMPO_DOWN_30)]
#[case::mp3_distinct_play_sync_seek(source_mp3_distinct().await, PLAY_SYNC_SEEK)]
#[case::mp3_distinct_play_seek_sync(source_mp3_distinct().await, PLAY_SEEK_SYNC)]
#[case::mp3_distinct_seek_play_sync(source_mp3_distinct().await, SEEK_PLAY_SYNC)]
#[case::mp3_distinct_seek_sync_play(source_mp3_distinct().await, SEEK_SYNC_PLAY)]
#[case::mp3_distinct_sync_play_seek(source_mp3_distinct().await, SYNC_PLAY_SEEK)]
#[case::mp3_distinct_sync_seek_play(source_mp3_distinct().await, SYNC_SEEK_PLAY)]
#[case::mp3_distinct_sequential_sync(source_mp3_distinct().await, SEQUENTIAL_SYNC)]
#[case::mp3_distinct_paused_sync_then_play(source_mp3_distinct().await, PAUSED_SYNC)]
#[case::mp3_distinct_tempo_up_120hz(source_mp3_distinct().await, TEMPO_UP_120)]
#[case::mp3_distinct_tempo_down_30hz(source_mp3_distinct().await, TEMPO_DOWN_30)]
#[case::hls_mp3_play_sync_seek(source_hls_mp3_plain().await, PLAY_SYNC_SEEK)]
#[case::hls_mp3_play_seek_sync(source_hls_mp3_plain().await, PLAY_SEEK_SYNC)]
#[case::hls_mp3_seek_play_sync(source_hls_mp3_plain().await, SEEK_PLAY_SYNC)]
#[case::hls_mp3_seek_sync_play(source_hls_mp3_plain().await, SEEK_SYNC_PLAY)]
#[case::hls_mp3_sync_play_seek(source_hls_mp3_plain().await, SYNC_PLAY_SEEK)]
#[case::hls_mp3_sequential_sync(source_hls_mp3_plain().await, SEQUENTIAL_SYNC)]
#[case::hls_mp3_paused_sync_then_play(source_hls_mp3_plain().await, PAUSED_SYNC)]
#[case::hls_mp3_tempo_up_120hz(source_hls_mp3_plain().await, TEMPO_UP_120)]
#[case::drm_mp3_play_sync_seek(source_hls_mp3_drm().await, PLAY_SYNC_SEEK)]
#[case::drm_mp3_play_seek_sync(source_hls_mp3_drm().await, PLAY_SEEK_SYNC)]
#[case::drm_mp3_seek_play_sync(source_hls_mp3_drm().await, SEEK_PLAY_SYNC)]
#[case::drm_mp3_seek_sync_play(source_hls_mp3_drm().await, SEEK_SYNC_PLAY)]
#[case::drm_mp3_sync_play_seek(source_hls_mp3_drm().await, SYNC_PLAY_SEEK)]
#[case::drm_mp3_sequential_sync(source_hls_mp3_drm().await, SEQUENTIAL_SYNC)]
#[case::drm_mp3_paused_sync_then_play(source_hls_mp3_drm().await, PAUSED_SYNC)]
#[case::drm_mp3_tempo_up_120hz(source_hls_mp3_drm().await, TEMPO_UP_120)]
async fn real_media_product_rows_reach_the_pcm_oracle(
    #[case] provider: PreparedSources,
    #[case] case: SyncCase,
) {
    run(case, provider, CUE).await;
}

#[kithara::test(native, tokio, multi_thread, serial, timeout(Long))]
#[case::tunnel_play_sync_seek(tunnel_sources().await, TUNNEL_CUE, PLAY_SYNC_SEEK.gridded())]
#[case::tunnel_play_seek_sync(tunnel_sources().await, TUNNEL_CUE, PLAY_SEEK_SYNC.gridded())]
#[case::tunnel_seek_play_sync(tunnel_sources().await, TUNNEL_CUE, SEEK_PLAY_SYNC.gridded())]
#[case::tunnel_seek_sync_play(tunnel_sources().await, TUNNEL_CUE, SEEK_SYNC_PLAY.gridded())]
#[case::tunnel_sync_play_seek(tunnel_sources().await, TUNNEL_CUE, SYNC_PLAY_SEEK.gridded())]
#[case::tunnel_sync_seek_play(tunnel_sources().await, TUNNEL_CUE, SYNC_SEEK_PLAY.gridded())]
#[case::tunnel_sequential_sync(tunnel_sources().await, TUNNEL_CUE, SEQUENTIAL_SYNC.gridded())]
#[case::tunnel_paused_sync_then_play(tunnel_sources().await, TUNNEL_CUE, PAUSED_SYNC.gridded())]
#[case::tunnel_tempo_up_120hz(tunnel_sources().await, TUNNEL_CUE, TEMPO_UP_120.gridded())]
#[case::tunnel_tempo_down_30hz(tunnel_sources().await, TUNNEL_CUE, TEMPO_DOWN_30.gridded())]
#[case::zvuk_176114086_play_sync_seek(zvuk_176114086_sources().await, ZVUK_176114086_PHRASE, PLAY_SYNC_SEEK.gridded())]
#[case::zvuk_176114086_play_seek_sync(zvuk_176114086_sources().await, ZVUK_176114086_PHRASE, PLAY_SEEK_SYNC.gridded())]
#[case::zvuk_176114086_seek_play_sync(zvuk_176114086_sources().await, ZVUK_176114086_PHRASE, SEEK_PLAY_SYNC.gridded())]
#[case::zvuk_176114086_seek_sync_play(zvuk_176114086_sources().await, ZVUK_176114086_PHRASE, SEEK_SYNC_PLAY.gridded())]
#[case::zvuk_176114086_sync_play_seek(zvuk_176114086_sources().await, ZVUK_176114086_PHRASE, SYNC_PLAY_SEEK.gridded())]
#[case::zvuk_176114086_sync_seek_play(zvuk_176114086_sources().await, ZVUK_176114086_PHRASE, SYNC_SEEK_PLAY.gridded())]
#[case::zvuk_176114086_sequential_sync(zvuk_176114086_sources().await, ZVUK_176114086_PHRASE, SEQUENTIAL_SYNC.gridded())]
#[case::zvuk_176114086_paused_sync_then_play(zvuk_176114086_sources().await, ZVUK_176114086_PHRASE, PAUSED_SYNC.gridded())]
#[case::zvuk_176114086_tempo_up_120hz(zvuk_176114086_sources().await, ZVUK_176114086_PHRASE, TEMPO_UP_120.gridded())]
#[case::zvuk_176114086_tempo_down_30hz(zvuk_176114086_sources().await, ZVUK_176114086_PHRASE, TEMPO_DOWN_30.gridded())]
async fn real_track_product_rows_reach_the_pcm_oracle(
    #[case] provider: PreparedSources,
    #[case] start: Start,
    #[case] case: SyncCase,
) {
    run(case, provider, start).await;
}

#[kithara::test(native, tokio, multi_thread, serial, timeout(Long))]
#[case::synthetic(source_synthetic().await, FOUR_DECK_SYNC)]
#[case::cross_style(source_cross_style_provider().await, CROSS_STYLE_SYNC)]
async fn four_deck_product_mix_reaches_the_pcm_oracle(
    #[case] provider: PreparedSources,
    #[case] case: SyncCase,
) {
    run_with_decoder(case, provider, CUE, None, 0..case.decks).await;
}

#[kithara::test(native, tokio, multi_thread, serial, timeout(Long))]
#[case::hls_mp3_deck_0(source_hls_mp3_plain().await, CUE, FOUR_DECK_SYNC, 0)]
#[case::hls_mp3_deck_1(source_hls_mp3_plain().await, CUE, FOUR_DECK_SYNC, 1)]
#[case::hls_mp3_deck_2(source_hls_mp3_plain().await, CUE, FOUR_DECK_SYNC, 2)]
#[case::hls_mp3_deck_3(source_hls_mp3_plain().await, CUE, FOUR_DECK_SYNC, 3)]
#[case::mp3_same_deck_0(source_mp3_same().await, CUE, FOUR_DECK_SYNC, 0)]
#[case::mp3_same_deck_1(source_mp3_same().await, CUE, FOUR_DECK_SYNC, 1)]
#[case::mp3_same_deck_2(source_mp3_same().await, CUE, FOUR_DECK_SYNC, 2)]
#[case::mp3_same_deck_3(source_mp3_same().await, CUE, FOUR_DECK_SYNC, 3)]
#[case::tunnel_deck_0(tunnel_sources().await, TUNNEL_CUE, FOUR_DECK_SYNC.gridded(), 0)]
#[case::tunnel_deck_1(tunnel_sources().await, TUNNEL_CUE, FOUR_DECK_SYNC.gridded(), 1)]
#[case::tunnel_deck_2(tunnel_sources().await, TUNNEL_CUE, FOUR_DECK_SYNC.gridded(), 2)]
#[case::tunnel_deck_3(tunnel_sources().await, TUNNEL_CUE, FOUR_DECK_SYNC.gridded(), 3)]
#[case::zvuk_176114086_deck_0(zvuk_176114086_sources().await, ZVUK_176114086_PHRASE, FOUR_DECK_SYNC.gridded(), 0)]
#[case::zvuk_176114086_deck_1(zvuk_176114086_sources().await, ZVUK_176114086_PHRASE, FOUR_DECK_SYNC.gridded(), 1)]
#[case::zvuk_176114086_deck_2(zvuk_176114086_sources().await, ZVUK_176114086_PHRASE, FOUR_DECK_SYNC.gridded(), 2)]
#[case::zvuk_176114086_deck_3(zvuk_176114086_sources().await, ZVUK_176114086_PHRASE, FOUR_DECK_SYNC.gridded(), 3)]
#[case::synthetic_deck_0(source_synthetic().await, CUE, FOUR_DECK_SYNC, 0)]
#[case::synthetic_deck_1(source_synthetic().await, CUE, FOUR_DECK_SYNC, 1)]
#[case::synthetic_deck_2(source_synthetic().await, CUE, FOUR_DECK_SYNC, 2)]
#[case::synthetic_deck_3(source_synthetic().await, CUE, FOUR_DECK_SYNC, 3)]
#[case::cross_style_deck_0(source_cross_style_provider().await, CUE, CROSS_STYLE_SYNC, 0)]
#[case::cross_style_deck_1(source_cross_style_provider().await, CUE, CROSS_STYLE_SYNC, 1)]
#[case::cross_style_deck_2(source_cross_style_provider().await, CUE, CROSS_STYLE_SYNC, 2)]
#[case::cross_style_deck_3(source_cross_style_provider().await, CUE, CROSS_STYLE_SYNC, 3)]
#[case::hls_same_deck_0(source_hls_same_plain().await, CUE, FOUR_DECK_SYNC, 0)]
#[case::hls_same_deck_1(source_hls_same_plain().await, CUE, FOUR_DECK_SYNC, 1)]
#[case::hls_same_deck_2(source_hls_same_plain().await, CUE, FOUR_DECK_SYNC, 2)]
#[case::hls_same_deck_3(source_hls_same_plain().await, CUE, FOUR_DECK_SYNC, 3)]
#[case::drm_same_deck_0(source_hls_same_drm().await, CUE, FOUR_DECK_SYNC, 0)]
#[case::drm_same_deck_1(source_hls_same_drm().await, CUE, FOUR_DECK_SYNC, 1)]
#[case::drm_same_deck_2(source_hls_same_drm().await, CUE, FOUR_DECK_SYNC, 2)]
#[case::drm_same_deck_3(source_hls_same_drm().await, CUE, FOUR_DECK_SYNC, 3)]
#[case::mp3_distinct_deck_0(source_mp3_distinct().await, CUE, FOUR_DECK_SYNC, 0)]
#[case::mp3_distinct_deck_1(source_mp3_distinct().await, CUE, FOUR_DECK_SYNC, 1)]
#[case::mp3_distinct_deck_2(source_mp3_distinct().await, CUE, FOUR_DECK_SYNC, 2)]
#[case::mp3_distinct_deck_3(source_mp3_distinct().await, CUE, FOUR_DECK_SYNC, 3)]
#[case::drm_mp3_deck_0(source_hls_mp3_drm().await, CUE, FOUR_DECK_SYNC, 0)]
#[case::drm_mp3_deck_1(source_hls_mp3_drm().await, CUE, FOUR_DECK_SYNC, 1)]
#[case::drm_mp3_deck_2(source_hls_mp3_drm().await, CUE, FOUR_DECK_SYNC, 2)]
#[case::drm_mp3_deck_3(source_hls_mp3_drm().await, CUE, FOUR_DECK_SYNC, 3)]
async fn independent_four_deck_product_rows_reach_the_pcm_oracle(
    #[case] provider: PreparedSources,
    #[case] start: Start,
    #[case] case: SyncCase,
    #[case] audible_deck: usize,
) {
    run_with_decoder(case, provider, start, None, audible_deck..audible_deck + 1).await;
}

#[kithara::fixture]
pub(crate) async fn synthetic_sources() -> PreparedSources {
    prepared_sources(Provider::Synthetic).await
}
#[kithara::fixture]
pub(crate) async fn sweep_sources() -> PreparedSources {
    prepared_sources(Provider::Sweep).await
}
#[kithara::fixture]
pub(crate) async fn mixed_sources() -> PreparedSources {
    prepared_sources(Provider::HlsMp3(HlsProtection::Plain)).await
}

#[kithara::fixture]
async fn source_mp3_same() -> PreparedSources {
    prepared_sources(Provider::Mp3Same).await
}

#[kithara::fixture]
async fn source_hls_same_drm() -> PreparedSources {
    prepared_sources(Provider::HlsSame(HlsProtection::Drm)).await
}

#[kithara::fixture]
async fn source_synthetic() -> PreparedSources {
    prepared_sources(Provider::Synthetic).await
}

#[kithara::fixture]
async fn source_ambient_trip_hop_provider() -> PreparedSources {
    prepared_sources(AMBIENT_TRIP_HOP_PROVIDER).await
}

#[kithara::fixture]
async fn source_downtempo_house_provider() -> PreparedSources {
    prepared_sources(DOWNTEMPO_HOUSE_PROVIDER).await
}

#[kithara::fixture]
async fn source_techno_breakbeat_provider() -> PreparedSources {
    prepared_sources(TECHNO_BREAKBEAT_PROVIDER).await
}

#[kithara::fixture]
async fn source_cross_style_provider() -> PreparedSources {
    prepared_sources(CROSS_STYLE_PROVIDER).await
}

#[kithara::fixture]
async fn source_hls_same_plain() -> PreparedSources {
    prepared_sources(Provider::HlsSame(HlsProtection::Plain)).await
}

#[kithara::fixture]
async fn source_mp3_distinct() -> PreparedSources {
    prepared_sources(Provider::Mp3Distinct).await
}

#[kithara::fixture]
async fn source_hls_mp3_plain() -> PreparedSources {
    prepared_sources(Provider::HlsMp3(HlsProtection::Plain)).await
}

#[kithara::fixture]
async fn source_hls_mp3_drm() -> PreparedSources {
    prepared_sources(Provider::HlsMp3(HlsProtection::Drm)).await
}

#[kithara::fixture]
pub(crate) async fn tunnel_sources() -> PreparedSources {
    prepared_sources(Provider::Library(TUNNEL)).await
}

#[kithara::fixture]
pub(crate) async fn zvuk_176114086_sources() -> PreparedSources {
    prepared_sources(Provider::Library(ZVUK_176114086)).await
}

#[cfg(not(target_os = "android"))]
#[kithara::test(native, tokio, multi_thread, serial, timeout(Long), tracing("info"))]
#[case::paused_sync_then_play(PAUSED_SYNC)]
#[case::play_sync_seek(PLAY_SYNC_SEEK)]
async fn mixed_mp3_and_hls_keep_the_pcm_contract_on_symphonia(#[case] case: SyncCase) {
    let prepared = source_hls_mp3_plain().await;
    run_with_decoder(
        case,
        prepared,
        CUE,
        Some((DecoderBackend::Symphonia, EventDecoderBackend::Symphonia)),
        0..case.decks,
    )
    .await;
}

mod paused_preparation {
    use kithara::{
        output::{LiveOutput, OutputGroup},
        platform::{sync::mpsc, tokio::sync::oneshot},
        signal::AudioSpec,
    };
    use kithara_integration_tests::HlsFixtureBuilder;

    use super::*;

    struct PreparationOutput {
        released: mpsc::Receiver<()>,
        overrun: Option<oneshot::Sender<Option<u64>>>,
        frames: u64,
        limit: u64,
    }

    impl LiveOutput for PreparationOutput {
        fn reconfigure(&mut self, _spec: AudioSpec) {}

        fn write_stereo(&mut self, frames: usize, _left: &[f32], _right: &[f32]) {
            if self.released.try_recv().is_ok() {
                if let Some(overrun) = self.overrun.take() {
                    let _ = overrun.send(None);
                }
                return;
            }
            self.frames += u64::try_from(frames).expect("bounded output block");
            if self.frames > self.limit
                && let Some(overrun) = self.overrun.take()
            {
                let _ = overrun.send(Some(self.frames));
            }
        }
    }

    #[kithara::test]
    #[case::at_the_limit(4, None)]
    #[case::overrun_before_release(5, Some(5 * BLOCK_FRAMES))]
    fn preparation_output_reports_the_complete_window(
        #[case] blocks: usize,
        #[case] expected: Option<usize>,
    ) {
        let (overrun, signal) = oneshot::channel();
        let (released, release) = mpsc::channel();
        let mut output = PreparationOutput {
            released: release,
            overrun: Some(overrun),
            frames: 0,
            limit: u64::try_from(4 * BLOCK_FRAMES).expect("control delivery window"),
        };
        let samples = [0.0; BLOCK_FRAMES];
        for _ in 0..blocks {
            output.write_stereo(BLOCK_FRAMES, &samples, &samples);
        }
        released.send(()).expect("close the preparation window");
        output.write_stereo(BLOCK_FRAMES, &samples, &samples);
        let report = futures::FutureExt::now_or_never(signal)
            .expect("final output report is ready")
            .expect("output observer remains attached")
            .map(|frames| usize::try_from(frames).expect("bounded output window"));
        assert_eq!(report, expected);
    }

    #[kithara::test(native, tokio, multi_thread, serial)]
    #[kithara_test_utils::kithara::hang_watchdog(ctx = String)]
    async fn a_paused_seek_waits_for_its_source_without_running_the_output_clock() {
        let mut prepared = prepared_sources(Provider::HlsMp3(HlsProtection::Plain)).await;
        let hls = prepared
            .server
            .create_hls(
                HlsFixtureBuilder::new()
                    .variant_count(1)
                    .segments_per_variant(6)
                    .segment_duration_secs(2.0)
                    .packaged_audio_aac_lc(44_100, CHANNELS),
            )
            .await
            .expect("finite source with a withheld seek segment");
        let gate = prepared.server.register_segment_gate(hls.token(), 0, 1);
        prepared.paths[0] = hls.master_url().to_string();
        let beat_frames: usize = (f64::from(PAUSED_SYNC.sample_rate) * 60.0 / START_BPM)
            .ceil()
            .as_();
        let capture_frames = beat_frames + BLOCK_FRAMES;
        let (pcm, closing) = {
            let mut harness = ProductHarness::new(PAUSED_SYNC, &prepared, CUE, Audible::Mix).await;
            let (overrun, signal) = oneshot::channel();
            let (released, release) = mpsc::channel();
            let start = harness.host.position();
            let mut outputs = OutputGroup::new();
            outputs.push(PreparationOutput {
                released: release,
                overrun: Some(overrun),
                frames: start,
                limit: start + u64::try_from(4 * BLOCK_FRAMES).expect("control delivery window"),
            });
            harness
                .host
                .attach_outputs(Tap::Output, outputs)
                .await
                .expect("observe the real output clock");
            let preparation_item = harness.decks[0].current().expect("gated seek item").id;
            let preparation_seek =
                u64::try_from(harness.decks[0].observe(|observation| observation.seeks.len()))
                    .expect("bounded seek observation history");
            let release = kithara::platform::tokio::task::spawn(async move {
                let deadline = Instant::now() + LOAD_TIMEOUT;
                kithara_test_utils::wait_until(LOAD_TIMEOUT, "seek segment requested", || {
                    gate.requested() > 0
                })
                .await
                .expect("the seek waits on its actual media segment");
                let observations = || {
                    usdt_trace::events_of("paused_seek_preparation_observed")
                        .iter()
                        .filter(|event| {
                            event.field("item") == Some(u64::from(preparation_item))
                                && event.field("seek") == Some(preparation_seek)
                        })
                        .count()
                };
                let preparation_before = observations();
                let preparation = async {
                    kithara_test_utils::wait_until(
                        deadline.saturating_duration_since(Instant::now()),
                        "gated source remains pending across preparation observations",
                        || observations() >= preparation_before + 2,
                    )
                    .await
                    .expect("the seek waits for its source without running output");
                };
                futures::pin_mut!(signal, preparation);
                let report = match futures::future::select(signal, preparation).await {
                    futures::future::Either::Left((report, _)) => {
                        futures::future::Either::Left(futures::future::ready(report))
                    }
                    futures::future::Either::Right((_, signal)) => {
                        futures::future::Either::Right(signal)
                    }
                };
                assert!(gate.requested() > 0, "the withheld segment is load-bearing");
                gate.release();
                released
                    .send(())
                    .expect("the output observer remains attached");
                report
                    .await
                    .expect("the output observer closes its preparation report")
            });
            hang_tick!("prepare the paused source and confirm audible PCM".to_owned());
            harness.run_operations(PAUSED_SYNC).await;
            let ready = SyncCase {
                ride: TempoRide::Hold(START_BPM),
                ..PAUSED_SYNC
            };
            harness.ride_tempo(ready).await;
            let overrun = release.await.expect("the media release controller joins");
            assert_eq!(
                overrun, None,
                "waiting for paused seek PCM must not render beyond its control delivery"
            );
            let pcm = harness
                .capture_frames(ready, capture_frames, capture_frames)
                .await;
            let wrong_sources: Vec<_> = (0..ready.decks)
                .map(|deck| {
                    kithara_integration_tests::pcm_oracle::prepared(
                        &prepared.provider().wrong_control_reference(deck),
                    )
                    .expect("independent wrong-source payload")
                })
                .collect();
            let mut failures = harness
                .physical_mix_failures(ready, &pcm, &wrong_sources)
                .await;
            failures.append(&mut harness.failures);
            assert!(
                failures.is_empty(),
                "the post-seek PCM matches its physical source laws: {}",
                failures.join("\n")
            );
            (pcm, ProductHarness::close(harness))
        };
        closing.await;
        assert_eq!(pcm.len(), capture_frames * usize::from(CHANNELS));
        assert!(pcm.iter().any(|sample| *sample != 0.0));
    }
}
