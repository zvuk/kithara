use std::{
    fs::{self, OpenOptions},
    io::Write,
    num::{NonZeroU32, NonZeroU64, NonZeroUsize},
    path::Path,
};

use criterion::{BatchSize, BenchmarkId, Criterion, SamplingMode, Throughput};
use kithara::{
    abr::{AbrEvent, AbrReason},
    analysis::{
        AnalysisDemand, AnalysisFile, AnalysisFileSpec, AnalysisProgress, AnalysisToken,
        AnalysisWorker, AnalysisWorkerConfig, AnalyzerBuilder, BeatAnalysisConfig,
    },
    assets::{AssetStore, StorageBackend},
    audio::{AudioConfig, AudioRead, AudioSession, ReadOutcome},
    effects::{LimiterConfig, PeakLimiter},
    events::EventBus,
    file::{File, FileConfig},
    hls::{AbrMode, Hls, HlsConfig, HlsEvent},
    platform::{
        time::Duration,
        tokio::{
            runtime::{Builder, Runtime},
            task::spawn,
        },
    },
    play::{
        PlayWorker, PlayWorkerConfig, PlaybackResamplerBackend, TrackConfig, WarpControls,
        WarpControlsChange,
    },
    signal::{AudioChunk, AudioChunkInfo, AudioSpec},
    stream::{AudioCodec, ContainerFormat, MediaInfo},
    stretch::{ElasticConfig, ElasticEngine, ElasticRequest, StretchKind, build_engine},
    sync::SpeedCurve,
    warp::{Pitch, Warp, WarpConfig, WarpRenderer},
};
use kithara_integration_tests::{
    CreatedHls, HlsFixtureBuilder, TestServerHelper,
    bufpool_ext::{Pools, TestPools, pools},
    event::TestEvent,
    hls_fixture::create_test_downloader,
    reads::{blocking_audio, read_until_samples},
    waits::wait_for_event,
};
use kithara_test_fixtures::{assets::signal_mp3_track_sine440_187s, hls_fixtures::hls_saw_6};
use kithara_test_utils::{test::setup_tracing, wait_until};
use num_traits::ToPrimitive;
use tempfile::TempDir;

mod consts {
    pub(super) const CHANNELS: usize = 2;
    pub(super) const SAMPLE_RATE: u32 = 44_100;
    pub(super) const ANALYSIS_CHUNK_SECONDS: u64 = 16;
    pub(super) const DECODE_READ_LIMIT: usize = 16_384;
    pub(super) const STRETCH_FRAMES: usize = 8_192;
    pub(super) const CONTROL_OUTPUT_FRAMES: usize = 4_096;
    pub(super) const CONTROL_SOURCE_FRAMES: usize = 4_800;
}

struct PrimeFixture {
    discarded_output: Vec<f32>,
    request: ElasticRequest,
    source: Vec<f32>,
    source_history: Vec<f32>,
    source_lookahead: Vec<f32>,
}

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

fn make_pcm(frames: usize) -> Vec<f32> {
    let mut state = 0x5eed_1234_u32;
    let mut pcm = Vec::with_capacity(frames * consts::CHANNELS);
    let sample_rate = consts::SAMPLE_RATE
        .to_f32()
        .unwrap_or_else(|| panic!("bench sample rate exceeds f32"));
    let phase_step = 440.0 * std::f32::consts::TAU / sample_rate;
    let mut phase = 0.0_f32;
    for _ in 0..frames {
        state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        let noise = (state >> 8)
            .to_f32()
            .unwrap_or_else(|| panic!("bench noise sample exceeds f32"))
            / 16_777_215.0
            - 0.5;
        let sample = phase.sin().mul_add(0.4, noise * 0.1);
        pcm.push(sample);
        pcm.push(sample * 0.8);
        phase += phase_step;
        if phase >= std::f32::consts::TAU {
            phase -= std::f32::consts::TAU;
        }
    }
    pcm
}

fn frame_throughput(frames: usize) -> Throughput {
    Throughput::Elements(
        u64::try_from(frames).unwrap_or_else(|_| panic!("bench frame count exceeds u64")),
    )
}

fn make_chunk(pools: &Pools, pcm: &[f32]) -> AudioChunk {
    let spec = AudioSpec::new(
        u16::try_from(consts::CHANNELS).unwrap_or_else(|_| panic!("bench channels")),
        NonZeroU32::new(consts::SAMPLE_RATE).unwrap_or_else(|| panic!("bench sample rate")),
    );
    let mut samples = pools
        .get_with_len::<f32>(pcm.len())
        .unwrap_or_else(|error| panic!("bench PCM allocation failed: {error}"));
    samples.clone_from_slice(pcm);
    AudioChunk::new(
        AudioChunkInfo {
            spec,
            frames: u32::try_from(pcm.len() / consts::CHANNELS)
                .unwrap_or_else(|_| panic!("bench frame count")),
            ..AudioChunkInfo::default()
        },
        samples,
    )
}

