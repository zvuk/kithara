#![forbid(unsafe_code)]

use criterion::{BatchSize, BenchmarkGroup, Criterion, Throughput, measurement::WallTime};
use kithara::{
    assets::{AssetStore, StorageBackend},
    audio::{
        Audio, AudioCacheExt, AudioConfig, AudioEvent, AudioReader, CachedAudioReader, ReadOutcome,
        SeekLifecycleStage, SeekOutcome, TrackScope,
    },
    events::{EventReceiver, TryRecvError},
    file::{File, FileConfig, FileSrc},
    platform::{
        CancelScope,
        sync::Arc,
        time::{Duration, Instant},
        tokio::runtime::{Builder, Runtime},
    },
    stream::{Stream, mock::NoopWorkerWake},
};
use kithara_audio_cache::{AudioCache, AudioCacheConfig};
use kithara_integration_tests::bufpool_ext::{TestPools, pools};
use kithara_test_fixtures::assets;

mod consts {
    pub(super) const GROUP: &str = "materialized_audio";
    pub(super) const CHANNELS: usize = 2;
    pub(super) const PAGE_FRAMES: usize = 1_024;
    pub(super) const WINDOW_PAGES: usize = 2;
    pub(super) const WINDOW_FRAMES: usize = PAGE_FRAMES * WINDOW_PAGES;
    pub(super) const CACHE_BYTES: usize = 8 * 1_024 * 1_024;
    pub(super) const IDLE_LIMIT: usize = 4_096;
    pub(super) const WRITE_THROUGH_OVERHEAD_BUDGET_PERCENT: f64 = 25.0;
}

type Bare = Audio<Stream<File<TestPools>>>;
type Cached = CachedAudioReader<Bare, TestPools>;

struct SeekTrace {
    request: bool,
    applied: bool,
    decode_started: bool,
    committed: bool,
}

fn runtime() -> Runtime {
    Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("bench runtime")
}

async fn prepared_bare() -> Bare {
    let pools = pools();
    let path = assets::audio_wav_frames_44100()
        .path()
        .expect("native WAV fixture");
    let stream = FileConfig::for_src(FileSrc::Local(path))
        .store(
            AssetStore::builder(pools.clone())
                .backend(StorageBackend::Memory)
                .build(),
        )
        .build();
    let config = AudioConfig::<File<TestPools>>::for_stream(stream).build();
    Audio::prepare(config, Arc::new(NoopWorkerWake), pools)
        .await
        .expect("prepare decoded source")
}

fn planes_for(audio: &Bare) -> Vec<Vec<f32>> {
    let channels = usize::from(audio.spec().channels());
    assert_eq!(channels, consts::CHANNELS, "fixture is stereo");
    vec![vec![0.0_f32; consts::WINDOW_FRAMES]; channels]
}

fn channel_targets(planes: &mut [Vec<f32>], start: usize) -> [&mut [f32]; consts::CHANNELS] {
    assert_eq!(planes.len(), consts::CHANNELS, "fixture is stereo");
    let (left, right) = planes.split_at_mut(1);
    [&mut left[0][start..], &mut right[0][start..]]
}

fn drain_planar<R: AudioReader>(reader: &mut R, planes: &mut [Vec<f32>]) -> usize {
    let mut total = 0;
    let mut idle = 0;
    while total < consts::WINDOW_FRAMES {
        let mut targets = channel_targets(planes, total);
        match reader.read_planar(&mut targets) {
            Ok(ReadOutcome::Frames { count, .. }) => {
                total += count.get();
                idle = 0;
            }
            Ok(ReadOutcome::Pending { .. }) => {
                idle += 1;
                assert!(idle < consts::IDLE_LIMIT, "decoder made no progress");
            }
            Ok(ReadOutcome::Eof { .. }) => break,
            Err(error) => panic!("planar read failed: {error}"),
        }
    }
    total
}

fn issue_seek<R: AudioReader>(reader: &mut R, target: Duration) -> SeekOutcome {
    match reader.seek(target).expect("seek") {
        outcome @ (SeekOutcome::Landed { .. } | SeekOutcome::Pending { .. }) => outcome,
        SeekOutcome::PastEof { .. } => panic!("seek past eof"),
    }
}

