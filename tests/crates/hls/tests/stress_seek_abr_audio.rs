#![cfg(not(target_arch = "wasm32"))]

use std::ops::Range;

use kithara::{
    assets::{AssetStore, StorageBackend},
    audio::{AudioConfig, AudioControl, AudioRead, AudioSession, ReadOutcome},
    hls::{Hls, HlsConfig},
    platform::{CancelToken, sync::Arc, time::Duration, tokio::task::spawn_blocking},
    play::{PlayWorker, PlayWorkerConfig, TrackConfig},
    stream::{AudioCodec, ContainerFormat, MediaInfo, Stream},
};
use kithara_integration_tests::{
    CreatedHls, HlsFixtureBuilder, TestServerHelper, auto,
    bufpool_ext::{TestPools, pools},
    fixture_protocol::{DelayRule, PcmPattern},
    hls_fixture::create_test_downloader,
    mock::LaneAudio,
    usdt_trace,
};
use kithara_test_fixtures::{
    hls_fixtures::{hls_header_fifty, hls_pcm_fifty, hls_pcm_fifty_descending},
    signal::{self, SignalDirection as Direction, detect_direction},
};
use kithara_test_utils::{TestTempDir, Xorshift64};
use num_traits::AsPrimitive;
use tracing::info;

use crate::{
    common::test_defaults::SawWav,
    saw_chunk::{
        channel_mismatches, check_fractional_saw, check_fractional_saw_controls,
        first_invalid_sample, phase_steps,
    },
};

mod consts {
    use super::SawWav;

    pub(super) const D: SawWav = SawWav::DEFAULT;
    pub(super) const VARIANT_COUNT: usize = 2;
    pub(super) const SEGMENT_COUNT: usize = 50;
    pub(super) const SEEK_ITERATIONS: usize = 200;
    pub(super) const WARMUP_TIMEOUT_SECS: u64 = 30;
    /// Length of one read, in seconds of audio.
    pub(super) const CHUNK_SECS: f64 = 0.05;
    /// Chunks right after the switch that must all be descending.
    pub(super) const POST_SWITCH_CHUNKS: usize = 10;
}

#[derive(Clone, Copy, Debug)]
enum AbrAudioFixture {
    WavFileLike,
    FlacFmp4,
}