fn stretch_config(backend: StretchKind, pools: &Pools) -> ElasticConfig<TestPools> {
    ElasticConfig::builder()
        .backend(backend)
        .pools(pools.clone())
        .sample_rate(consts::SAMPLE_RATE)
        .channels(consts::CHANNELS)
        .max_source_frames(consts::STRETCH_FRAMES)
        .max_output_frames(consts::STRETCH_FRAMES)
        .build()
        .unwrap_or_else(|error| panic!("invalid stretch benchmark config: {error}"))
}

fn stretch_engine(backend: StretchKind, pools: &Pools) -> Box<dyn ElasticEngine> {
    build_engine(stretch_config(backend, pools))
        .unwrap_or_else(|error| panic!("failed to prepare {backend} benchmark engine: {error}"))
}

fn prime_fixture(engine: &dyn ElasticEngine) -> PrimeFixture {
    let latency = engine.capabilities().latency();
    let request = ElasticRequest::new(latency.second(), latency.second())
        .unwrap_or_else(|error| panic!("invalid {latency:?} benchmark prime request: {error}"));
    PrimeFixture {
        discarded_output: vec![0.0; request.output_frames() * consts::CHANNELS],
        request,
        source: make_pcm(request.source_frames()),
        source_history: make_pcm(latency.first()),
        source_lookahead: make_pcm(latency.first()),
    }
}

fn prime_engine(engine: &mut dyn ElasticEngine, fixture: &mut PrimeFixture) {
    engine
        .prime(
            fixture.request,
            &fixture.source_history,
            &fixture.source_lookahead,
            &fixture.source,
            &mut fixture.discarded_output,
        )
        .unwrap_or_else(|error| panic!("failed to prime stretch benchmark engine: {error}"));
}

fn bench_gapless_trim(c: &mut Criterion) {
    let rt = make_runtime();
    let temp_dir = TempDir::new().unwrap_or_else(|e| panic!("tempdir failed: {e}"));
    let file_path = temp_dir.path().join("audit-gapless.mp3");
    fs::write(&file_path, test_mp3_bytes())
        .unwrap_or_else(|e| panic!("failed to write bench mp3: {e}"));

    let mut group = c.benchmark_group("audit_gapless_trim");
    group.sampling_mode(SamplingMode::Flat);
    group.sample_size(20);
    group.warm_up_time(Duration::from_secs(1));
    group.measurement_time(Duration::from_secs(4));

    group.bench_function("decode_mp3_to_eof", |b| {
        b.iter(|| {
            rt.block_on(async {
                let pools = pools();
                let file_config = FileConfig::for_src(file_path.clone().into())
                    .store(
                        AssetStore::builder(pools.clone())
                            .backend(StorageBackend::Memory)
                            .build(),
                    )
                    .build();
                let config = AudioConfig::<File<TestPools>>::for_stream(file_config)
                    .hint("mp3".to_string())
                    .build();
                let worker = PlayWorker::new(PlayWorkerConfig::builder(pools).build());
                let audio = kithara_integration_tests::mock::load_audio(
                    &worker,
                    (
                        config,
                        TrackConfig::builder().block_on_underrun(true).build(),
                    ),
                )
                .await
                .unwrap_or_else(|e| panic!("audio init failed: {e}"));
                let (_audio, total) = blocking_audio(audio, |audio| {
                    let mut buf = [0.0_f32; 8_192];
                    let mut total = 0_usize;
                    let mut reached_eof = false;
                    for _ in 0..consts::DECODE_READ_LIMIT {
                        match audio.read(&mut buf) {
                            Ok(ReadOutcome::Frames { count, .. }) => total += count.get(),
                            Ok(ReadOutcome::Pending { .. }) => continue,
                            Ok(ReadOutcome::Eof { .. }) => {
                                reached_eof = true;
                                break;
                            }
                            Err(e) => panic!("audio read failed: {e}"),
                        }
                    }
                    assert!(reached_eof, "decode exceeded its bounded read budget");
                    total
                })
                .await;
                std::hint::black_box(total);
            });
        });
    });

    group.finish();
}