fn reverse_planes(planes: &mut [Vec<f32>]) {
    for plane in planes {
        plane.reverse();
    }
}

fn wrap_cached(audio: Bare, scope: &CancelScope) -> Cached {
    let cache = AudioCache::try_new::<f32>(
        AudioCacheConfig::new(consts::CACHE_BYTES, consts::PAGE_FRAMES),
        pools(),
        &scope.token(),
    )
    .expect("cache budget");
    cache
        .wrap_reader(audio, TrackScope::new(1))
        .expect("wrapped reader")
}

fn record_seek_event(trace: &mut SeekTrace, event: &AudioEvent) {
    match event {
        AudioEvent::SeekLifecycle {
            stage: SeekLifecycleStage::SeekRequest,
            ..
        } => trace.request = true,
        AudioEvent::SeekLifecycle {
            stage: SeekLifecycleStage::SeekApplied,
            ..
        } => trace.applied = true,
        AudioEvent::SeekLifecycle {
            stage: SeekLifecycleStage::DecodeStarted,
            ..
        } => trace.decode_started = true,
        AudioEvent::SeekLifecycle {
            stage: SeekLifecycleStage::OutputCommitted,
            ..
        } => trace.committed = true,
        _ => {}
    }
}

fn drain_seek_trace(events: &mut EventReceiver<AudioEvent>) -> SeekTrace {
    let mut trace = SeekTrace {
        request: false,
        applied: false,
        decode_started: false,
        committed: false,
    };
    loop {
        match events.try_recv() {
            Ok(envelope) => record_seek_event(&mut trace, &envelope.event),
            Err(TryRecvError::Empty) => break,
            Err(error) => panic!("seek event drain failed: {error:?}"),
        }
    }
    trace
}

fn assert_resident_window(reader: &Cached) {
    for page in 0..consts::WINDOW_PAGES {
        assert!(
            reader.cache().contains_page(reader.key(), page),
            "cached window page is resident"
        );
    }
}

fn read_pinned_window(reader: &mut Cached, planes: &mut [Vec<f32>]) {
    let pinned = reader
        .pin_window(0..consts::WINDOW_PAGES)
        .expect("pinned window");
    assert!(pinned.view(0).is_some());
    for (channel, plane) in planes.iter_mut().enumerate() {
        let outcome = pinned
            .reader()
            .read_rt(channel, 0, plane)
            .expect("cached window read");
        assert_eq!(outcome.frames, consts::WINDOW_FRAMES);
        assert!(outcome.miss.is_none());
    }
}

struct BareWork {
    runtime: Runtime,
    audio: Bare,
    planes: Vec<Vec<f32>>,
}

impl BareWork {
    fn run(&mut self) {
        assert_eq!(
            drain_planar(&mut self.audio, &mut self.planes),
            consts::WINDOW_FRAMES,
            "bare decode fills the window"
        );
        std::hint::black_box(&self.planes);
    }
}

#[metabench::benchmark(
    MATERIALIZED_AUDIO,
    "materialized_audio",
    "bare_decode",
    gungraun_setup = prepare_bare_work,
    gungraun_teardown = release_bare_work
)]
#[bench::wav_44100(0_usize)]
fn bare_decode_case(mut work: BareWork) -> BareWork {
    work.run();
    work
}

fn prepare_bare_work(_: usize) -> BareWork {
    let runtime = runtime();
    let audio = runtime.block_on(prepared_bare());
    let planes = planes_for(&audio);
    BareWork {
        runtime,
        audio,
        planes,
    }
}

fn release_bare_work(work: BareWork) {
    let BareWork {
        runtime,
        audio,
        planes,
    } = work;
    drop(runtime);
    drop(audio);
    drop(planes);
}

