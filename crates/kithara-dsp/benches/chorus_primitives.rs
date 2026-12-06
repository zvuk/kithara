#![forbid(unsafe_code)]

use std::num::NonZeroUsize;

use criterion::{BenchmarkId, Criterion, Throughput};
use kithara_dsp::delay::DelayLine;
use kithara_test_utils::bufpool::pools;

const CAPACITY: usize = 4096;

fn sample_delays(frames: usize) -> Vec<f64> {
    let total = f64::from(u32::try_from(frames).expect("small frame count"));
    (0..frames)
        .map(|i| {
            let idx = f64::from(u32::try_from(i).expect("small frame index"));
            576.0 + 192.0 * (0.5 + 0.5 * (std::f64::consts::TAU * idx / total).sin())
        })
        .collect()
}

fn sample_phases(frames: usize) -> Vec<f64> {
    let total = f64::from(u32::try_from(frames).expect("small frame count"));
    (0..frames)
        .map(|i| std::f64::consts::TAU * f64::from(u32::try_from(i).expect("small")) / total)
        .collect()
}

fn prepared_line() -> DelayLine {
    let mut line = DelayLine::new(
        NonZeroUsize::MIN,
        NonZeroUsize::new(CAPACITY).expect("capacity"),
        &pools(),
    )
    .expect("line");
    let history = vec![0.0_f32; CAPACITY];
    line.write(&[history.as_slice()], 0..CAPACITY)
        .expect("fill history");
    line
}

fn criterion_benchmarks(c: &mut Criterion) {
    routed_delay_read_modulated(c);
    routed_sine_f64(c);
    chorus_blocks(c);
}

fn routed_delay_read_modulated(c: &mut Criterion) {
    let mut group = c.benchmark_group("routes/delay_read_modulated");
    for frames in [128_usize, 512] {
        group.throughput(Throughput::Elements(
            u64::try_from(frames).expect("bench frames"),
        ));
        let plane = vec![0.0_f32; CAPACITY];
        let delays = sample_delays(frames);
        let mut output = vec![0.0_f32; frames];
        for (name, kernel) in kithara_dsp::routes::delay_read_modulated::routes() {
            group.bench_function(
                BenchmarkId::new("delay_read_modulated", format!("{name}_size_{frames}")),
                |b| {
                    b.iter(|| {
                        kernel(
                            std::hint::black_box(&plane),
                            std::hint::black_box(2048),
                            std::hint::black_box(&delays),
                            std::hint::black_box(&mut output),
                        )
                    });
                },
            );
        }
    }
    group.finish();
}

fn routed_sine_f64(c: &mut Criterion) {
    let mut group = c.benchmark_group("routes/sine_f64");
    for frames in [128_usize, 512] {
        group.throughput(Throughput::Elements(
            u64::try_from(frames).expect("bench frames"),
        ));
        let phases = sample_phases(frames);
        let mut output = vec![0.0_f64; frames];
        for (name, kernel) in kithara_dsp::routes::sine_f64::routes() {
            group.bench_function(
                BenchmarkId::new("sine_f64", format!("{name}_size_{frames}")),
                |b| {
                    b.iter(|| {
                        kernel(
                            std::hint::black_box(&phases),
                            std::hint::black_box(&mut output),
                        )
                    });
                },
            );
        }
    }
    group.finish();
}

fn chorus_blocks(c: &mut Criterion) {
    let mut group = c.benchmark_group("chorus_blocks");
    for frames in [128_usize, 512] {
        let line = prepared_line();
        let delays = sample_delays(frames);
        let mut output = vec![0.0_f32; frames];
        group.bench_function(
            BenchmarkId::new("delay_read_modulated", format!("size_{frames}")),
            |b| {
                b.iter(|| {
                    line.read_modulated(0, &delays, std::hint::black_box(&mut output))
                        .expect("read modulated");
                    std::hint::black_box(&output);
                });
            },
        );
        let phases = sample_phases(frames);
        let mut sines = vec![0.0_f64; frames];
        group.bench_function(
            BenchmarkId::new("sine_f64", format!("size_{frames}")),
            |b| {
                b.iter(|| {
                    kithara_dsp::sine_f64(
                        std::hint::black_box(&phases),
                        std::hint::black_box(&mut sines),
                    );
                    std::hint::black_box(&sines);
                });
            },
        );
    }
    group.finish();
}