async fn analyze_track(
    analysis_worker: &AnalysisWorker,
    play_worker: &PlayWorker<TestPools>,
    file_path: &Path,
    store: &AssetStore<TestPools>,
    token: &AnalysisToken,
) -> AnalysisProgress {
    let file_config = FileConfig::for_src(file_path.to_path_buf().into())
        .store(store.clone())
        .build();
    let config = AudioConfig::<File<TestPools>>::for_stream(file_config)
        .hint("mp3".to_owned())
        .build();
    let reader =
        kithara_integration_tests::mock::load_audio(play_worker, (config, TrackConfig::default()))
            .await
            .unwrap_or_else(|error| panic!("analysis benchmark reader failed to open: {error}"));
    let rate = reader.spec().sample_rate;
    let (mut results, _producer, _completion) = analysis_worker
        .analyze(
            Box::new(reader),
            token.clone(),
            rate,
            0,
            AnalysisDemand::ALL,
        )
        .expect("the analysis pass opens");
    while results.changed().await.is_ok() {}

    let progress = results.borrow().clone();
    progress.unwrap_or_else(|| panic!("analysis benchmark produced no result"))
}

fn assert_complete_analysis(worker: &AnalysisWorker, progress: &AnalysisProgress) -> u64 {
    let analysis = progress.analysis();
    assert!(
        worker.fingerprint().beat().is_some(),
        "benchmark requires an effective beat detector"
    );
    assert!(analysis.is_settled(), "analysis did not reach final state");
    assert!(analysis.waveform().is_some(), "waveform result is missing");
    let beat = analysis
        .beat()
        .unwrap_or_else(|| panic!("beat result is missing"));
    assert!(
        beat.artifact().bpm().is_finite() && beat.artifact().bpm() > 0.0,
        "beat detector produced no effective BPM"
    );
    assert!(
        !beat.artifact().beats().is_empty(),
        "beat detector produced no beat markers"
    );
    assert!(
        !progress.is_resumable(),
        "settled analysis retained resume state"
    );
    analysis
        .extent()
        .filter(|extent| *extent > 0)
        .unwrap_or_else(|| panic!("analysis benchmark result has no source extent"))
}

fn bench_analysis_worker(c: &mut Criterion) {
    let rt = make_runtime();
    let temp_dir = TempDir::new().unwrap_or_else(|e| panic!("tempdir failed: {e}"));
    let file_path = temp_dir.path().join("audit-analysis.mp3");
    fs::write(&file_path, test_mp3_bytes())
        .unwrap_or_else(|e| panic!("failed to write bench mp3: {e}"));
    let pools = pools();
    let store = AssetStore::builder(pools.clone())
        .backend(StorageBackend::Memory)
        .build();
    let play_worker = PlayWorker::new(
        PlayWorkerConfig::builder(pools.clone())
            .runtime(Some(rt.handle().clone()))
            .build(),
    );
    let builder = AnalyzerBuilder::<PlaybackResamplerBackend, TestPools>::new(pools.clone())
        .with_beat_config(BeatAnalysisConfig::default())
        .with_beat()
        .with_waveform(NonZeroU32::MIN);
    let analysis_worker = AnalysisWorker::new(AnalysisWorkerConfig::for_builder(builder).build());
    let token = AnalysisToken::from("perf-audit-track");

    let warm = rt.block_on(analyze_track(
        &analysis_worker,
        &play_worker,
        &file_path,
        &store,
        &token,
    ));
    let source_frames = assert_complete_analysis(&analysis_worker, &warm);

    {
        let mut group = c.benchmark_group("audit_analysis_worker");
        group.sampling_mode(SamplingMode::Flat);
        group.sample_size(20);
        group.warm_up_time(Duration::from_secs(1));
        group.measurement_time(Duration::from_secs(4));
        group.throughput(Throughput::Elements(source_frames));

        group.bench_function("decode_waveform_and_beat_to_settled", |b| {
            b.iter_with_large_drop(|| {
                let progress = rt.block_on(analyze_track(
                    &analysis_worker,
                    &play_worker,
                    std::hint::black_box(&file_path),
                    &store,
                    &token,
                ));
                assert_complete_analysis(&analysis_worker, &progress);
                std::hint::black_box(progress)
            });
        });

        group.finish();
    }

    let chunk_frames = NonZeroU64::new(
        u64::from(warm.analysis().source_sample_rate().get()) * consts::ANALYSIS_CHUNK_SECONDS,
    )
    .unwrap_or_else(|| panic!("analysis checkpoint chunk size is zero"));
    let file_spec = AnalysisFileSpec::for_analysis(warm.analysis(), chunk_frames)
        .unwrap_or_else(|error| panic!("analysis checkpoint spec failed: {error}"));
    let mut checkpoint = c.benchmark_group("audit_analysis_checkpoint");
    checkpoint.sampling_mode(SamplingMode::Flat);
    checkpoint.sample_size(50);
    checkpoint.warm_up_time(Duration::from_secs(1));
    checkpoint.measurement_time(Duration::from_secs(4));
    checkpoint.throughput(Throughput::Elements(source_frames));
    checkpoint.bench_function("serialize_full_update", |b| {
        b.iter_with_large_drop(|| {
            std::hint::black_box(
                AnalysisFile::create(
                    std::hint::black_box(&file_spec),
                    std::hint::black_box(&warm),
                )
                .unwrap_or_else(|error| panic!("analysis checkpoint encoding failed: {error}")),
            )
        });
    });
    checkpoint.finish();
}

