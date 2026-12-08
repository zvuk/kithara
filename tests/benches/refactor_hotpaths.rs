#![forbid(unsafe_code)]

use std::{
    fs,
    io::{Read, Seek, SeekFrom},
    num::{NonZeroU32, NonZeroU128, NonZeroUsize},
};

use axum::{
    Router,
    body::Body,
    extract::{Path, Request},
    http::{Method, StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use bytes::Bytes;
use criterion::{BatchSize, BenchmarkId, Criterion, SamplingMode, Throughput};
use kithara::{
    assets::{AssetStore, StorageBackend},
    audio::{AudioConfig, AudioRead, mock::TestPcmReader},
    download::{Downloader, DownloaderConfig},
    file::{File, FileConfig},
    hls::{Hls, HlsConfig},
    host::{HostConfig, HostSettings},
    net::{HttpClient, NetOptions},
    platform::{
        CancelToken,
        time::Duration,
        tokio::runtime::{Builder, Runtime},
    },
    play::{PlayWorker, PlayWorkerConfig, SessionDuckingMode, TrackConfig},
    queue::RepeatMode,
    resampler::{
        Resampler, ResamplerConfig, ResamplerMode, ResamplerOptions, ResamplerQuality,
        ResamplerSettings, create_resampler, rubato::RubatoBackend,
    },
    signal::{
        AudioSpec, ChannelLayout, ExponentialApproach, FrameCount, InterleavedView, PlanarBuffer,
        SourceSpan,
    },
    stream::Stream,
};
use kithara_dsp::{deinterleave_channels_into_at, interleave_into};
use kithara_integration_tests::{
    auto,
    bufpool_ext::{TestPools, pools},
    offline::{OfflinePlayer, OfflinePlayerOptions},
};
use kithara_test_fixtures::{
    assets::signal_mp3_track_sine440_187s, integration_fixtures::benchmark_half,
};
use kithara_test_utils::TestHttpServer;
use tempfile::TempDir;
use url::Url;

mod filter_chain;

mod consts {
    pub(super) const HLS_SEGMENT_COUNT: usize = 6;
    pub(super) const HLS_SEGMENT_SIZE: usize = 96_000;
    pub(super) const AUDIO_READ_TARGET_SAMPLES: usize = 32_768;
    pub(super) const HLS_READ_TARGET_BYTES: usize = 196_608;
    pub(super) const HLS_SEEK_POSITIONS: [u64; 5] = [0, 32_000, 128_000, 256_000, 384_000];
}

/// Frames per planar layout pass: one large device block.
const LAYOUT_FRAMES: usize = 4096;
/// Sample rate of the layout benches.
const LAYOUT_RATE: NonZeroU32 = NonZeroU32::new(48_000).expect("48 kHz is non-zero");
/// Frames per `SourceSteps` quantum benchmark.
const SOURCE_STEPS_FRAMES: u64 = 512;

/// The generated full-length MPEG clip the benchmark server and decoders read.
fn test_mp3_bytes() -> &'static [u8] {
    signal_mp3_track_sine440_187s().bytes()
}

fn make_runtime() -> Runtime {
    Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap_or_else(|e| panic!("failed to build tokio runtime: {e}"))
}

fn make_pcm(frames: usize, channels: usize) -> Vec<f32> {
    let total = frames * channels;
    (0..total)
        .map(|i| {
            #[expect(
                clippy::cast_precision_loss,
                reason = "bounded small integer to f32 in deterministic test signal"
            )]
            let value = (i % 128) as f32;
            value / 128.0 - 0.5
        })
        .collect()
}

fn make_planar(frames: usize) -> [Vec<f32>; 2] {
    let interleaved = make_pcm(frames, 2);
    [
        interleaved.iter().step_by(2).copied().collect(),
        interleaved.iter().skip(1).step_by(2).copied().collect(),
    ]
}

fn make_output(resampler: &dyn Resampler) -> [Vec<f32>; 2] {
    [
        vec![0.0; resampler.output_frames_next()],
        vec![0.0; resampler.output_frames_next()],
    ]
}

