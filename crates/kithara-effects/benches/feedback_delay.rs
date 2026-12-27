#![forbid(unsafe_code)]

use std::{hint::black_box, num::NonZeroU32};

use criterion::{BenchmarkGroup, BenchmarkId, Criterion, Throughput, measurement::WallTime};
use kithara_effects::{DeckEffect, FxParamChange, FxSlot, Switch, TypedSlot};
use kithara_test_utils::bufpool::{TestPools, pools};
use num_traits::ToPrimitive;

mod support;

use support::feedback_delay::{CASES, GROUP, Prepared, delay_config, observe, prepare, process_once};

const HALF_SCALE: i128 = 1_i128 << (62 + 16);
const FIDELITY_LIMIT: f64 = 2.0 / 65_536.0;

struct SwitchDelay<W> {
    effect: Box<dyn DeckEffect<W>>,
    input: [Vec<W>; 2],
    output: [Vec<W>; 2],
}

impl<W: Copy + Default + Send + 'static> SwitchDelay<W> {
    fn new<C: FxSlot<TestPools, W>>(slot: C, input: [Vec<W>; 2], active: bool) -> Self {
        let rate = NonZeroU32::new(48_000).expect("positive benchmark rate");
        let mut effect = slot.prepare(rate, rate, &pools()).expect("prepare delay");
        if active {
            let enabled = effect.parameters().len() - 1;
            effect.set(FxParamChange {
                index: enabled,
                value: 1.0,
            });
        }
        effect.reset();
        Self {
            effect,
            output: input.each_ref().map(|plane| vec![W::default(); plane.len()]),
            input,
        }
    }

    fn process(&mut self) {
        let [left, right] = &self.input;
        let [wet_left, wet_right] = &mut self.output;
        self.effect.process(
            black_box([left.as_slice(), right.as_slice()]),
            black_box([wet_left.as_mut_slice(), wet_right.as_mut_slice()]),
        );
        black_box(&self.output);
    }
}

fn impulse<W: Copy>(zero: W, amplitudes: [W; 2]) -> [Vec<W>; 2] {
    amplitudes.map(|amplitude| {
        let mut plane = vec![zero; 256];
        plane[0] = amplitude;
        plane
    })
}

fn integer_delay(frames: f64, active: bool) -> SwitchDelay<i128> {
    let slot = Switch::new(TypedSlot::<i64, _>::new(delay_config(frames)));
    SwitchDelay::new(slot, impulse(0_i128, [HALF_SCALE, -HALF_SCALE / 2]), active)
}

fn double_delay(frames: f64, active: bool) -> SwitchDelay<f64> {
    let slot = Switch::new(TypedSlot::<f64, _>::new(delay_config(frames)));
    SwitchDelay::new(slot, impulse(0.0_f64, [0.5, -0.25]), active)
}

fn legacy_delay(frames: f64, active: bool) -> SwitchDelay<f32> {
    let slot = Switch::new(delay_config(frames));
    SwitchDelay::new(slot, impulse(0.0_f32, [0.5, -0.25]), active)
}

/// One stereo `process` pass over the prepared delay. Returning the owner keeps
/// delay and buffer destruction outside the measured window.
#[metabench::benchmark(FEEDBACK_COMB, GROUP, "high_pass", gungraun_setup = prepare, gungraun_teardown = observe_timing)]
#[bench::integer_480(480.0)]
#[bench::integer_96k(96_000.0)]
#[bench::fractional_96k(96_000.5)]
fn feedback_delay_process(mut prepared: Prepared) -> Prepared {
    process_once(&mut prepared);
    prepared
}

fn observe_timing(prepared: Prepared) {
    observe(
        &prepared.identity,
        &serde_json::json!({
            "timing": {"policy": "system", "inner_backend": "system"}
        }),
    );
    drop(prepared);
}

fn register_switch<W: Copy + Default + Send + 'static, F: Fn(f64, bool) -> SwitchDelay<W>>(
    group: &mut BenchmarkGroup<'_, WallTime>,
    (id, frames): (&str, f64),
    plane: &str,
    make: F,
) {
    for (state, active) in [("active", true), ("bypassed", false)] {
        group.bench_function(BenchmarkId::new(plane, format!("{id}_{state}")), |bencher| {
            let mut delay = make(frames, active);
            bencher.iter(|| delay.process());
        });
    }
}

fn switch_benchmarks(criterion: &mut Criterion) {
    let mut group = criterion.benchmark_group("feedback_delay_switch");
    group.throughput(Throughput::Elements(512));
    for case in CASES {
        register_switch(&mut group, case, "i64_q16", integer_delay);
        register_switch(&mut group, case, "f64", double_delay);
        register_switch(&mut group, case, "legacy_f32", legacy_delay);
    }
    group.finish();
}

fn check_bypass<W: Copy + Default + PartialEq + Send + 'static>(delay: &mut SwitchDelay<W>) {
    delay.process();
    assert!(delay.output == delay.input, "bypass changed samples");
}

fn compare_fidelity<W: Copy, F: Fn(W) -> f64>(
    actual: &[Vec<W>; 2],
    expected: &[Vec<f32>; 2],
    convert: F,
) -> f64 {
    let mut peak = 0.0_f64;
    for (actual, expected) in actual.iter().flatten().zip(expected.iter().flatten()) {
        let error = (convert(*actual) - f64::from(*expected)).abs();
        assert!(error <= FIDELITY_LIMIT, "delay error {error}");
        peak = peak.max(error);
    }
    peak
}

fn check_fidelity() {
    let mut integer = integer_delay(32.5, true);
    let mut double = double_delay(32.5, true);
    let mut legacy = legacy_delay(32.5, true);
    check_bypass(&mut integer_delay(32.5, false));
    check_bypass(&mut double_delay(32.5, false));
    check_bypass(&mut legacy_delay(32.5, false));
    let (mut integer_error, mut double_error) = (0.0_f64, 0.0_f64);
    for _ in 0..4 {
        integer.process();
        double.process();
        legacy.process();
        double_error = double_error.max(compare_fidelity(&double.output, &legacy.output, f64::from));
        integer_error = integer_error.max(compare_fidelity(&integer.output, &legacy.output, |sample| {
            sample.to_f64().expect("bounded Q16 history") / 2.0_f64.powi(79)
        }));
    }
    assert!(
        double.output.iter().flatten().any(|sample| sample.abs() > 1.0e-6),
        "active delay stayed silent",
    );
    observe(
        "feedback_delay_switch/fidelity/32.5",
        &serde_json::json!({
            "reference": "f32",
            "i64_max_abs_error": integer_error,
            "f64_max_abs_error": double_error,
        }),
    );
}

fn criterion_benchmarks(criterion: &mut Criterion) {
    check_fidelity();
    let mut group = criterion.benchmark_group(FEEDBACK_COMB.group_name());
    group.throughput(Throughput::Elements(512));
    for (id, frames) in CASES {
        group.bench_function(
            BenchmarkId::new(FEEDBACK_COMB.benchmark_name(), id),
            |bencher| {
                let mut prepared = prepare(frames);
                bencher.iter(|| process_once(&mut prepared));
            },
        );
    }
    group.finish();
    switch_benchmarks(criterion);
}

metabench::main!(
    criterion = criterion_benchmarks,
    benchmarks = [FEEDBACK_COMB],
    allocator = std::alloc::System,
);