fn bench_stretch_prepare(c: &mut Criterion) {
    let pools = pools();
    let mut group = c.benchmark_group("audit_stretch_prepare");
    group.sampling_mode(SamplingMode::Flat);
    group.sample_size(20);
    group.warm_up_time(Duration::from_secs(1));
    group.measurement_time(Duration::from_secs(4));

    for &backend in StretchKind::all() {
        group.bench_with_input(
            BenchmarkId::new("prepare", backend.to_string().to_ascii_lowercase()),
            &backend,
            |b, &backend| {
                b.iter_batched(
                    || stretch_config(backend, &pools),
                    |config| {
                        build_engine(config).unwrap_or_else(|error| {
                            panic!("failed to prepare {backend} benchmark engine: {error}")
                        })
                    },
                    BatchSize::PerIteration,
                );
            },
        );
    }

    group.finish();
}

fn bench_stretch_backends(c: &mut Criterion) {
    let pools = pools();
    let steady_request = ElasticRequest::new(consts::STRETCH_FRAMES, consts::STRETCH_FRAMES)
        .unwrap_or_else(|error| panic!("invalid steady stretch request: {error}"));
    let control_requests = [
        ElasticRequest::new(consts::CONTROL_OUTPUT_FRAMES, consts::CONTROL_OUTPUT_FRAMES)
            .unwrap_or_else(|error| panic!("invalid unity control request: {error}")),
        ElasticRequest::new(consts::CONTROL_SOURCE_FRAMES, consts::CONTROL_OUTPUT_FRAMES)
            .unwrap_or_else(|error| panic!("invalid changed control request: {error}")),
    ];
    let steady_source = make_pcm(steady_request.source_frames());
    let control_source = make_pcm(consts::CONTROL_SOURCE_FRAMES);

    let mut group = c.benchmark_group("audit_stretch");
    group.sampling_mode(SamplingMode::Flat);
    group.sample_size(20);
    group.warm_up_time(Duration::from_secs(1));
    group.measurement_time(Duration::from_secs(4));

    for &backend in StretchKind::all() {
        let mut prime_target = stretch_engine(backend, &pools);
        let mut prime_buffers = prime_fixture(prime_target.as_ref());
        group.throughput(frame_throughput(prime_buffers.request.output_frames()));
        group.bench_function(
            BenchmarkId::new("prime", backend.to_string().to_ascii_lowercase()),
            |b| {
                b.iter(|| {
                    prime_target
                        .prime(
                            prime_buffers.request,
                            std::hint::black_box(&prime_buffers.source_history),
                            std::hint::black_box(&prime_buffers.source_lookahead),
                            std::hint::black_box(&prime_buffers.source),
                            std::hint::black_box(&mut prime_buffers.discarded_output),
                        )
                        .unwrap_or_else(|error| {
                            panic!("failed to prime {backend} benchmark engine: {error}")
                        });
                });
            },
        );
        drop(prime_target);

        let mut steady_target = stretch_engine(backend, &pools);
        let mut steady_prime = prime_fixture(steady_target.as_ref());
        prime_engine(steady_target.as_mut(), &mut steady_prime);
        let mut steady_output = vec![0.0; steady_request.output_frames() * consts::CHANNELS];
        group.throughput(frame_throughput(steady_request.output_frames()));
        group.bench_function(
            BenchmarkId::new("steady_process", backend.to_string().to_ascii_lowercase()),
            |b| {
                b.iter(|| {
                    steady_target
                        .process(
                            steady_request,
                            std::hint::black_box(&steady_source),
                            std::hint::black_box(&mut steady_output),
                        )
                        .unwrap_or_else(|error| {
                            panic!("failed to process {backend} steady benchmark block: {error}")
                        });
                });
            },
        );
        drop(steady_target);

        let mut control_target = stretch_engine(backend, &pools);
        let mut control_prime = prime_fixture(control_target.as_ref());
        prime_engine(control_target.as_mut(), &mut control_prime);
        let mut control_output = vec![0.0; consts::CONTROL_OUTPUT_FRAMES * consts::CHANNELS];
        let mut control_index = 0_usize;
        let pitch_scales = [1.0, 1.122_462_048_309_373];
        group.throughput(frame_throughput(consts::CONTROL_OUTPUT_FRAMES));
        group.bench_function(
            BenchmarkId::new(
                "live_control_change",
                backend.to_string().to_ascii_lowercase(),
            ),
            |b| {
                b.iter(|| {
                    control_index ^= 1;
                    let request = control_requests[control_index];
                    control_target
                        .set_pitch(std::hint::black_box(pitch_scales[control_index]))
                        .unwrap_or_else(|error| {
                            panic!("failed to set {backend} benchmark pitch: {error}")
                        });
                    control_target
                        .process(
                            request,
                            std::hint::black_box(
                                &control_source[..request.source_frames() * consts::CHANNELS],
                            ),
                            std::hint::black_box(&mut control_output),
                        )
                        .unwrap_or_else(|error| {
                            panic!("failed to process {backend} live-control block: {error}")
                        });
                });
            },
        );
    }

    group.finish();
}