fn build_resampler(source_rate: u32, target_rate: u32, frames: usize) -> Box<dyn Resampler> {
    let settings = ResamplerSettings::builder()
        .channels(NonZeroUsize::new(2).unwrap_or_else(|| panic!("bench channels")))
        .mode(ResamplerMode::FixedRatio {
            source_sample_rate: NonZeroU32::new(source_rate)
                .unwrap_or_else(|| panic!("bench source rate")),
            target_sample_rate: NonZeroU32::new(target_rate)
                .unwrap_or_else(|| panic!("bench target rate")),
        })
        .quality(ResamplerQuality::High)
        .options(ResamplerOptions::builder().chunk_size(frames).build())
        .pools(pools())
        .build();
    let config = ResamplerConfig::builder()
        .backend(RubatoBackend::new())
        .settings(settings)
        .build();
    Box::new(
        create_resampler(&config)
            .unwrap_or_else(|err| panic!("bench resampler should build: {err}")),
    )
}

fn process_stereo(
    resampler: &mut dyn Resampler,
    input: &[Vec<f32>; 2],
    output: &mut [Vec<f32>; 2],
) -> usize {
    let input_refs = [&input[0][..], &input[1][..]];
    let (left, right) = output.split_at_mut(1);
    let mut output_refs = [&mut left[0][..], &mut right[0][..]];
    resampler
        .process_into_buffer(&input_refs, &mut output_refs)
        .unwrap_or_else(|err| panic!("bench resampler process should succeed: {err}"))
        .second()
}

#[expect(
    clippy::needless_pass_by_value,
    reason = "axum handler requires owned request"
)]
fn serve_mp3_with_range(req: Request) -> Response {
    if req.method() == Method::HEAD {
        return Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "audio/mpeg")
            .header(header::CONTENT_LENGTH, test_mp3_bytes().len().to_string())
            .body(Body::empty())
            .unwrap_or_else(|e| panic!("failed to build head response: {e}"));
    }

    if let Some(range_header) = req
        .headers()
        .get(header::RANGE)
        .and_then(|v| v.to_str().ok())
        && let Some(range) = range_header.strip_prefix("bytes=")
    {
        let mut parts = range.split('-');
        let start = parts
            .next()
            .and_then(|s| s.parse::<usize>().ok())
            .unwrap_or(0);
        let last = test_mp3_bytes().len().saturating_sub(1);
        let end = parts
            .next()
            .and_then(|s| s.parse::<usize>().ok())
            .map_or(last, |end| end.min(last));

        if start <= end && start < test_mp3_bytes().len() {
            let chunk = &test_mp3_bytes()[start..=end];
            return Response::builder()
                .status(StatusCode::PARTIAL_CONTENT)
                .header(header::CONTENT_TYPE, "audio/mpeg")
                .header(header::CONTENT_LENGTH, chunk.len().to_string())
                .header(
                    header::CONTENT_RANGE,
                    format!("bytes {start}-{end}/{}", test_mp3_bytes().len()),
                )
                .body(Body::from(Bytes::from_static(chunk)))
                .unwrap_or_else(|e| panic!("failed to build partial response: {e}"));
        }
    }

    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "audio/mpeg")
        .header(header::CONTENT_LENGTH, test_mp3_bytes().len().to_string())
        .body(Body::from(Bytes::from_static(test_mp3_bytes())))
        .unwrap_or_else(|e| panic!("failed to build full response: {e}"))
}

async fn mp3_endpoint(req: Request) -> Response {
    serve_mp3_with_range(req)
}

const fn hls_master_playlist() -> &'static str {
    r#"#EXTM3U
#EXT-X-VERSION:6
#EXT-X-STREAM-INF:BANDWIDTH=640000,CODECS="mp4a.40.2"
v0.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=1280000,CODECS="mp4a.40.2"
v1.m3u8
"#
}

fn hls_media_playlist(variant: usize) -> String {
    let mut lines = String::from(
        "#EXTM3U\n#EXT-X-VERSION:6\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:0\n#EXT-X-PLAYLIST-TYPE:VOD\n",
    );
    for segment in 0..consts::HLS_SEGMENT_COUNT {
        lines.push_str("#EXTINF:4.0,\n");
        lines.push_str(&format!("seg/{variant}/{segment}.bin\n"));
    }
    lines.push_str("#EXT-X-ENDLIST\n");
    lines
}

fn hls_segment_data(variant: usize, segment: usize) -> Vec<u8> {
    #[expect(
        clippy::cast_possible_truncation,
        reason = "synthetic fixture byte pattern is intentionally 8-bit"
    )]
    let pattern = ((variant * 37 + segment * 11) % 256) as u8;
    vec![pattern; consts::HLS_SEGMENT_SIZE]
}