fn register_decode(group: &mut BenchmarkGroup<'_, WallTime>, runtime: &Runtime) {
    group.bench_function("bare_decode", |b| {
        b.iter_custom(|iters| {
            let mut elapsed = Duration::ZERO;
            for _ in 0..iters {
                let mut audio = runtime.block_on(prepared_bare());
                let mut planes = planes_for(&audio);
                let started = Instant::now();
                let frames = drain_planar(&mut audio, &mut planes);
                elapsed += started.elapsed();
                assert_eq!(
                    frames,
                    consts::WINDOW_FRAMES,
                    "bare decode fills the window"
                );
                std::hint::black_box(&planes);
            }
            elapsed
        });
    });

    group.bench_function("cached_publish", |b| {
        b.iter_custom(|iters| {
            let mut elapsed = Duration::ZERO;
            for _ in 0..iters {
                let audio = runtime.block_on(prepared_bare());
                let mut planes = planes_for(&audio);
                let scope = CancelScope::new(None);
                let mut reader = wrap_cached(audio, &scope);
                let started = Instant::now();
                let frames = drain_planar(&mut reader, &mut planes);
                elapsed += started.elapsed();
                assert_eq!(
                    frames,
                    consts::WINDOW_FRAMES,
                    "cached publish fills the window"
                );
                assert_resident_window(&reader);
                std::hint::black_box(&planes);
            }
            elapsed
        });
    });

    group.bench_function("cached_window_read", |b| {
        b.iter_batched_ref(
            || {
                let audio = runtime.block_on(prepared_bare());
                let mut warm = planes_for(&audio);
                let scope = CancelScope::new(None);
                let mut reader = wrap_cached(audio, &scope);
                assert_eq!(drain_planar(&mut reader, &mut warm), consts::WINDOW_FRAMES);
                let pinned = reader
                    .pin_window(0..consts::WINDOW_PAGES)
                    .expect("pinned window");
                let out = vec![vec![0.0_f32; consts::WINDOW_FRAMES]; warm.len()];
                (pinned, out)
            },
            |(pinned, out)| {
                for (channel, plane) in out.iter_mut().enumerate() {
                    let outcome = pinned
                        .reader()
                        .read_rt(channel, 0, plane)
                        .expect("cached window read");
                    assert_eq!(
                        outcome.frames,
                        consts::WINDOW_FRAMES,
                        "pinned read fills the window"
                    );
                    assert!(outcome.miss.is_none(), "pinned read stays miss-free");
                    std::hint::black_box(outcome);
                }
                std::hint::black_box(out);
            },
            BatchSize::PerIteration,
        );
    });
}

fn register_reverse(group: &mut BenchmarkGroup<'_, WallTime>, runtime: &Runtime) {
    group.bench_function("bare_reverse_redecode", |b| {
        b.iter_batched_ref(
            || {
                let mut audio = runtime.block_on(prepared_bare());
                let mut warm = planes_for(&audio);
                assert_eq!(drain_planar(&mut audio, &mut warm), consts::WINDOW_FRAMES);
                let planes = planes_for(&audio);
                (audio, planes)
            },
            |(audio, planes)| {
                issue_seek(audio, Duration::ZERO);
                assert_eq!(
                    drain_planar(audio, planes),
                    consts::WINDOW_FRAMES,
                    "bare reverse fills the window"
                );
                reverse_planes(planes);
                std::hint::black_box(planes);
            },
            BatchSize::PerIteration,
        );
    });

    group.bench_function("cached_reverse_window", |b| {
        b.iter_batched_ref(
            || {
                let audio = runtime.block_on(prepared_bare());
                let mut warm = planes_for(&audio);
                let scope = CancelScope::new(None);
                let mut reader = wrap_cached(audio, &scope);
                assert_eq!(drain_planar(&mut reader, &mut warm), consts::WINDOW_FRAMES);
                assert_resident_window(&reader);
                let planes = vec![vec![0.0_f32; consts::WINDOW_FRAMES]; warm.len()];
                (reader, planes)
            },
            |(reader, planes)| {
                {
                    let mut targets = channel_targets(planes, 0);
                    let frames = reader
                        .read_reverse_planar(consts::WINDOW_FRAMES, &mut targets)
                        .expect("cached reverse");
                    assert_eq!(
                        frames,
                        consts::WINDOW_FRAMES,
                        "cached reverse fills the window"
                    );
                }
                std::hint::black_box(planes);
            },
            BatchSize::PerIteration,
        );
    });
}