/// Renders every source window `pcm` covers through prepared quanta, the way
/// the render lane does, and returns the source frame after the last window.
fn render_windows(
    renderer: &mut WarpRenderer<TestPools>,
    pools: &Pools,
    spec: AudioSpec,
    pcm: &[f32],
) -> u64 {
    let total = pcm.len() / consts::CHANNELS;
    let mut source = 0;
    loop {
        let start = usize::try_from(source).expect("source frame fits usize");
        if start == total {
            return source;
        }
        renderer.prepare(spec);
        renderer
            .prepare_engine_latency(spec)
            .expect("renderer service");
        let meta = AudioChunkInfo {
            spec,
            frame_offset: source,
            ..AudioChunkInfo::default()
        };
        let frames = renderer
            .prepare_source_window(meta, total - start, usize::MAX)
            .expect("source window")
            .get();
        if start + frames > total {
            return source;
        }
        let mut input = make_chunk(
            pools,
            &pcm[start * consts::CHANNELS..(start + frames) * consts::CHANNELS],
        );
        input.meta = AudioChunkInfo {
            frames: u32::try_from(frames).expect("window size"),
            ..meta
        };
        std::hint::black_box(
            renderer
                .render_quantum(input)
                .continue_value()
                .expect("prepared quantum"),
        );
        source += u64::try_from(frames).expect("source advance");
    }
}

fn bench_stretch_process(c: &mut Criterion) {
    let pcm = make_pcm(consts::STRETCH_FRAMES);
    let pools = pools();
    let spec = AudioSpec::new(
        u16::try_from(consts::CHANNELS).unwrap_or_else(|_| panic!("bench channels")),
        NonZeroU32::new(consts::SAMPLE_RATE).unwrap_or_else(|| panic!("bench sample rate")),
    );

    let mut group = c.benchmark_group("audit_stretch_process");
    group.sample_size(20);
    group.measurement_time(Duration::from_secs(4));
    group.throughput(frame_throughput(consts::STRETCH_FRAMES));

    for &backend in StretchKind::all() {
        let config = WarpConfig::builder()
            .speed(0.8)
            .backend(backend)
            .controls(WarpControls::builder().pitch(Pitch::HELD).build())
            .build();
        let backend_label = backend.to_string().to_ascii_lowercase();
        group.bench_function(
            BenchmarkId::new("process", format!("{backend_label}_ratio_1_25")),
            |b| {
                b.iter_batched(
                    || {
                        let warp = Warp::new((), &config);
                        let renderer = warp.renderer(spec, pools.clone());
                        let chunk = make_chunk(&pools, &pcm);
                        (renderer, chunk)
                    },
                    |(mut renderer, chunk): (WarpRenderer<TestPools>, AudioChunk)| {
                        let source = render_windows(&mut renderer, &pools, spec, &chunk.samples);
                        let start = usize::try_from(source).expect("source frame fits usize");
                        let held = chunk.frames() - start;
                        if held > 0 {
                            let frames = renderer
                                .prepare_terminal_quantum(held)
                                .expect("terminal quantum")
                                .get();
                            let mut input =
                                make_chunk(&pools, &chunk.samples[start * consts::CHANNELS..]);
                            input.meta.frame_offset = source;
                            input.meta.frames = u32::try_from(frames).expect("window size");
                            std::hint::black_box(
                                renderer
                                    .render_quantum(input)
                                    .continue_value()
                                    .expect("terminal input"),
                            );
                        }
                    },
                    BatchSize::SmallInput,
                );
            },
        );
    }

    group.finish();
}