async fn hls_master_endpoint() -> &'static str {
    hls_master_playlist()
}

async fn hls_variant_0_endpoint() -> String {
    hls_media_playlist(0)
}

async fn hls_variant_1_endpoint() -> String {
    hls_media_playlist(1)
}

async fn hls_segment_endpoint(Path((variant, segment)): Path<(usize, String)>) -> Response {
    let Some(segment_index) = segment
        .strip_suffix(".bin")
        .and_then(|value| value.parse::<usize>().ok())
    else {
        return StatusCode::NOT_FOUND.into_response();
    };

    if variant > 1 || segment_index >= consts::HLS_SEGMENT_COUNT {
        return StatusCode::NOT_FOUND.into_response();
    }

    (
        [(header::CONTENT_TYPE, "application/octet-stream")],
        hls_segment_data(variant, segment_index),
    )
        .into_response()
}

fn app() -> Router {
    Router::new()
        .route("/test.mp3", get(mp3_endpoint).head(mp3_endpoint))
        .route("/master.m3u8", get(hls_master_endpoint))
        .route("/v0.m3u8", get(hls_variant_0_endpoint))
        .route("/v1.m3u8", get(hls_variant_1_endpoint))
        .route("/seg/{variant}/{segment}", get(hls_segment_endpoint))
}

fn bench_resampler_process(c: &mut Criterion) {
    let mut group = c.benchmark_group("refactor_resampler");
    group.sample_size(20);
    group.measurement_time(Duration::from_secs(8));

    group.bench_function(BenchmarkId::new("case", "unity_ratio_process"), |b| {
        let mut resampler = build_resampler(44_100, 44_100, 4_096);
        let input = make_planar(4_096);
        let mut output = make_output(&*resampler);

        b.iter(|| {
            let frames = process_stereo(&mut *resampler, &input, &mut output);
            std::hint::black_box(frames);
            resampler.reset();
        });
    });

    group.bench_function(BenchmarkId::new("case", "fixed_ratio_process"), |b| {
        let mut resampler = build_resampler(48_000, 44_100, 8_192);
        let input = make_planar(8_192);
        let mut output = make_output(&*resampler);

        b.iter(|| {
            let frames = process_stereo(&mut *resampler, &input, &mut output);
            std::hint::black_box(frames);
            resampler.reset();
        });
    });

    group.finish();
}

fn bench_audio_file_new_and_read(c: &mut Criterion) {
    let rt = make_runtime();

    let mut group = c.benchmark_group("refactor_audio_pipeline");
    group.sample_size(10);
    group.measurement_time(Duration::from_secs(10));

    group.bench_function(BenchmarkId::new("case", "new_and_read"), |b| {
        b.iter_batched(
            || {
                let temp_dir = TempDir::new().unwrap_or_else(|e| panic!("tempdir failed: {e}"));
                let file_path = temp_dir.path().join("bench.mp3");
                fs::write(&file_path, test_mp3_bytes())
                    .unwrap_or_else(|e| panic!("failed to write bench mp3: {e}"));
                (temp_dir, file_path)
            },
            |(_temp_dir, file_path)| {
                rt.block_on(async move {
                    let pools = pools();
                    let file_config = FileConfig::for_src(file_path.into())
                        .store(
                            AssetStore::builder(pools.clone())
                                .backend(StorageBackend::Memory)
                                .build(),
                        )
                        .build();
                    let config = AudioConfig::<File<TestPools>>::for_stream(file_config)
                        .hint(("mp3").to_string())
                        .build();
                    let worker = PlayWorker::new(PlayWorkerConfig::builder(pools).build());
                    let mut audio = kithara_integration_tests::mock::load_audio(
                        &worker,
                        (config, TrackConfig::default()),
                    )
                    .await
                    .unwrap_or_else(|e| panic!("audio init failed: {e}"));

                    let mut buf = [0.0_f32; 4_096];
                    let mut total = 0usize;
                    while total < consts::AUDIO_READ_TARGET_SAMPLES {
                        match audio.read(&mut buf) {
                            Ok(kithara::audio::ReadOutcome::Frames { count, .. }) => {
                                total += count.get();
                            }
                            Ok(kithara::audio::ReadOutcome::Pending { .. }) => continue,
                            Ok(kithara::audio::ReadOutcome::Eof { .. }) => break,
                            Err(e) => panic!("audio read failed: {e}"),
                        }
                    }
                    std::hint::black_box(total);
                });
            },
            BatchSize::SmallInput,
        );
    });

    group.finish();
}

