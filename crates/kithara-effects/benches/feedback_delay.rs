#![forbid(unsafe_code)]

use std::{hint::black_box, num::NonZeroU32};

use criterion::{BenchmarkId, Criterion, Throughput};
use kithara_effects::{EffectFormat, FxParamChange, FxSlot, Switch, TypedSlot};
use kithara_test_utils::{
    bufpool::{TestPools, pools},
    kithara_platform::time::WallInstant,
};
use num_traits::ToPrimitive;
use serde_json::{Value, json};

mod support;

use support::feedback_delay::{
    CASES, GROUP, Prepared, delay_config, observe, prepare, process_once,
};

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
    let (_, frames) = CASES
        .into_iter()
        .find(|(id, _)| prepared.identity.ends_with(*id))
        .expect("registered delay case");
    let config = delay_config(frames);
    let mut reference = vec![0.0; frames.to_usize().expect("bounded case") * 2 + 256];
    let legacy = probe(Switch::new(config), 0.5_f32, &mut reference, true);
    let wide = probe(
        Switch::new(TypedSlot::<f64, _>::new(config)),
        0.5,
        &mut reference,
        false,
    );
    let integer = Switch::new(TypedSlot::<i64, _>::new(config));
    let fixed = probe(integer, 1_i128 << 78, &mut reference, false);
    observe(
        &prepared.identity,
        &json!({
            "timing": {"policy": "system", "inner_backend": "system"},
            "switch": {"frames": reference.len(), "f32": legacy, "f64": wide, "i64": fixed}
        }),
    );
    drop(prepared);
}

fn probe<W: EffectFormat, C: FxSlot<TestPools, W>>(
    slot: C,
    impulse: W::Plane,
    reference: &mut [f64],
    record: bool,
) -> Value
where
    W::Plane: Default + PartialEq + ToPrimitive,
{
    let rate = NonZeroU32::new(48_000).expect("bench rate");
    let mut effect = slot.prepare(rate, rate, &pools()).expect("delay fits");
    let mut dry = vec![W::Plane::default(); reference.len()];
    let [mut left, mut right] = [dry.clone(), dry.clone()];
    dry[0] = impulse;
    let mut nanos = [0; 2];
    let enabled = effect.parameters().len() - 1;
    for (index, value) in [0.0, 1.0].into_iter().enumerate() {
        effect.set(FxParamChange {
            index: enabled,
            value,
        });
        effect.reset();
        let start = WallInstant::now();
        for ((x, l), r) in dry
            .chunks(256)
            .zip(left.chunks_mut(256))
            .zip(right.chunks_mut(256))
        {
            effect.process(black_box([x, x]), black_box([l, r]));
        }
        nanos[index] = start.elapsed().as_nanos();
        assert!(left == right && (index != 0 || left == dry));
    }
    let scale = 0.5 / impulse.to_f64().expect("bounded working sample");
    let mut peak = 0.0_f64;
    for (actual, expected) in left.iter().zip(reference) {
        let sample = actual.to_f64().expect("bounded working sample") * scale;
        if record {
            *expected = sample;
        }
        peak = peak.max((sample - *expected).abs());
    }
    assert!(peak <= 1e-6 && left != dry && left.iter().any(|&x| x != W::Plane::default()));
    json!({"bypass_ns": nanos[0], "active_ns": nanos[1], "max_abs_error": peak})
}

fn criterion_benchmarks(criterion: &mut Criterion) {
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
}

metabench::main!(
    criterion = criterion_benchmarks,
    benchmarks = [FEEDBACK_COMB],
    allocator = std::alloc::System,
);