struct ReadModulatedPrepared {
    plane: Vec<f32>,
    delays: Vec<f64>,
    cursor: usize,
    output: Vec<f32>,
    route: usize,
}

fn read_prepare(index: usize) -> ReadModulatedPrepared {
    let frames = [128_usize, 512][index % 2];
    ReadModulatedPrepared {
        plane: vec![0.0_f32; CAPACITY],
        delays: sample_delays(frames),
        cursor: 2048,
        output: vec![0.0_f32; frames],
        route: index / 2,
    }
}

#[metabench::benchmark(
    DELAY_READ_MODULATED,
    "routes/delay_read_modulated",
    "read",
    gungraun_setup = read_prepare
)]
#[bench::simd_size_128(0_usize)]
#[bench::simd_size_512(1_usize)]
#[bench::scalar_size_128(2_usize)]
#[bench::scalar_size_512(3_usize)]
#[bench::entry_size_128(4_usize)]
#[bench::entry_size_512(5_usize)]
pub(crate) fn native_read_modulated(mut prepared: ReadModulatedPrepared) -> ReadModulatedPrepared {
    let kernel = kithara_dsp::routes::delay_read_modulated::routes()
        .nth(prepared.route)
        .expect("declared delay_read_modulated route")
        .1;
    kernel(
        std::hint::black_box(&prepared.plane),
        std::hint::black_box(prepared.cursor),
        std::hint::black_box(&prepared.delays),
        std::hint::black_box(&mut prepared.output),
    );
    prepared
}

struct SinePrepared {
    phases: Vec<f64>,
    output: Vec<f64>,
}

fn sine_prepare(frames: usize) -> SinePrepared {
    SinePrepared {
        phases: sample_phases(frames),
        output: vec![0.0_f64; frames],
    }
}

#[metabench::benchmark(
    CHORUS_SINE_F64,
    "chorus_blocks",
    "sine_f64",
    gungraun_setup = sine_prepare
)]
#[bench::size_128(128_usize)]
#[bench::size_512(512_usize)]
pub(crate) fn native_chorus_sine_f64(mut prepared: SinePrepared) -> SinePrepared {
    kithara_dsp::sine_f64(
        std::hint::black_box(&prepared.phases),
        std::hint::black_box(&mut prepared.output),
    );
    prepared
}

struct BlockPrepared {
    line: DelayLine,
    delays: Vec<f64>,
    output: Vec<f32>,
}

fn block_prepare(frames: usize) -> BlockPrepared {
    BlockPrepared {
        line: prepared_line(),
        delays: sample_delays(frames),
        output: vec![0.0_f32; frames],
    }
}

#[metabench::benchmark(
    CHORUS_DELAY_READ_MODULATED,
    "chorus_blocks",
    "delay_read_modulated",
    gungraun_setup = block_prepare
)]
#[bench::size_128(128_usize)]
#[bench::size_512(512_usize)]
pub(crate) fn native_chorus_delay_read_modulated(mut prepared: BlockPrepared) -> BlockPrepared {
    prepared
        .line
        .read_modulated(
            0,
            &prepared.delays,
            std::hint::black_box(&mut prepared.output),
        )
        .expect("read modulated");
    prepared
}

metabench::main!(
    criterion = criterion_benchmarks,
    benchmarks = [
        DELAY_READ_MODULATED,
        CHORUS_SINE_F64,
        CHORUS_DELAY_READ_MODULATED,
    ],
    allocator = std::alloc::System,
);
