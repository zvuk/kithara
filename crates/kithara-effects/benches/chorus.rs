#![forbid(unsafe_code)]

use criterion::{BenchmarkId, Criterion, Throughput};
use kithara_effects::chorus::{Chorus, ChorusConfig};
use kithara_test_utils::bufpool::pools;
use serde_json::json;

mod typed_support;

use typed_support::probe::{BENCH_RATE, bench_switch_all, observe, switch_observation};

struct Prepared {
    frames: usize,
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
    let effect = Chorus::new(BENCH_RATE, BENCH_RATE, ChorusConfig::default(), &pools())
        .expect("prepared chorus");
    Prepared {
        frames,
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

#[metabench::benchmark(
    CHORUS_STEREO,
    "chorus_process_48khz",
    "stereo",
    gungraun_setup = prepare,
    gungraun_teardown = observe_timing
)]
#[bench::frames_128(128_usize)]
#[bench::frames_512(512_usize)]
fn stereo_case(mut prepared: Prepared) -> Prepared {
    process(&mut prepared);
    prepared
}

fn observe_timing(prepared: Prepared) {
    let frames = prepared.frames;
    let switch = switch_observation(ChorusConfig::default(), frames.max(2048), 1e-4);
    observe(
        &format!("chorus_process_48khz/stereo/frames_{frames}"),
        &json!({"switch": switch}),
    );
    drop(prepared);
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
    bench_switch_all(c, "chorus_switch_512", 512, ChorusConfig::default());
}

metabench::main!(
    criterion = criterion_benchmarks,
    benchmarks = [CHORUS_STEREO],
    allocator = std::alloc::System,
);