async fn quality_switch(helper: &TestServerHelper, server: &CreatedHls) -> usize {
    let gate = helper.register_segment_gate(server.token(), 0, 2);
    let pools = pools();
    let bus = EventBus::new(8192);
    let mut events = bus.subscribe::<TestEvent>();
    let stream = HlsConfig::for_url(server.master_url())
        .downloader(create_test_downloader())
        .store(
            AssetStore::builder(pools.clone())
                .backend(StorageBackend::Memory)
                .cache_capacity(NonZeroUsize::new(16).expect("fixture resources"))
                .build(),
        )
        .pools(pools.clone())
        .events(bus.clone())
        .initial_abr_mode(AbrMode::manual(0))
        .look_ahead_bytes(600_000)
        .build();
    let config = AudioConfig::<Hls<TestPools>>::for_stream(stream)
        .media_info(
            MediaInfo::builder()
                .codec(AudioCodec::Pcm)
                .container(ContainerFormat::Wav)
                .build(),
        )
        .events(bus)
        .build();
    let config = (
        config,
        TrackConfig::builder().block_on_underrun(true).build(),
    );
    let worker = PlayWorker::new(PlayWorkerConfig::builder(pools).build());
    let audio = kithara_integration_tests::mock::load_audio(&worker, config)
        .await
        .expect("HLS audio");
    let (audio, warmup) = blocking_audio(audio, |audio| read_until_samples(audio, 8192)).await;
    assert!(warmup > 0, "V0 must produce audio before the command");
    wait_until(Duration::from_secs(20), "V0 gated request", || {
        gate.requested() > 0
    })
    .await
    .expect("V0 must reach the gate before the command");
    audio
        .abr_handle()
        .expect("HLS ABR")
        .set_mode(AbrMode::manual(1))
        .expect("quality target");
    let read = spawn(blocking_audio(audio, |audio| {
        let mut buf = [0.0; 8192];
        let mut total = 0;
        for _ in 0..consts::DECODE_READ_LIMIT {
            match audio.read(&mut buf).expect("HLS read") {
                ReadOutcome::Frames { count, .. } => total += count.get(),
                ReadOutcome::Pending { .. } => {}
                ReadOutcome::Eof { .. } => return (total, true),
            }
        }
        (total, false)
    }));
    let mut applied = false;
    wait_for_event(
        &mut events,
        "quality switch before EOF",
        |event| {
            if matches!(event, TestEvent::Hls(HlsEvent::SegmentReadStart { variant: 1, segment_index: 2, .. })) {
                gate.release();
            }
            applied |= matches!(event, TestEvent::Abr(AbrEvent::VariantApplied { from, to, reason }) if from.get() == 0 && to.get() == 1 && *reason == AbrReason::ManualOverride);
            applied
        },
        Duration::from_secs(20),
    ).await.expect("the quality switch must apply before EOF");
    gate.release();
    let (_audio, (tail, eof)) = read.await.expect("HLS read joins");
    let total = usize::try_from(warmup).expect("warmup count") + tail;
    assert!(
        eof && applied && total > 0,
        "one quality switch must complete before EOF"
    );
    total
}

fn bench_quality_switch(c: &mut Criterion) {
    setup_tracing();
    let rt = make_runtime();
    let (helper, server) = rt.block_on(async {
        let helper = TestServerHelper::new().await;
        let (init, pcm) = hls_saw_6();
        let server = helper
            .create_hls(
                HlsFixtureBuilder::new()
                    .variant_count(2)
                    .segments_per_variant(6)
                    .segment_size(200_000)
                    .segment_duration_secs(50_000.0 / 44_100.0)
                    .custom_data_per_variant(vec![pcm.into(); 2])
                    .init_data_per_variant(vec![init.into(); 2])
                    .codecs("wav".to_owned())
                    .variant_bandwidths(vec![5_000_000, 1_000_000]),
            )
            .await
            .expect("quality-switch fixture");
        (helper, server)
    });
    let mut group = c.benchmark_group("audit_quality_switch");
    group.sampling_mode(SamplingMode::Flat);
    group.sample_size(20);
    group.warm_up_time(Duration::from_secs(1));
    group.measurement_time(Duration::from_secs(4));
    group.bench_function("manual_hls_join", |b| {
        b.iter(|| std::hint::black_box(rt.block_on(quality_switch(&helper, &server))));
    });
    group.finish();
}

