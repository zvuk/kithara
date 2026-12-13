#![forbid(unsafe_code)]

use std::num::NonZeroU32;

use criterion::{BatchSize, BenchmarkId, Criterion, Throughput};
use kithara_dsp::{filter::AllPassCascade, routes::allpass_cascade_pair};

const RATE: u32 = 48_000;
const FEEDBACK: f64 = 0.5;

struct Prepared {
    cascade: AllPassCascade<2, 6>,
    left: Vec<f32>,
    right: Vec<f32>,
    cutoffs: [Vec<f64>; 2],
    route: usize,
}

fn sweep(frames: usize, offset: f64) -> Vec<f64> {
    let total = f64::from(u32::try_from(frames).expect("small frame count"));
    (0..frames)
        .map(|i| {
            let turn = f64::from(u32::try_from(i).expect("small frame index")) / total + offset;
            1_000.0 * (2.0 * (std::f64::consts::TAU * turn).sin()).exp2()
        })
        .collect()
}

fn prepare(index: usize) -> Prepared {
    let frames = [128_usize, 512][index % 2];
    let signal: Vec<f32> = [0.25, -0.125, 0.375, -0.5, 0.0625, 0.75, -0.25]
        .into_iter()
        .cycle()
        .take(frames)
        .collect();
    Prepared {
        cascade: AllPassCascade::new(),
        left: signal.clone(),
        right: signal,
        cutoffs: [sweep(frames, 0.0), sweep(frames, 0.25)],
        route: index / 2,
    }
}

fn run(prepared: &mut Prepared, kernel: allpass_cascade_pair::Kernel) {
    let frames = prepared.left.len();
    let [left, right] = &prepared.cutoffs;
    kernel(
        &mut prepared.cascade,
        &mut [
            std::hint::black_box(prepared.left.as_mut_slice()),
            std::hint::black_box(prepared.right.as_mut_slice()),
        ],
        0..frames,
        [left, right],
        (NonZeroU32::new(RATE).expect("bench rate"), FEEDBACK),
    )
    .expect("bench shape");
}

fn criterion_benchmarks(c: &mut Criterion) {
    let mut group = c.benchmark_group("routes/allpass_cascade_pair");
    for (size, frames) in [128_usize, 512].into_iter().enumerate() {
        group.throughput(Throughput::Elements(
            u64::try_from(frames).expect("bench frames"),
        ));
        for (route, (name, kernel)) in allpass_cascade_pair::routes().enumerate() {
            // The kernel filters in place: each measured run gets fresh input
            // prepared outside the timing, never the previous run's output.
            group.bench_function(
                BenchmarkId::new("allpass_cascade_pair", format!("{name}_size_{frames}")),
                |b| {
                    b.iter_batched_ref(
                        || prepare(route * 2 + size),
                        |prepared| run(prepared, kernel),
                        BatchSize::SmallInput,
                    );
                },
            );
        }
    }
    group.finish();
}

#[metabench::benchmark(
    ALLPASS_CASCADE_PAIR,
    "routes/allpass_cascade_pair",
    "allpass_cascade_pair",
    gungraun_setup = prepare
)]
#[bench::simd_size_128(0_usize)]
#[bench::simd_size_512(1_usize)]
#[bench::scalar_size_128(2_usize)]
#[bench::scalar_size_512(3_usize)]
#[bench::entry_size_128(4_usize)]
#[bench::entry_size_512(5_usize)]
pub(crate) fn native_allpass_cascade_pair(mut prepared: Prepared) -> Prepared {
    let kernel = allpass_cascade_pair::routes()
        .nth(prepared.route)
        .expect("declared allpass_cascade_pair route")
        .1;
    run(&mut prepared, kernel);
    prepared
}

metabench::main!(
    criterion = criterion_benchmarks,
    benchmarks = [ALLPASS_CASCADE_PAIR],
    allocator = std::alloc::System,
);
