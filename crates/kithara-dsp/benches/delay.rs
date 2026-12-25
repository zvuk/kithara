#![forbid(unsafe_code)]

use std::num::NonZeroUsize;

use criterion::{BatchSize, BenchmarkId, Criterion, Throughput};
use kithara_dsp::{
    delay::{DelayLine, Tap, TypedDelay},
    pcm::Store,
};
use kithara_sample::Sample;
use kithara_test_utils::bufpool::pools;

use self::consts::{BLOCK, CAPACITY};

mod consts {
    pub(super) const CAPACITY: usize = 192_000;
    pub(super) const BLOCK: usize = 256;
}

struct Prepared {
    line: DelayLine,
    tap: Tap,
    input: Vec<f32>,
    planes: Vec<Vec<f32>>,
}

fn prepare(frames: f64) -> Prepared {
    let channels = NonZeroUsize::MIN.saturating_add(1);
    let capacity = NonZeroUsize::new(CAPACITY).expect("nonzero capacity");
    let line = DelayLine::new(channels, capacity, &pools()).expect("line fits");
    let tap = line.tap(frames).expect("tap in range");
    let input: Vec<f32> = (0..BLOCK).map(|n| if n == 0 { 1.0 } else { 0.0 }).collect();
    let planes = vec![vec![0.0_f32; BLOCK]; 2];
    Prepared {
        line,
        tap,
        input,
        planes,
    }
}

/// One stereo block of a feedback echo: read the block at the delay, feed
/// `x + g·echo` back, in spans no longer than the delay.
fn process(prepared: &mut Prepared) {
    const FEEDBACK: f32 = 0.5;

    for (channel, plane) in prepared.planes.iter_mut().enumerate() {
        prepared
            .line
            .read(channel, prepared.tap, plane)
            .expect("span within delay");
        for (echo, x) in plane.iter_mut().zip(&prepared.input) {
            *echo = FEEDBACK.mul_add(*echo, *x);
        }
    }
    prepared
        .line
        .write(std::hint::black_box(&prepared.planes), 0..BLOCK)
        .expect("planes cover the block");
}

#[metabench::benchmark(DELAY_FEEDBACK, "delay", "feedback_block", gungraun_setup = prepare)]
#[bench::integer_480(480.0)]
#[bench::integer_96k(96_000.0)]
#[bench::fractional_96k(96_000.5)]
fn feedback_case(mut prepared: Prepared) -> Prepared {
    process(&mut prepared);
    prepared
}

fn bench_typed(c: &mut Criterion) {
    let mut group = c.benchmark_group("delay_typed");
    for delay in [480.0, 96_000.0, 96_000.5] {
        let channels = NonZeroUsize::MIN.saturating_add(1);
        let capacity = NonZeroUsize::new(CAPACITY).unwrap();
        let block = NonZeroUsize::new(BLOCK).unwrap();
        let mut typed = TypedDelay::<f32>::new(channels, capacity, block).unwrap();
        let mut split = TypedDelay::<f32>::new(channels, capacity, block).unwrap();
        let template = vec![vec![Sample::<f32>::new(0.25).unwrap(); BLOCK]; 2];
        let mut raw = prepare(delay);
        raw.input.fill(0.25);
        for _ in 0..800 {
            let mut actual = template.clone();
            let mut expected = template.clone();
            typed
                .process(&mut actual, 0..BLOCK, delay, 0.5, Store::Checked)
                .unwrap();
            for start in (0..BLOCK).step_by(31) {
                split
                    .process(
                        &mut expected,
                        start..(start + 31).min(BLOCK),
                        delay,
                        0.5,
                        Store::Checked,
                    )
                    .unwrap();
            }
            assert_eq!(actual, expected);
            for (channel, (plane, output)) in raw.planes.iter_mut().zip(&actual).enumerate() {
                raw.line.read(channel, raw.tap, plane).unwrap();
                for ((y, x), expected) in plane.iter_mut().zip(&raw.input).zip(output) {
                    assert!((*y - expected.get()).abs() < 1e-6);
                    *y = 0.5_f32.mul_add(*y, *x);
                }
            }
            raw.line.write(&raw.planes, 0..BLOCK).unwrap();
        }
        let bytes = typed.storage_bytes();
        group.throughput(Throughput::Elements(u64::try_from(2 * BLOCK).unwrap()));
        group.bench_function(
            BenchmarkId::new(format!("checked_bytes_{bytes}"), delay),
            |b| {
                b.iter_batched_ref(
                    || template.clone(),
                    |planes| {
                        typed
                            .process(
                                std::hint::black_box(planes),
                                0..BLOCK,
                                delay,
                                0.5,
                                Store::Checked,
                            )
                            .unwrap();
                    },
                    BatchSize::SmallInput,
                );
            },
        );
        group.bench_function(BenchmarkId::new("raw_float", delay), |b| {
            b.iter(|| process(&mut raw));
        });
    }
    group.finish();
}
fn criterion_benchmarks(c: &mut Criterion) {
    bench_typed(c);
    const DELAYS: [(&str, f64); 3] = [
        ("integer_480", 480.0),
        ("integer_96k", 96_000.0),
        ("fractional_96k", 96_000.5),
    ];

    let mut group = c.benchmark_group("delay");
    group.throughput(Throughput::Elements(
        u64::try_from(2 * BLOCK).expect("block fits u64"),
    ));
    for (id, frames) in DELAYS {
        let mut prepared = prepare(frames);
        group.bench_with_input(BenchmarkId::new("feedback_block", id), &frames, |b, _| {
            b.iter(|| process(&mut prepared));
        });
    }
    group.finish();
}

metabench::main!(
    criterion = criterion_benchmarks,
    benchmarks = [DELAY_FEEDBACK],
    allocator = std::alloc::System,
);
