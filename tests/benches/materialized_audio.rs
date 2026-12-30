#![forbid(unsafe_code)]

use std::{hint::black_box, time::Duration};

use criterion::{BatchSize, Criterion, Throughput};
use kithara::{
    assets::{AssetStore, StorageBackend},
    audio::{Audio, AudioCacheExt, AudioConfig, AudioReader, ReadOutcome, SeekOutcome, TrackScope},
    file::{File, FileConfig, FileSrc},
    platform::{
        CancelScope,
        sync::Arc,
        tokio::runtime::{Builder, Runtime},
    },
    stream::{Stream, mock::NoopWorkerWake},
};
use kithara_audio_cache::{AudioCache, AudioCacheConfig};
use kithara_integration_tests::bufpool_ext::{TestPools, pools};
use kithara_test_fixtures::assets;

mod consts {
    pub(super) const GROUP: &str = "materialized_audio";
    pub(super) const PAGE_FRAMES: usize = 1_024;
    pub(super) const WINDOW_PAGES: usize = 2;
    pub(super) const WINDOW_FRAMES: usize = PAGE_FRAMES * WINDOW_PAGES;
    pub(super) const CACHE_BYTES: usize = 8 * 1_024 * 1_024;
    pub(super) const IDLE_LIMIT: usize = 4_096;
}

type Bare = Audio<Stream<File<TestPools>>>;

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
    vec![vec![0.0_f32; consts::WINDOW_FRAMES]; channels]
}

fn drain_planar<R: AudioReader>(reader: &mut R, planes: &mut [Vec<f32>]) -> usize {
    let mut total = 0;
    let mut idle = 0;
    while total < consts::WINDOW_FRAMES {
        let mut targets: Vec<&mut [f32]> =
            planes.iter_mut().map(|plane| &mut plane[total..]).collect();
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

fn settle_seek<R: AudioReader>(reader: &mut R, target: Duration) -> Duration {
    match reader.seek(target).expect("seek") {
        SeekOutcome::Landed { landed_at, .. } => landed_at,
        SeekOutcome::Pending { .. } => {
            let mut idle = 0;
            loop {
                reader.preload().expect("seek preparation");
                if reader.position() == target {
                    return reader.position();
                }
                idle += 1;
                assert!(idle < consts::IDLE_LIMIT, "seek made no progress");
            }
        }
        SeekOutcome::PastEof { .. } => panic!("seek past eof"),
    }
}

fn reverse_planes(planes: &mut [Vec<f32>]) {
    for plane in planes {
        plane.reverse();
    }
}

struct BareWork {
    runtime: Runtime,
}

impl BareWork {
    fn run(&self) -> usize {
        let mut audio = self.runtime.block_on(prepared_bare());
        let mut planes = planes_for(&audio);
        drain_planar(&mut audio, &mut planes)
    }
}

#[metabench::benchmark(
    MATERIALIZED_AUDIO,
    "materialized_audio",
    "bare_decode",
    gungraun_setup = prepare_bare_work
)]
#[bench::wav_44100(0_usize)]
fn bare_decode_case(work: BareWork) -> BareWork {
    black_box(work.run());
    work
}