fn bench_warp_transition(c: &mut Criterion) {
    let pools = pools();
    let pcm = make_pcm(65_536);
    let spec = make_chunk(&pools, &pcm[..2]).spec();
    let mut group = c.benchmark_group("audit_warp_transition");
    group.sampling_mode(SamplingMode::Flat);
    group.sample_size(20);
    group.warm_up_time(Duration::from_secs(1));
    group.measurement_time(Duration::from_secs(4));
    group.bench_function("mapped_and_replacement", |b| {
        b.iter_batched(
            || {
                Warp::new(
                    (),
                    &WarpConfig::builder()
                        .speed(0.5)
                        .controls(WarpControls::builder().pitch(Pitch::HELD).build())
                        .backend(StretchKind::Signalsmith)
                        .build(),
                )
                .renderer(spec, pools.clone())
            },
            |mut renderer| {
                let mut source = 0;
                let mut produced = 0;
                for block in 0..12 {
                    if block == 4 {
                        renderer.apply(WarpControlsChange::Pitch(Pitch::default()));
                    }
                    if block == 8 {
                        renderer.apply(WarpControlsChange::Pitch(Pitch::HELD));
                    }
                    renderer.prepare(spec);
                    renderer
                        .prepare_engine_latency(spec)
                        .expect("transition service");
                    let meta = AudioChunkInfo {
                        spec,
                        frame_offset: source,
                        ..AudioChunkInfo::default()
                    };
                    let frames = renderer
                        .prepare_source_window(meta, 65_536, 256)
                        .expect("mapped window")
                        .get();
                    let mut input = make_chunk(&pools, &pcm[..frames * consts::CHANNELS]);
                    input.meta = AudioChunkInfo {
                        frames: u32::try_from(frames).expect("window size"),
                        ..meta
                    };
                    let output = renderer
                        .render_quantum(input)
                        .continue_value()
                        .expect("prepared quantum")
                        .expect("mapped output");
                    produced += output.frames();
                    source += u64::try_from(frames).expect("source advance");
                    std::hint::black_box(output);
                }
                drop(renderer);
                let mut replacement = Warp::new(
                    (),
                    &WarpConfig::builder()
                        .speed(0.5)
                        .controls(WarpControls::builder().pitch(Pitch::HELD).build())
                        .backend(StretchKind::Signalsmith)
                        .build(),
                )
                .renderer(spec, pools.clone());
                let resumed = render_windows(&mut replacement, &pools, spec, &pcm[..16_384]);
                replacement.prepare(spec);
                replacement.apply(WarpControlsChange::Pitch(Pitch::default()));
                replacement
                    .set_speed(SpeedCurve::Constant(1.0), 1)
                    .expect("unity replacement rate");
                replacement
                    .prepare_engine_latency(spec)
                    .expect("replacement service");
                let meta = AudioChunkInfo {
                    spec,
                    frame_offset: resumed,
                    ..AudioChunkInfo::default()
                };
                let frames = replacement
                    .prepare_source_window(meta, 128, 128)
                    .expect("replacement window")
                    .get();
                let start = usize::try_from(resumed).expect("source frame fits usize");
                let mut input = make_chunk(
                    &pools,
                    &pcm[start * consts::CHANNELS..(start + frames) * consts::CHANNELS],
                );
                input.meta = AudioChunkInfo {
                    frames: u32::try_from(frames).expect("window size"),
                    ..meta
                };
                let output = replacement
                    .render_quantum(input)
                    .continue_value()
                    .expect("replacement input")
                    .expect("replacement output");
                std::hint::black_box((produced, output));
            },
            BatchSize::SmallInput,
        );
    });
    group.finish();
}

fn bench_limiter_detector(c: &mut Criterion) {
    let mut group = c.benchmark_group("limiter_detector");
    group.sample_size(20);
    group.warm_up_time(Duration::from_secs(1));
    group.measurement_time(Duration::from_secs(3));
    let pools = pools();
    for (frames, tail) in [
        (1, 0),
        (7, 0),
        (128, 0),
        (255, 0),
        (256, 0),
        (257, 0),
        (257, 7),
        (600, 0),
    ] {
        for (label, amplitude) in [("quiet", 0.125), ("overloaded", 2.0)] {
            let input: [Vec<f32>; 2] = std::array::from_fn(|channel| {
                [1.0, -0.5, 0.75, -1.0, 0.25, -0.75, 0.5]
                    .into_iter()
                    .cycle()
                    .skip(channel)
                    .take(frames + channel * tail)
                    .map(|sample| sample * amplitude)
                    .collect()
            });
            let primed = || {
                let rate = NonZeroU32::new(48_000).expect("bench rate");
                let mut limiter = PeakLimiter::new(
                    rate,
                    rate,
                    NonZeroUsize::new(2).expect("stereo"),
                    LimiterConfig::default(),
                    &pools,
                )
                .expect("stereo detector");
                let [mut left, mut right] = input.clone();
                limiter.process_planar(&mut [&mut left, &mut right]);
                (limiter, [left, right])
            };
            let (_, [left, right]) = primed();
            let reduced = [&left, &right]
                .into_iter()
                .zip(&input)
                .any(|(output, input)| {
                    output
                        .iter()
                        .zip(input)
                        .take(frames)
                        .any(|(output, input)| output.abs() < input.abs())
                });
            assert_eq!(
                reduced,
                label == "overloaded",
                "bench must exercise its named path"
            );
            assert!(left.iter().chain(&right).any(|sample| sample.abs() > 0.0));
            group.throughput(Throughput::Elements(
                u64::try_from(frames * 2).expect("bench count"),
            ));
            let shape = if tail == 0 {
                frames.to_string()
            } else {
                format!("{frames}+{tail}")
            };
            group.bench_function(
                BenchmarkId::new(
                    "process",
                    format!("{label}_{}", shape.replace('+', "_tail_")),
                ),
                |b| {
                    b.iter_batched_ref(
                        || (primed().0, input.clone()),
                        |(limiter, [left, right])| {
                            limiter.process_planar(&mut [
                                std::hint::black_box(left.as_mut_slice()),
                                std::hint::black_box(right.as_mut_slice()),
                            ]);
                            std::hint::black_box((left.as_slice(), right.as_slice()));
                        },
                        BatchSize::SmallInput,
                    );
                },
            );
        }
    }
    group.finish();
}