impl AbrAudioFixture {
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

fn assert_abr_size_probes(fixture: AbrAudioFixture, helper: &TestServerHelper, hls: &CreatedHls) {
    let total = helper.total_size_probe_count(hls);
    let per_variant: Vec<u64> = (0..hls.spec().variant_count)
        .map(|variant| helper.variant_size_probe_count(hls, variant))
        .collect();
    info!(
        ?fixture,
        total,
        ?per_variant,
        "size-probe counts after ABR stress"
    );
    match fixture {
        AbrAudioFixture::WavFileLike => {
            let all_variant_bound =
                u64::try_from(hls.spec().variant_count * hls.spec().segments_per_variant)
                    .expect("small fixture size");
            assert!(
                total < all_variant_bound,
                "WAV ABR lazy size probes must not probe every segment of every variant: \
                 total={total}, all_variant_bound={all_variant_bound}, per_variant={per_variant:?}"
            );
        }
        AbrAudioFixture::FlacFmp4 => {
            assert_eq!(
                total, 0,
                "FLAC/fMP4 ABR seeks must not issue size-probes; per_variant={per_variant:?}"
            );
        }
    }
}

type HlsAudio = LaneAudio<Stream<Hls<TestPools>>, TestPools>;

fn join_was_consumed(position: Duration) -> bool {
    usdt_trace::last("gapless_join_completed")
        .filter(|event| event.field("variant") == Some(1))
        .is_some_and(|event| {
            let end_ns = event
                .field("end_ns")
                .expect("join completion source boundary");
            assert_ne!(
                end_ns,
                u64::MAX,
                "join completion must have a source boundary"
            );
            position >= Duration::from_nanos(end_ns)
        })
}

/// Consume the committed join onto the low-bandwidth variant, including its mixed tail.
fn wait_for_abr_switch(
    audio: &mut impl AudioRead,
    buf: &mut [f32],
    channels: usize,
    require_source_geometry: bool,
) -> Option<Range<usize>> {
    info!("Phase 1: waiting to consume the completed ABR join...");
    let warmup_start = kithara::platform::time::Instant::now();
    let warmup_timeout = Duration::from_secs(consts::WARMUP_TIMEOUT_SECS);
    let mut warmup_ascending_chunks = 0u64;
    let mut warmup_unknown_chunks = 0u64;

    loop {
        assert!(
            warmup_start.elapsed() <= warmup_timeout,
            "ABR switch not detected within {}s (ascending={warmup_ascending_chunks}, \
             unknown={warmup_unknown_chunks})",
            consts::WARMUP_TIMEOUT_SECS,
        );
        let (n, position, span) = match audio.read(buf) {
            Ok(ReadOutcome::Pending { .. }) => continue,
            Ok(ReadOutcome::Frames {
                count,
                position,
                source_span,
                ..
            }) => {
                if require_source_geometry {
                    assert!(
                        source_span.is_some(),
                        "decoded saw has exact source geometry"
                    );
                }
                (count.get(), position, source_span)
            }
            Ok(ReadOutcome::Eof { .. }) => panic!(
                "Hit EOF before ABR switch (ascending={warmup_ascending_chunks}, \
                 unknown={warmup_unknown_chunks})"
            ),
            Err(e) => panic!("warmup decode error: {e}"),
        };
        if join_was_consumed(position) {
            if !require_source_geometry {
                return None;
            }
            let span = span.expect("decoded saw has exact source geometry");
            let join = usdt_trace::last("audio_join_processed")
                .expect("completed join has processed-frame geometry");
            assert_eq!(join.field("remaining"), Some(0), "join must be complete");
            let end = join
                .field("source_start")
                .expect("join source start")
                .checked_add(join.field("frames").expect("processed join frames"))
                .expect("join source end fits its native clock");
            if span.end() >= end {
                let first = usize::try_from(end.saturating_sub(span.start()))
                    .expect("join suffix offset fits the read");
                let first = first
                    .checked_mul(channels)
                    .expect("join suffix sample offset");
                assert!(
                    first <= n,
                    "completed join belongs to the observed native read"
                );
                info!(
                    end,
                    warmup_ascending_chunks,
                    warmup_unknown_chunks,
                    elapsed_ms = warmup_start.elapsed().as_millis(),
                    "ABR join consumed"
                );
                return Some(first..n);
            }
        }
        match detect_direction(&buf[..n], channels) {
            Direction::Ascending => warmup_ascending_chunks += 1,
            Direction::Descending | Direction::Unknown => warmup_unknown_chunks += 1,
        }
        if warmup_ascending_chunks.is_multiple_of(100) && warmup_ascending_chunks > 0 {
            info!(
                warmup_ascending_chunks,
                warmup_unknown_chunks,
                elapsed_ms = warmup_start.elapsed().as_millis(),
                "Still waiting for ABR switch..."
            );
        }
    }
}

#[kithara::test(native)]
fn a_frame_100224_blend_is_not_a_completed_abr_switch() {
    use kithara::{audio::mock::TestPcmReader, signal::AudioSpec};
    use kithara_test_fixtures::signal::Wave;

    const START: usize = 100_224;
    const CHUNK: usize = 1_152;
    const JOIN: usize = 1_764;
    let spec = AudioSpec::stereo(44_100u32.try_into().expect("sample rate"));
    let sample = |wave: Wave, frame| f32::from(wave.sample(frame, 44_100)) / 32_768.0;
    let samples: Vec<_> = (0..CHUNK * (2 + consts::POST_SWITCH_CHUNKS))
        .map(|offset| {
            let incoming = sample(Wave::SawtoothDescending, START + offset);
            if offset < JOIN {
                let gain = f32::from(u16::try_from(offset).expect("join offset"))
                    / f32::from(u16::try_from(JOIN).expect("join length"));
                sample(Wave::Sawtooth, START + offset).mul_add(1.0 - gain, incoming * gain)
            } else {
                incoming
            }
        })
        .collect();
    assert_eq!(
        detect_direction(&samples[..CHUNK], 1),
        Direction::Descending
    );
    assert_eq!(
        phase_steps(&samples[CHUNK..2 * CHUNK], 1)
            .into_iter()
            .filter(|&(_, prev, curr)| signal::phase::delta(prev, curr) != -1)
            .count(),
        612
    );

    let _trace = usdt_trace::scope();
    let frontier = spec.duration_for((2 * CHUNK) as u64).expect("frontier");
    tracing::event!(target: "kithara_audio_probe", tracing::Level::TRACE,
        probe = "gapless_join_completed", variant = 1u64,
        end_ns = u64::try_from(frontier.as_nanos()).expect("fixture nanoseconds"));
    let mut audio = TestPcmReader::with_samples(spec, samples);
    let mut buf = vec![0.0; CHUNK * 2];
    let pure = wait_for_abr_switch(&mut audio, &mut buf, 2, false);
    assert_eq!(
        audio.position(),
        frontier,
        "producer completion must wait for consumed PCM"
    );
    verify_post_switch_chunks(&mut audio, &mut buf, 2, pure);
}

#[kithara::test(native)]
#[should_panic(expected = "too many continuity breaks in post-switch chunk 0")]
fn a_completed_join_does_not_hide_corrupt_post_switch_pcm() {
    use kithara::{audio::mock::TestPcmReader, signal::AudioSpec};

    let _trace = usdt_trace::scope();
    let spec = AudioSpec::stereo(44_100u32.try_into().expect("sample rate"));
    let mut audio = TestPcmReader::with_samples(spec, vec![0.25; 128]);
    let frontier = spec.duration_for(32).expect("frontier");
    tracing::event!(target: "kithara_audio_probe", tracing::Level::TRACE,
        probe = "gapless_join_completed", variant = 1u64,
        end_ns = u64::try_from(frontier.as_nanos()).expect("fixture nanoseconds"));
    let mut buf = vec![0.0; 32];
    let pure = wait_for_abr_switch(&mut audio, &mut buf, 2, false);
    verify_post_switch_chunks(&mut audio, &mut buf, 2, pure);
}

/// Phase 2: every chunk right after the switch is valid, descending saw, with
/// at most the one break the decoder handoff leaves.
fn verify_post_switch_chunks(
    audio: &mut impl AudioRead,
    buf: &mut [f32],
    channels: usize,
    pure: Option<Range<usize>>,
) {
    info!(
        "Phase 2: verifying {} post-switch chunks are descending...",
        consts::POST_SWITCH_CHUNKS
    );

    let mut pure = pure.filter(|range| !range.is_empty());
    let total = consts::POST_SWITCH_CHUNKS
        .checked_add(usize::from(pure.is_some()))
        .expect("one optional suffix plus the original chunks");
    for chunk_idx in 0..total {
        let chunk = if let Some(range) = pure.take() {
            buf.get(range).expect("observed pure suffix")
        } else {
            let n = match audio.read(buf) {
                Ok(ReadOutcome::Frames { count, .. }) => count.get(),
                Ok(ReadOutcome::Pending { .. }) => {
                    panic!("read returned 0 in post-switch chunk {chunk_idx}");
                }
                Ok(ReadOutcome::Eof { .. }) => {
                    panic!("unexpected EOF in post-switch chunk {chunk_idx}");
                }
                Err(e) => panic!("post-switch decode error at chunk {chunk_idx}: {e}"),
            };
            &buf[..n]
        };

        if let Some((j, sample)) = first_invalid_sample(chunk) {
            panic!("invalid sample in post-switch chunk {chunk_idx} offset {j}: {sample}");
        }
        if channels == 2
            && let Some((f, l, r)) = channel_mismatches(chunk).next()
        {
            panic!("L/R mismatch in post-switch chunk {chunk_idx} frame {f}: L={l} R={r}");
        }

        let break_count = phase_steps(chunk, channels)
            .into_iter()
            .filter(|&(_, prev, curr)| signal::phase::delta(prev, curr) != -1)
            .count();
        assert!(
            break_count <= 1,
            "too many continuity breaks in post-switch chunk {chunk_idx}: {break_count}"
        );
        if break_count == 1 {
            info!(
                chunk_idx,
                "post-switch chunk has 1 expected decoder handoff break"
            );
        }

        let dir = detect_direction(chunk, channels);
        assert_eq!(
            dir,
            Direction::Descending,
            "post-switch chunk {chunk_idx} direction is {dir:?}, expected Descending"
        );
    }

    info!(
        post_switch_ok = consts::POST_SWITCH_CHUNKS,
        "Phase 2 complete: all post-switch chunks descending"
    );
}

/// What the random seek cycles found wrong, out of how many reads.
#[derive(Debug, Default)]
struct SeekTally {
    successful_reads: u64,
    channel_mismatches: u64,
    continuity_errors: u64,
    first_continuity_error: Option<String>,
    direction_errors: u64,
}

impl SeekTally {
    /// Tally one post-seek chunk: valid samples, channels that agree, a saw
    /// that steps one frame at a time, and no ascending run after the switch.
    fn record(
        &mut self,
        iteration: usize,
        pos_secs: f64,
        chunk: &[f32],
        channels: usize,
        source_span: kithara::signal::SourceSpan,
    ) {
        if let Some((j, sample)) = first_invalid_sample(chunk) {
            panic!("invalid sample at seek #{iteration} offset {j}: {sample} (pos {pos_secs:.4}s)");
        }

        if channels == 2 {
            for (frame, l, r) in channel_mismatches(chunk) {
                self.channel_mismatches += 1;
                if self.channel_mismatches <= 3 {
                    info!(iteration, frame, l, r, pos_secs, "Channel mismatch");
                }
            }
        }

        if let Err(error) = check_fractional_saw(
            chunk,
            channels,
            source_span,
            signal::Wave::SawtoothDescending,
            None,
            Some(Duration::from_secs_f64(pos_secs)),
        ) {
            self.continuity_errors += 1;
            self.first_continuity_error.get_or_insert_with(|| {
                format!("seek {iteration}, requested={pos_secs:?}, span={source_span:?}: {error}")
            });
        }

        let dir = detect_direction(chunk, channels);
        if dir != Direction::Descending && dir != Direction::Unknown {
            self.direction_errors += 1;
            if self.direction_errors <= 3 {
                info!(
                    iteration,
                    direction = ?dir,
                    pos_secs,
                    "Unexpected direction (expected SawtoothDescending)"
                );
            }
        }

        self.successful_reads += 1;
    }
}

/// Phase 3: random seeks each read back a clean descending chunk.
fn random_seek_cycles(audio: &mut HlsAudio, buf: &mut [f32], channels: usize, max_seek_secs: f64) {
    info!(
        "Phase 3: {} random seek+read cycles...",
        consts::SEEK_ITERATIONS
    );

    check_fractional_saw_controls();
    let mut rng = Xorshift64::new(0xab25_5017_c400_0000);
    let mut tally = SeekTally::default();

    for i in 0..consts::SEEK_ITERATIONS {
        let pos_secs = rng.range_f64(0.001, max_seek_secs);
        audio
            .seek(Duration::from_secs_f64(pos_secs))
            .unwrap_or_else(|e| panic!("seek #{i} to {pos_secs:.4}s failed: {e}"));

        let (n, source_span) = match audio.read(buf) {
            Ok(ReadOutcome::Frames {
                count, source_span, ..
            }) => (
                count.get(),
                source_span.expect("post-seek read has an exact source span"),
            ),
            Ok(ReadOutcome::Pending { .. } | ReadOutcome::Eof { .. }) => continue,
            Err(e) => panic!("seek read error at iteration {i}: {e}"),
        };
        tally.record(i, pos_secs, &buf[..n], channels, source_span);

        if (i + 1) % 50 == 0 {
            info!(iteration = i + 1, ?tally, "Progress");
        }
    }

    info!(
        ?tally,
        "Phase 3 complete: {} seek+read cycles",
        consts::SEEK_ITERATIONS
    );

    assert_eq!(
        tally.channel_mismatches, 0,
        "L/R channel data diverged {} times",
        tally.channel_mismatches
    );
    assert_eq!(
        tally.continuity_errors, 0,
        "{} fractional saw content or geometry errors: {:?}",
        tally.continuity_errors, tally.first_continuity_error
    );
    assert_eq!(
        tally.direction_errors, 0,
        "{} direction errors (expected descending after ABR switch)",
        tally.direction_errors
    );
}

/// Phase 4: a seek near the end reads valid samples through to EOF.
fn drain_tail_to_eof(audio: &mut HlsAudio, buf: &mut [f32], final_seek_secs: f64) {
    info!("Phase 4: seek near end + read to EOF...");

    audio
        .seek(Duration::from_secs_f64(final_seek_secs))
        .unwrap_or_else(|e| panic!("final seek to {final_seek_secs:.4}s failed: {e}"));

    let mut remaining_samples = 0u64;
    let mut saw_eof = false;
    loop {
        match audio.read(buf) {
            Ok(ReadOutcome::Pending { .. }) => break,
            Ok(ReadOutcome::Frames { count, .. }) => {
                remaining_samples += count.get() as u64;
                assert!(
                    first_invalid_sample(&buf[..count.get()]).is_none(),
                    "invalid sample in final tail read",
                );
            }
            Ok(ReadOutcome::Eof { .. }) => {
                saw_eof = true;
                break;
            }
            Err(e) => panic!("final drain error: {e}"),
        }
    }

    assert!(saw_eof, "expected EOF after reading all remaining data");

    info!(remaining_samples, "Phase 4 complete: EOF confirmed");
}

#[kithara::fixture]
async fn wav_abr(
    hls_header_fifty: Vec<u8>,
    hls_pcm_fifty: Vec<u8>,
    hls_pcm_fifty_descending: Vec<u8>,
) -> (TestServerHelper, CreatedHls) {
    let segment_duration = consts::D.segment_duration_secs();
    let delay_rules = vec![DelayRule {
        variant: Some(0),
        segment_gte: Some(3),
        delay_ms: 500,
        ..Default::default()
    }];
    let init_segment = Arc::new(hls_header_fifty);
    let v0_pcm = Arc::new(hls_pcm_fifty);
    let v1_pcm = Arc::new(hls_pcm_fifty_descending);

    info!(
        init_size = init_segment.len(),
        v0_size = v0_pcm.len(),
        v1_size = v1_pcm.len(),
        segments = consts::SEGMENT_COUNT,
        "Generated WAV data for two variants"
    );

    let helper = TestServerHelper::new().await;
    let server = helper
        .create_hls(
            HlsFixtureBuilder::new()
                .variant_count(consts::VARIANT_COUNT)
                .segments_per_variant(consts::SEGMENT_COUNT)
                .segment_size(consts::D.segment_size)
                .segment_duration_secs(segment_duration)
                .custom_data_per_variant(vec![Arc::clone(&v0_pcm), Arc::clone(&v1_pcm)])
                .init_data_per_variant(vec![Arc::clone(&init_segment), Arc::clone(&init_segment)])
                .variant_bandwidths(vec![5_000_000, 1_000_000])
                .delay_rules(delay_rules.clone()),
        )
        .await
        .expect("create HLS fixture");
    (helper, server)
}

#[kithara::fixture]
async fn flac_abr() -> (TestServerHelper, CreatedHls) {
    let segment_duration = consts::D.segment_duration_secs();
    let delay_rules = vec![DelayRule {
        variant: Some(0),
        segment_gte: Some(3),
        delay_ms: 500,
        ..Default::default()
    }];
    let helper = TestServerHelper::new().await;
    let created = helper
        .create_hls(
            HlsFixtureBuilder::new()
                .variant_count(consts::VARIANT_COUNT)
                .segments_per_variant(consts::SEGMENT_COUNT)
                .segment_duration_secs(segment_duration)
                .variant_bandwidths(vec![5_000_000, 1_000_000])
                .delay_rules(delay_rules)
                .packaged_audio_per_variant_pcm_flac(
                    consts::D.sample_rate,
                    consts::D.channels,
                    vec![PcmPattern::Ascending, PcmPattern::Descending],
                ),
        )
        .await
        .expect("create FLAC/fMP4 ABR fixture");
    (helper, created)
}

/// ABR variant switch stress test with ascending/descending saw-tooth verification.
///
/// Scenario:
/// 1. Two variants: V0 (ascending, high bandwidth, delayed) and V1 (descending, low bandwidth)
/// 2. ABR starts on V0, switches to V1 when V0 segments become slow
/// 3. Consume the completed join, then verify descending PCM
/// 4. 200 random seeks with direction + integrity checks
///
/// Flash collapses `timeout(Long)` to 1s. Cold FLAC/fMP4 packaging exceeds
/// that wall budget once, so the literal and targeted nextest override keep
/// Long's 30s real allowance.
#[kithara::test(
    native,
    tokio,
    serial,
    timeout(Duration::from_secs(30)),
    hang_timeout_secs(3),
    tracing("kithara_abr=debug,kithara_audio=debug,kithara_hls=debug,kithara_stream=debug")
)]
#[case::wav_file_like(AbrAudioFixture::WavFileLike, wav_abr().await)]
#[case::flac_fmp4(AbrAudioFixture::FlacFmp4, flac_abr().await)]
async fn stress_seek_abr_audio(
    #[case] fixture: AbrAudioFixture,
    #[case] prepared: (TestServerHelper, CreatedHls),
) {
    let _trace = usdt_trace::scope();
    let (helper, hls) = prepared;
    let url = hls.master_url();

    info!(?fixture, %url, "HLS server ready with 2 variants");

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
        .initial_abr_mode(auto(0))
        .build();

    let config = (
        AudioConfig::<Hls<TestPools>>::for_stream(hls_config)
            .media_info(fixture.media_info())
            .build(),
        TrackConfig::builder().block_on_underrun(true).build(),
    );
    let mut audio = kithara_integration_tests::mock::load_audio(&worker, config)
        .await
        .expect("create Audio<Stream<Hls>> pipeline");

    let spec = audio.spec();
    info!(
        sample_rate = spec.sample_rate,
        channels = spec.channels(),
        "Audio pipeline created"
    );

    let result = spawn_blocking(move || {
        let _ = audio.preload();
        let channels = usize::from(spec.channels());
        let chunk_samples = num_traits::cast::<f64, usize>(
            consts::CHUNK_SECS * f64::from(spec.sample_rate.get()) * f64::from(spec.channels()),
        )
        .unwrap_or(usize::MAX);
        let mut buf = vec![0.0f32; chunk_samples];

        let pure = wait_for_abr_switch(&mut audio, &mut buf, channels, true)
            .expect("decoded saw has exact source geometry");
        verify_post_switch_chunks(&mut audio, &mut buf, channels, Some(pure));

        let segments: f64 = consts::SEGMENT_COUNT.as_();
        let total_secs = audio
            .duration()
            .map_or(segments * consts::CHUNK_SECS * 20.0, |d| d.as_secs_f64());
        random_seek_cycles(
            &mut audio,
            &mut buf,
            channels,
            (total_secs - consts::CHUNK_SECS).max(0.1),
        );
        drain_tail_to_eof(
            &mut audio,
            &mut buf,
            (total_secs - consts::CHUNK_SECS).max(0.0),
        );
    })
    .await;

    match result {
        Ok(()) => {
            assert_abr_size_probes(fixture, &helper, &hls);
            info!(?fixture, "ABR stress test passed");
        }
        Err(e) => panic!("spawn_blocking failed: {e}"),
    }
}