fn prepare_bare_work(_: usize) -> BareWork {
    BareWork { runtime: runtime() }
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

    group.bench_function("bare_decode", |b| {
        b.iter_batched_ref(
            || {
                let audio = runtime.block_on(prepared_bare());
                let planes = planes_for(&audio);
                (audio, planes)
            },
            |(audio, planes)| drain_planar(audio, planes),
            BatchSize::PerIteration,
        );
    });

    group.bench_function("cached_publish", |b| {
        b.iter_batched_ref(
            || {
                let audio = runtime.block_on(prepared_bare());
                let planes = planes_for(&audio);
                let scope = CancelScope::new(None);
                let cache = AudioCache::try_new::<f32>(
                    AudioCacheConfig::new(consts::CACHE_BYTES, consts::PAGE_FRAMES),
                    pools(),
                    &scope.token(),
                )
                .expect("cache budget");
                let reader = cache
                    .wrap_reader(audio, TrackScope::new(1))
                    .expect("wrapped reader");
                (reader, planes)
            },
            |(reader, planes)| drain_planar(reader, planes),
            BatchSize::PerIteration,
        );
    });

    group.bench_function("cached_window_read", |b| {
        b.iter_batched_ref(
            || {
                let audio = runtime.block_on(prepared_bare());
                let mut warm = planes_for(&audio);
                let scope = CancelScope::new(None);
                let cache = AudioCache::try_new::<f32>(
                    AudioCacheConfig::new(consts::CACHE_BYTES, consts::PAGE_FRAMES),
                    pools(),
                    &scope.token(),
                )
                .expect("cache budget");
                let mut reader = cache
                    .wrap_reader(audio, TrackScope::new(1))
                    .expect("wrapped reader");
                assert_eq!(drain_planar(&mut reader, &mut warm), consts::WINDOW_FRAMES);
                let pinned = reader
                    .pin_window(0..consts::WINDOW_PAGES)
                    .expect("pinned window");
                let out = vec![vec![0.0_f32; consts::WINDOW_FRAMES]; warm.len()];
                (pinned, out)
            },
            |(pinned, out)| {
                for (channel, plane) in out.iter_mut().enumerate() {
                    black_box(
                        pinned
                            .reader()
                            .read_rt(channel, 0, plane)
                            .expect("cached window read"),
                    );
                }
                black_box(out);
            },
            BatchSize::PerIteration,
        );
    });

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
                assert_eq!(settle_seek(audio, Duration::ZERO), Duration::ZERO);
                let frames = drain_planar(audio, planes);
                reverse_planes(planes);
                black_box(frames)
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
                let cache = AudioCache::try_new::<f32>(
                    AudioCacheConfig::new(consts::CACHE_BYTES, consts::PAGE_FRAMES),
                    pools(),
                    &scope.token(),
                )
                .expect("cache budget");
                let mut reader = cache
                    .wrap_reader(audio, TrackScope::new(1))
                    .expect("wrapped reader");
                assert_eq!(drain_planar(&mut reader, &mut warm), consts::WINDOW_FRAMES);
                let planes = vec![vec![0.0_f32; consts::WINDOW_FRAMES]; warm.len()];
                (reader, planes)
            },
            |(reader, planes)| {
                let mut targets: Vec<&mut [f32]> =
                    planes.iter_mut().map(Vec::as_mut_slice).collect();
                let frames = reader
                    .read_reverse_planar(consts::WINDOW_FRAMES, &mut targets)
                    .expect("cached reverse");
                black_box(frames)
            },
            BatchSize::PerIteration,
        );
    });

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
                assert_eq!(settle_seek(audio, Duration::ZERO), Duration::ZERO);
                black_box(drain_planar(audio, planes))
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
                let cache = AudioCache::try_new::<f32>(
                    AudioCacheConfig::new(consts::CACHE_BYTES, consts::PAGE_FRAMES),
                    pools(),
                    &scope.token(),
                )
                .expect("cache budget");
                let mut reader = cache
                    .wrap_reader(audio, TrackScope::new(1))
                    .expect("wrapped reader");
                assert_eq!(drain_planar(&mut reader, &mut warm), consts::WINDOW_FRAMES);
                let planes = vec![vec![0.0_f32; consts::WINDOW_FRAMES]; warm.len()];
                (reader, planes)
            },
            |(reader, planes)| {
                assert_eq!(settle_seek(reader, Duration::ZERO), Duration::ZERO);
                black_box(drain_planar(reader, planes))
            },
            BatchSize::PerIteration,
        );
    });

    group.finish();

    let audio = runtime.block_on(prepared_bare());
    let mut expected = planes_for(&audio);
    let scope = CancelScope::new(None);
    let cache = AudioCache::try_new::<f32>(
        AudioCacheConfig::new(consts::CACHE_BYTES, consts::PAGE_FRAMES),
        pools(),
        &scope.token(),
    )
    .expect("cache budget");
    let mut reader = cache
        .wrap_reader(audio, TrackScope::new(1))
        .expect("wrapped reader");
    assert_eq!(
        drain_planar(&mut reader, &mut expected),
        consts::WINDOW_FRAMES
    );
    let pinned = reader
        .pin_window(0..consts::WINDOW_PAGES)
        .expect("pinned window");
    assert!(pinned.view(0).is_some());
    let mut actual = vec![vec![0.0_f32; consts::WINDOW_FRAMES]; expected.len()];
    for (channel, plane) in actual.iter_mut().enumerate() {
        let outcome = pinned
            .reader()
            .read_rt(channel, 0, plane)
            .expect("cached window read");
        assert_eq!(outcome.frames, consts::WINDOW_FRAMES);
        assert!(outcome.miss.is_none());
    }
    assert_eq!(actual, expected);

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
    assert_eq!(
        settle_seek(&mut bare_redecode, Duration::ZERO),
        Duration::ZERO
    );
    let mut bare_seek_back = planes_for(&bare_redecode);
    assert_eq!(
        drain_planar(&mut bare_redecode, &mut bare_seek_back),
        consts::WINDOW_FRAMES
    );
    assert_eq!(bare_seek_back, bare_reference);

    let mut bare_reverse_audio = runtime.block_on(prepared_bare());
    let mut reverse_warm = planes_for(&bare_reverse_audio);
    assert_eq!(
        drain_planar(&mut bare_reverse_audio, &mut reverse_warm),
        consts::WINDOW_FRAMES
    );
    assert_eq!(
        settle_seek(&mut bare_reverse_audio, Duration::ZERO),
        Duration::ZERO
    );
    let mut bare_reverse = planes_for(&bare_reverse_audio);
    assert_eq!(
        drain_planar(&mut bare_reverse_audio, &mut bare_reverse),
        consts::WINDOW_FRAMES
    );
    reverse_planes(&mut bare_reverse);
    let mut bare_reverse_expected = bare_reference.clone();
    reverse_planes(&mut bare_reverse_expected);
    assert_eq!(bare_reverse, bare_reverse_expected);

    let mut reverse_expected = expected.clone();
    reverse_planes(&mut reverse_expected);
    let mut reverse_actual = vec![vec![0.0_f32; consts::WINDOW_FRAMES]; expected.len()];
    {
        let mut targets: Vec<&mut [f32]> =
            reverse_actual.iter_mut().map(Vec::as_mut_slice).collect();
        let frames = reader
            .read_reverse_planar(consts::WINDOW_FRAMES, &mut targets)
            .expect("cached reverse admission");
        assert_eq!(frames, consts::WINDOW_FRAMES);
    }
    assert_eq!(reverse_actual, reverse_expected);

    assert_eq!(settle_seek(&mut reader, Duration::ZERO), Duration::ZERO);
    let mut seek_back = vec![vec![0.0_f32; consts::WINDOW_FRAMES]; expected.len()];
    assert_eq!(
        drain_planar(&mut reader, &mut seek_back),
        consts::WINDOW_FRAMES
    );
    assert_eq!(seek_back, expected);
}

metabench::main!(
    criterion = criterion_benchmarks,
    benchmarks = [MATERIALIZED_AUDIO],
    allocator = std::alloc::System,
);