fn sampler_fixture(
    speed: f32,
    pcm: &[f32],
    output_frames: usize,
    terminal: bool,
) -> (WarpRenderer<TestPools>, Option<AudioChunk>) {
    let pools = pools();
    let spec = AudioSpec::new(
        2,
        NonZeroU32::new(consts::SAMPLE_RATE).expect("sample rate"),
    );
    let config = WarpConfig::builder()
        .backend(StretchKind::Signalsmith)
        .speed(speed)
        .render_quantum_frames(NonZeroUsize::new(output_frames).expect("output quantum"))
        .build();
    let mut renderer = Warp::new((), &config).renderer(spec, pools.clone());
    renderer
        .prepare_engine_latency(spec)
        .expect("prepared renderer");
    let mut frames = renderer
        .prepare_source_window(
            AudioChunkInfo {
                spec,
                ..AudioChunkInfo::default()
            },
            pcm.len() / 2,
            output_frames,
        )
        .expect("mapped sampler input")
        .get();
    if terminal {
        frames = renderer
            .prepare_terminal_quantum(17)
            .expect("bounded terminal source")
            .get();
    }
    let mut samples = pools
        .get_with_len::<f32>(frames * 2)
        .expect("prepared input");
    samples.copy_from_slice(&pcm[..frames * 2]);
    let chunk = AudioChunk::new(
        AudioChunkInfo {
            spec,
            frames: u32::try_from(frames).expect("input frames"),
            end_of_track: terminal,
            ..AudioChunkInfo::default()
        },
        samples,
    );
    (renderer, Some(chunk))
}

fn bench_source_window(c: &mut Criterion) {
    let pcm = make_pcm(consts::STRETCH_FRAMES);
    let mut group = c.benchmark_group("audit_source_window");
    group.sample_size(20);
    group.measurement_time(Duration::from_secs(4));
    for (label, speed) in [("fractional", 0.75), ("downsampled", 1.5)] {
        for (shape, frames, terminal) in [
            ("short", 7, false),
            ("chunk", 127, false),
            ("tail", 127, true),
        ] {
            let expected_frames = if terminal {
                (17.0_f32 / speed).ceil().to_usize().expect("tail frames")
            } else {
                frames
            };
            group.throughput(frame_throughput(expected_frames));
            let (mut renderer, mut chunk) = sampler_fixture(speed, &pcm, frames, terminal);
            let output = renderer
                .render_quantum(chunk.take().expect("input"))
                .continue_value()
                .expect("rendered input")
                .expect("sampler output");
            assert_eq!(output.frames(), expected_frames);
            let span = output.meta.source_span.expect("exact sampler mapping");
            let (numerator, denominator) = span.source_ratio_at(1).expect("fractional frame");
            assert_ne!(numerator % denominator, 0);
            assert!(output.samples.iter().any(|value| *value != 0.0));
            group.bench_function(
                BenchmarkId::new("render", format!("{label}_{shape}")),
                |b| {
                    b.iter_batched_ref(
                        || sampler_fixture(speed, &pcm, frames, terminal),
                        |(renderer, chunk)| {
                            std::hint::black_box(renderer.render_quantum(std::hint::black_box(
                                chunk.take().expect("prepared input"),
                            )))
                        },
                        BatchSize::PerIteration,
                    );
                },
            );
        }
    }
    group.finish();
}
fn criterion_benchmarks(c: &mut Criterion) {
    bench_quality_switch(c);
    bench_warp_transition(c);
    bench_gapless_trim(c);
    bench_analysis_worker(c);
    bench_stretch_prepare(c);
    bench_stretch_backends(c);
    bench_stretch_process(c);
    bench_limiter_detector(c);
    bench_source_window(c);
}

include!("support/perf_audit.rs");

metabench::main!(
    criterion = criterion_benchmarks,
    benchmarks = [
        AUDIT_STRETCH_PREPARE,
        AUDIT_STRETCH_PRIME,
        AUDIT_STRETCH_STEADY,
        AUDIT_STRETCH_CONTROL,
        AUDIT_STRETCH_PROCESS,
        AUDIT_LIMITER,
        AUDIT_SOURCE_WINDOW,
        AUDIT_GAPLESS,
        AUDIT_ANALYSIS,
        AUDIT_CHECKPOINT,
        AUDIT_QUALITY,
        AUDIT_WARP,
    ],
    allocator = BenchAllocator,
);