fn register_seek_back(group: &mut BenchmarkGroup<'_, WallTime>, runtime: &Runtime) {
    group.bench_function("bare_seek_back", |b| {
        b.iter_batched_ref(
            || {
                let mut audio = runtime.block_on(prepared_bare());
                let mut warm = planes_for(&audio);
                assert_eq!(drain_planar(&mut audio, &mut warm), consts::WINDOW_FRAMES);
                let planes = planes_for(&audio);
                (audio, planes)
            },
            |(audio, planes)| {
                issue_seek(audio, Duration::ZERO);
                assert_eq!(
                    drain_planar(audio, planes),
                    consts::WINDOW_FRAMES,
                    "bare seek-back fills the window"
                );
                std::hint::black_box(planes);
            },
            BatchSize::PerIteration,
        );
    });

    group.bench_function("cached_seek_back", |b| {
        b.iter_batched_ref(
            || {
                let audio = runtime.block_on(prepared_bare());
                let mut warm = planes_for(&audio);
                let scope = CancelScope::new(None);
                let mut reader = wrap_cached(audio, &scope);
                assert_eq!(drain_planar(&mut reader, &mut warm), consts::WINDOW_FRAMES);
                assert_resident_window(&reader);
                let planes = vec![vec![0.0_f32; consts::WINDOW_FRAMES]; warm.len()];
                (reader, planes)
            },
            |(reader, planes)| {
                match issue_seek(reader, Duration::ZERO) {
                    SeekOutcome::Landed { landed_at, .. } => {
                        assert_eq!(landed_at, Duration::ZERO, "cached seek-back lands at zero");
                    }
                    SeekOutcome::Pending { .. } | SeekOutcome::PastEof { .. } => {
                        panic!("cached seek-back missed the resident window");
                    }
                }
                assert_eq!(
                    drain_planar(reader, planes),
                    consts::WINDOW_FRAMES,
                    "cached seek-back fills the window"
                );
                std::hint::black_box(planes);
            },
            BatchSize::PerIteration,
        );
    });
}

fn warm_cached_window(runtime: &Runtime, scope: &CancelScope) -> (Cached, Vec<Vec<f32>>) {
    let audio = runtime.block_on(prepared_bare());
    let mut expected = planes_for(&audio);
    let mut reader = wrap_cached(audio, scope);
    assert_eq!(
        drain_planar(&mut reader, &mut expected),
        consts::WINDOW_FRAMES
    );
    assert_resident_window(&reader);
    let mut actual = vec![vec![0.0_f32; consts::WINDOW_FRAMES]; expected.len()];
    read_pinned_window(&mut reader, &mut actual);
    assert_eq!(actual, expected);
    (reader, expected)
}

fn warm_cached_seek_back(
    runtime: &Runtime,
    scope: &CancelScope,
    expected: &[Vec<f32>],
) -> (Cached, EventReceiver<AudioEvent>) {
    let audio = runtime.block_on(prepared_bare());
    let mut warm = planes_for(&audio);
    let mut events = audio.events::<AudioEvent>();
    let mut reader = wrap_cached(audio, scope);
    assert_eq!(drain_planar(&mut reader, &mut warm), consts::WINDOW_FRAMES);
    assert_eq!(warm, expected);
    assert_resident_window(&reader);
    let _ = drain_seek_trace(&mut events);
    (reader, events)
}

fn admit_bare(runtime: &Runtime, expected: &[Vec<f32>]) {
    let mut bare_audio = runtime.block_on(prepared_bare());
    let mut bare_reference = planes_for(&bare_audio);
    assert_eq!(
        drain_planar(&mut bare_audio, &mut bare_reference),
        consts::WINDOW_FRAMES
    );
    assert_eq!(bare_reference, expected);

    let mut bare_redecode = runtime.block_on(prepared_bare());
    let mut bare_warm = planes_for(&bare_redecode);
    assert_eq!(
        drain_planar(&mut bare_redecode, &mut bare_warm),
        consts::WINDOW_FRAMES
    );
    let mut seek_events = bare_redecode.events::<AudioEvent>();
    issue_seek(&mut bare_redecode, Duration::ZERO);
    let mut bare_seek_back = planes_for(&bare_redecode);
    assert_eq!(
        drain_planar(&mut bare_redecode, &mut bare_seek_back),
        consts::WINDOW_FRAMES
    );
    assert_eq!(bare_seek_back, bare_reference);
    let bare_trace = drain_seek_trace(&mut seek_events);
    assert!(bare_trace.request, "bare seek publishes SeekRequest");
    assert!(bare_trace.applied, "bare seek publishes SeekApplied");

    let mut bare_reverse_audio = runtime.block_on(prepared_bare());
    let mut reverse_warm = planes_for(&bare_reverse_audio);
    assert_eq!(
        drain_planar(&mut bare_reverse_audio, &mut reverse_warm),
        consts::WINDOW_FRAMES
    );
    issue_seek(&mut bare_reverse_audio, Duration::ZERO);
    let mut bare_reverse = planes_for(&bare_reverse_audio);
    assert_eq!(
        drain_planar(&mut bare_reverse_audio, &mut bare_reverse),
        consts::WINDOW_FRAMES
    );
    reverse_planes(&mut bare_reverse);
    let mut bare_reverse_expected = bare_reference.clone();
    reverse_planes(&mut bare_reverse_expected);
    assert_eq!(bare_reverse, bare_reverse_expected);
}