fn bench_hls_stream_seek_read(c: &mut Criterion) {
    let rt = make_runtime();
    let server = rt.block_on(TestHttpServer::new(app()));
    let master_url: Url = server.url("/master.m3u8");
    let server_guard = server;

    let mut group = c.benchmark_group("refactor_hls_downloader");
    group.sampling_mode(SamplingMode::Flat);
    group.sample_size(10);
    group.warm_up_time(Duration::from_secs(1));
    group.measurement_time(Duration::from_secs(2));

    group.bench_function(BenchmarkId::new("case", "new_seek_read_cycle"), |b| {
        let _ = &server_guard;
        b.iter_batched(
            || (),
            |()| {
                let url = master_url.clone();
                rt.block_on(async move {
                    let pools = pools();
                    let net = NetOptions::builder().pool_max_idle_per_host(8).build();
                    let downloader = Downloader::new(
                        DownloaderConfig::for_client(HttpClient::new(
                            net,
                            pools.clone(),
                            CancelToken::never(),
                        ))
                        .runtime(kithara::platform::tokio::runtime::Handle::current())
                        .build(),
                    );
                    let store = AssetStore::builder(pools.clone())
                        .backend(StorageBackend::Memory)
                        .max_bytes(200_000)
                        .build();
                    let config = HlsConfig::for_url(url)
                        .store(store)
                        .pools(pools)
                        .initial_abr_mode(auto(1))
                        .downloader(downloader)
                        .download_batch_size(3)
                        .look_ahead_bytes(96_000)
                        .build();

                    let mut stream = Stream::<Hls<TestPools>>::new(config)
                        .await
                        .unwrap_or_else(|e| panic!("stream init failed: {e}"));

                    let mut buf = [0_u8; 8_192];
                    let mut total = 0usize;
                    while total < consts::HLS_READ_TARGET_BYTES {
                        let n = stream
                            .read(&mut buf)
                            .unwrap_or_else(|e| panic!("stream read failed: {e}"));
                        if n == 0 {
                            break;
                        }
                        total += n;
                    }

                    for seek_pos in consts::HLS_SEEK_POSITIONS {
                        if let Some(len) = stream.len()
                            && seek_pos > len
                        {
                            continue;
                        }
                        stream
                            .seek(SeekFrom::Start(seek_pos))
                            .unwrap_or_else(|e| panic!("seek failed at {seek_pos}: {e}"));
                        let n = stream
                            .read(&mut buf)
                            .unwrap_or_else(|e| panic!("read after seek failed: {e}"));
                        std::hint::black_box(n);
                    }

                    std::hint::black_box(total);
                });
            },
            BatchSize::SmallInput,
        );
    });

    group.finish();
}

/// Planar ↔ interleaved layout in `kithara-signal`.
fn bench_layout(c: &mut Criterion) {
    let mut group = c.benchmark_group("refactor_layout");
    let pools = pools();
    let frames = FrameCount::new(LAYOUT_FRAMES);
    for channels in [2_u16, 6] {
        let spec = AudioSpec::new(ChannelLayout::unspecified(channels), LAYOUT_RATE);
        let width = usize::from(channels);
        let planar = PlanarBuffer::new(&pools, spec, frames)
            .unwrap_or_else(|err| panic!("bench planar storage: {err}"));
        let mut interleaved = vec![0.0_f32; LAYOUT_FRAMES * width];
        group.bench_function(
            BenchmarkId::new("case", format!("interleave_{channels}ch")),
            |b| {
                b.iter(|| {
                    interleave_into(planar.view(), std::hint::black_box(&mut interleaved)).is_ok()
                });
            },
        );
        let source = vec![0.25_f32; LAYOUT_FRAMES * width];
        let view = InterleavedView::new(&source, spec, frames)
            .unwrap_or_else(|err| panic!("bench interleaved view: {err}"));
        let mut planes = vec![vec![0.0_f32; LAYOUT_FRAMES]; width];
        let mut destinations: Vec<&mut [f32]> = planes.iter_mut().map(Vec::as_mut_slice).collect();
        group.bench_function(
            BenchmarkId::new("case", format!("deinterleave_{channels}ch")),
            |b| {
                b.iter(|| {
                    deinterleave_channels_into_at(view, std::hint::black_box(&mut destinations), 0)
                        .is_ok()
                });
            },
        );
    }
    group.finish();
}

