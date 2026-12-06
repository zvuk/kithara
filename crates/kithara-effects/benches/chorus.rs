#![forbid(unsafe_code)]

use std::num::NonZeroU32;

use criterion::{BenchmarkId, Criterion, Throughput};
use kithara_effects::chorus::{Chorus, ChorusConfig};
use kithara_test_utils::bufpool::pools;

struct Prepared {
    effect: Chorus,
    input: Vec<f32>,
    left: Vec<f32>,
    right: Vec<f32>,
}

fn prepare(frames: usize) -> Prepared {
    let input: Vec<f32> = [0.25, -0.125, 0.375, -0.5, 0.0625, 0.75, -0.25]
        .into_iter()
        .cycle()
        .take(frames)
        .collect();
    let left = vec![0.0; frames];
    let right = left.clone();
    let effect = Chorus::new(
        NonZeroU32::new(48_000).expect("bench rate"),
        NonZeroU32::new(48_000).expect("bench maximum rate"),
        ChorusConfig::default(),
        &pools(),
    )
    .expect("prepared chorus");
    Prepared {
        effect,
        input,
        left,
        right,
    }
}

fn process(prepared: &mut Prepared) {
    prepared
        .effect
        .process(
            [
                std::hint::black_box(&prepared.input),
                std::hint::black_box(&prepared.input),
            ],
            [
                std::hint::black_box(&mut prepared.left),
                std::hint::black_box(&mut prepared.right),
            ],
        )
        .expect("bench shape");
    std::hint::black_box((&prepared.left, &prepared.right));
}

#[metabench::benchmark(CHORUS_STEREO, "chorus_process_48khz", "stereo", gungraun_setup = prepare)]
#[bench::frames_128(128_usize)]
#[bench::frames_512(512_usize)]
fn stereo_case(mut prepared: Prepared) -> Prepared {
    process(&mut prepared);
    prepared
}

fn criterion_benchmarks(c: &mut Criterion) {
    let mut group = c.benchmark_group("chorus_process_48khz");
    for frames in [128, 512] {
        group.throughput(Throughput::Elements(
            u64::try_from(frames).expect("bench frames"),
        ));
        let mut prepared = prepare(frames);
        group.bench_function(
            BenchmarkId::new("stereo", format!("frames_{frames}")),
            |b| {
                b.iter(|| process(&mut prepared));
            },
        );
    }
    group.finish();
}

metabench::main!(
    criterion = criterion_benchmarks,
    benchmarks = [CHORUS_STEREO],
    allocator = std::alloc::System,
);