fn admit_reverse(reader: &mut Cached, expected: &[Vec<f32>]) {
    let mut reverse_expected = expected.to_vec();
    reverse_planes(&mut reverse_expected);
    let mut reverse_actual = vec![vec![0.0_f32; consts::WINDOW_FRAMES]; expected.len()];
    {
        let mut targets = channel_targets(&mut reverse_actual, 0);
        let frames = reader
            .read_reverse_planar(consts::WINDOW_FRAMES, &mut targets)
            .expect("cached reverse admission");
        assert_eq!(frames, consts::WINDOW_FRAMES);
    }
    assert_eq!(reverse_actual, reverse_expected);
}

fn admit_cached_seek_back(
    reader: &mut Cached,
    expected: &[Vec<f32>],
    events: &mut EventReceiver<AudioEvent>,
) {
    assert_resident_window(reader);
    match issue_seek(reader, Duration::ZERO) {
        SeekOutcome::Landed { landed_at, .. } => {
            assert_eq!(landed_at, Duration::ZERO);
        }
        SeekOutcome::Pending { .. } | SeekOutcome::PastEof { .. } => {
            panic!("cached seek missed the resident window");
        }
    }
    assert_resident_window(reader);
    let mut seek_back = vec![vec![0.0_f32; consts::WINDOW_FRAMES]; expected.len()];
    assert_eq!(drain_planar(reader, &mut seek_back), consts::WINDOW_FRAMES);
    assert_eq!(seek_back, expected);
    let mut replay = vec![vec![0.0_f32; consts::WINDOW_FRAMES]; expected.len()];
    read_pinned_window(reader, &mut replay);
    assert_eq!(replay, expected);
    let trace = drain_seek_trace(events);
    assert!(
        !trace.request,
        "cached seek-back stays off decoder SeekRequest"
    );
    assert!(
        !trace.applied,
        "cached seek-back stays off decoder SeekApplied"
    );
    assert!(
        !trace.decode_started,
        "cached seek-back stays off decoder DecodeStarted"
    );
    assert!(trace.committed, "cached replay publishes OutputCommitted");
}

fn admit(runtime: &Runtime) {
    let scope = CancelScope::new(None);
    let (mut reader, expected) = warm_cached_window(runtime, &scope);
    admit_bare(runtime, &expected);
    admit_reverse(&mut reader, &expected);
    let (mut seek_reader, mut seek_events) = warm_cached_seek_back(runtime, &scope, &expected);
    admit_cached_seek_back(&mut seek_reader, &expected, &mut seek_events);
}

fn criterion_benchmarks(c: &mut Criterion) {
    let mut group = c.benchmark_group(consts::GROUP);
    group.sample_size(20);
    group.warm_up_time(Duration::from_secs(1));
    group.measurement_time(Duration::from_secs(1));
    group.throughput(Throughput::Elements(
        u64::try_from(consts::WINDOW_FRAMES).expect("window frames"),
    ));

    let runtime = runtime();
    admit(&runtime);
    eprintln!(
        "materialized_audio write_through_overhead_budget_percent={} pair=bare_decode,cached_publish",
        consts::WRITE_THROUGH_OVERHEAD_BUDGET_PERCENT
    );
    register_decode(&mut group, &runtime);
    register_reverse(&mut group, &runtime);
    register_seek_back(&mut group, &runtime);
    group.finish();
}

metabench::main!(
    criterion = criterion_benchmarks,
    benchmarks = [MATERIALIZED_AUDIO],
    allocator = std::alloc::System,
);