fn source_steps_cases() -> [(&'static str, SourceSpan); 6] {
    let rate_48k = LAYOUT_RATE;
    let rate_44k = NonZeroU32::new(44_100).expect("44.1 kHz is non-zero");
    let q32 = NonZeroU128::new(1_u128 << 32).expect("Q32 denominator");
    let third = NonZeroU128::new(3).expect("third denominator");

    let rational_constant_pow2 = SourceSpan::try_from((
        (10_000_u128 << 32) + 123_456,
        (1_u128 << 32) + (1_u128 << 29),
        q32,
        rate_48k,
        SOURCE_STEPS_FRAMES,
    ))
    .expect("rational constant pow2 span");

    let audio_den = NonZeroU128::new(44_100 * 1024).expect("audio ramp denominator");
    let rational_ramp_audio_rate = SourceSpan::try_from((
        10_000 * audio_den.get() + 7,
        audio_den.get(),
        37,
        audio_den,
        rate_44k,
        SOURCE_STEPS_FRAMES,
    ))
    .expect("rational ramp audio rate span");

    let approach_curve = ExponentialApproach::new(1.0, 1.05, 240.0).expect("approach curve");
    let approach_unscaled_dyadic = SourceSpan::approaching(
        (10_000_u128 << 32) + 777,
        q32,
        approach_curve,
        0,
        rate_48k,
        SOURCE_STEPS_FRAMES,
    )
    .expect("approach unscaled dyadic span");

    let resumed_curve = ExponentialApproach::new(1.0, 1.033_333_333_333_333_4, 240.0)
        .expect("resumed curve")
        .resumed(383)
        .expect("resumed phase");
    let approach_resumed_odd_origin = SourceSpan::approaching(
        30_001,
        third,
        resumed_curve,
        0,
        rate_48k,
        SOURCE_STEPS_FRAMES,
    )
    .expect("approach resumed odd origin span");

    let host_clock =
        SourceSpan::new(0, SOURCE_STEPS_FRAMES, rate_48k, SOURCE_STEPS_FRAMES).expect("host clock");
    let source_44k = SourceSpan::approaching(
        30_001,
        third,
        approach_curve,
        0,
        rate_44k,
        SOURCE_STEPS_FRAMES,
    )
    .expect("44.1 kHz approach");
    let approach_scaled_44k_48k = host_clock
        .map_output_span(0, source_44k)
        .expect("scaled 147/160 approach");

    let instant_curve = ExponentialApproach::new(1.0, 1.05, 0.0).expect("instant curve");
    let approach_settled_instant = SourceSpan::approaching(
        30_001,
        third,
        instant_curve,
        0,
        rate_48k,
        SOURCE_STEPS_FRAMES,
    )
    .expect("approach settled instant span");

    [
        ("rational_constant_pow2", rational_constant_pow2),
        ("rational_ramp_audio_rate", rational_ramp_audio_rate),
        ("approach_unscaled_dyadic", approach_unscaled_dyadic),
        ("approach_resumed_odd_origin", approach_resumed_odd_origin),
        ("approach_scaled_44k_48k", approach_scaled_44k_48k),
        ("approach_settled_instant", approach_settled_instant),
    ]
}

fn run_source_steps(span: SourceSpan) -> (u64, f64, f64) {
    let mut steps = span.source_steps().expect("bench source steps");
    let mut frame_acc = 0_u64;
    let mut frac_acc = 0.0_f64;
    let mut adv_acc = 0.0_f64;
    for _ in 0..SOURCE_STEPS_FRAMES {
        let step = steps.next_step().expect("bench source step");
        frame_acc = frame_acc.wrapping_add(step.frame);
        frac_acc += step.fraction;
        adv_acc += step.advance;
    }
    (frame_acc, frac_acc, adv_acc)
}

fn bench_source_steps(c: &mut Criterion) {
    let mut group = c.benchmark_group("source_steps");
    group.throughput(Throughput::Elements(SOURCE_STEPS_FRAMES));
    for (label, span) in source_steps_cases() {
        group.bench_function(BenchmarkId::new("case", label), |b| {
            b.iter(|| run_source_steps(*std::hint::black_box(&span)));
        });
    }
    group.finish();
}

async fn render_player(ducking: SessionDuckingMode) -> OfflinePlayer {
    let rate = NonZeroU32::new(48_000).expect("bench sample rate");
    let player = OfflinePlayer::with_options(
        OfflinePlayerOptions::builder()
            .crossfade_duration(0.02)
            .block_on_underrun(true)
            .build(),
        HostConfig::offline(pools())
            .max_block_frames(NonZeroU32::new(1024).expect("bench block"))
            .settings(
                HostSettings::builder()
                    .sample_rate(rate)
                    .ducking(ducking)
                    .build(),
            )
            .build(),
    )
    .await;
    let source = player.pcm_deck(Box::new(TestPcmReader::with_pcm(
        AudioSpec::stereo(rate),
        120.0,
        benchmark_half(),
    )));
    player
        .with_queue(|queue| queue.set_repeat(RepeatMode::All))
        .await;
    player.load_and_fadein(source).await;
    player.set_volume(0.5).await.expect("bench gain");
    let warm = player.render(48_000).await;
    assert!(
        warm.iter().any(|sample| sample.abs() > 0.0),
        "bench must render audio"
    );
    player
}

#[path = "support/render_buffers.rs"]
mod render_buffer_cases;

fn bench_render_buffers(c: &mut Criterion) {
    let runtime = make_runtime();
    let mut group = c.benchmark_group("render_buffers");
    for (label, frames) in [("settled", 128), ("moving", 257), ("seek_tail", 1023)] {
        let player = runtime.block_on(render_player(SessionDuckingMode::Soft));
        runtime.block_on(render_buffer_cases::admit_player(&player, label, frames));
        let mut high = false;
        group.bench_function(BenchmarkId::new("case", format!("{label}_{frames}")), |b| {
            b.iter(|| {
                let output = runtime.block_on(async {
                    if label == "moving" {
                        high = !high;
                        player
                            .set_volume(if high { 0.75 } else { 0.5 })
                            .await
                            .expect("bench gain change");
                    } else if label == "seek_tail" {
                        player.seek(0.0).await;
                    }
                    player.render(frames).await
                });
                std::hint::black_box(output);
            });
        });
        assert_eq!(player.metrics().decode_errors(), 0, "bench decode failure");
        let output = runtime.block_on(player.render(frames));
        assert!(
            output.iter().any(|sample| sample.abs() > 0.0),
            "bench ended in silence"
        );
        runtime.block_on(player.close());
    }
    group.finish();
}

#[path = "support/deck_eq_curves.rs"]
mod deck_eq_curves;
#[path = "support/filter_sweep.rs"]
mod filter_sweep;
#[path = "support/slot_gain.rs"]
mod slot_gain;

fn criterion_benchmarks(c: &mut Criterion) {
    deck_eq_curves::bench(c);
    filter_sweep::bench(c);
    slot_gain::host_curve(c);
    slot_gain::gain_shape(c);
    slot_gain::matrix(c);
    bench_resampler_process(c);
    bench_audio_file_new_and_read(c);
    bench_hls_stream_seek_read(c);
    bench_layout(c);
    bench_source_steps(c);
    bench_render_buffers(c);
    render_buffer_cases::bench(c);
    filter_chain::bench(c);
}

include!("support/refactor_hotpaths.rs");

metabench::main!(
    criterion = criterion_benchmarks,
    benchmarks = [
        REFACTOR_RESAMPLER,
        REFACTOR_AUDIO,
        REFACTOR_HLS,
        REFACTOR_LAYOUT,
        REFACTOR_SOURCE_STEPS,
        REFACTOR_RENDER_PLAYER,
        REFACTOR_DECK_EQ,
        REFACTOR_FILTER_SWEEP,
        REFACTOR_SLOT_HOST,
        REFACTOR_SLOT_SHAPE,
        REFACTOR_SLOT_MATRIX,
        REFACTOR_FILTER_CHAIN,
        REFACTOR_ADOPT,
        REFACTOR_REFILL,
        REFACTOR_JUMP,
        REFACTOR_DUCK,
    ],
    allocator = std::alloc::System,
);
