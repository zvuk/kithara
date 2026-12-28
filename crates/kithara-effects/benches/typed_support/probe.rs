#![forbid(unsafe_code)]

use std::{fs::OpenOptions, hint::black_box, io::Write, num::NonZeroU32};

use criterion::{BenchmarkGroup, BenchmarkId, Criterion, Throughput, measurement::WallTime};
use kithara_effects::{EffectFormat, FxParamChange, FxSlot, Switch, TypedSlot};
use kithara_signal::Sample;
use kithara_test_utils::{
    bufpool::{TestPools, pools},
    kithara_platform::time::WallInstant,
};
use num_traits::ToPrimitive;
use serde_json::{Value, json};

pub(crate) const BENCH_RATE: NonZeroU32 = NonZeroU32::new(48_000).expect("bench rate");
const IMPULSE_I128: i128 = 1_i128 << 78;

fn sw<C>(c: C) -> Switch<C> {
    Switch::new(c)
}
fn typed_sw<T, C>(c: C) -> Switch<TypedSlot<T, C>> {
    Switch::new(TypedSlot::new(c))
}

pub(crate) fn observe(identity: &str, observation: &Value) {
    let Some(path) = std::env::var_os("KITHARA_BENCH_OBSERVATIONS") else {
        return;
    };
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .expect("open obs");
    let row = json!({"identity": identity, "observation": observation});
    serde_json::to_writer(&mut file, &row).expect("write obs");
    file.write_all(b"\n").expect("terminate obs");
}

fn probe<W: EffectFormat, C: FxSlot<TestPools, W>>(
    slot: C,
    impulse: W::Plane,
    reference: &mut [Vec<f64>; 2],
    record: bool,
    tolerance: f64,
) -> Value
where
    W::Plane: Default + PartialEq + ToPrimitive,
{
    let mut fx = slot
        .prepare(BENCH_RATE, BENCH_RATE, &pools())
        .expect("prepared effect");
    let mut dry = vec![W::Plane::default(); reference[0].len()];
    dry[0] = impulse;
    let ([mut left, mut right], mut nanos) = ([dry.clone(), dry.clone()], [0_u128; 2]);
    let enabled = fx.parameters().len() - 1;
    for (i, value) in [0.0, 1.0].into_iter().enumerate() {
        fx.set(FxParamChange {
            index: enabled,
            value,
        });
        fx.reset();
        let start = WallInstant::now();
        for ((x, l), r) in dry
            .chunks(256)
            .zip(left.chunks_mut(256))
            .zip(right.chunks_mut(256))
        {
            fx.process(black_box([x, x]), black_box([l, r]));
        }
        nanos[i] = start.elapsed().as_nanos();
        assert!(i != 0 || (left == dry && right == dry));
    }
    let scale = 0.5 / impulse.to_f64().expect("bounded sample");
    let mut peak = 0.0_f64;
    for (actual, expected) in [&left, &right].into_iter().zip(reference.iter_mut()) {
        for (a, e) in actual.iter().zip(expected.iter_mut()) {
            let s = a.to_f64().expect("bounded sample") * scale;
            if record {
                *e = s;
            }
            peak = peak.max((s - *e).abs());
        }
    }
    assert!(peak <= tolerance && (left != dry || right != dry));
    assert!(left.iter().chain(&right).any(|&x| x != W::Plane::default()));
    json!({"bypass_ns": nanos[0], "active_ns": nanos[1], "max_abs_error": peak})
}

pub(crate) fn switch_observation<C>(config: C, len: usize, tolerance: f64) -> Value
where
    C: Copy + FxSlot<TestPools>,
    TypedSlot<f64, C>: FxSlot<TestPools, Sample<f64>>,
    TypedSlot<i64, C>: FxSlot<TestPools, Sample<i64>>,
{
    let mut r = [vec![0.0; len], vec![0.0; len]];
    let f32_o = probe(sw(config), 0.5_f32, &mut r, true, tolerance);
    let f64_o = probe(typed_sw::<f64, _>(config), 0.5, &mut r, false, tolerance);
    let i64_o = probe(
        typed_sw::<i64, _>(config),
        IMPULSE_I128,
        &mut r,
        false,
        tolerance,
    );
    json!({"frames": len, "f32": f32_o, "f64": f64_o, "i64": i64_o})
}

fn pair<W: EffectFormat, S: FxSlot<TestPools, W>>(
    group: &mut BenchmarkGroup<'_, WallTime>,
    name: &str,
    frames: usize,
    slot: S,
    sample: W::Plane,
) where
    W::Plane: Default,
{
    let mut fx = slot
        .prepare(BENCH_RATE, BENCH_RATE, &pools())
        .expect("prepared effect");
    let input = vec![sample; frames];
    let (mut left, mut right) = (
        vec![W::Plane::default(); frames],
        vec![W::Plane::default(); frames],
    );
    let enabled = fx.parameters().len() - 1;
    for (mode, value) in [("bypass", 0.0), ("active", 1.0)] {
        fx.set(FxParamChange {
            index: enabled,
            value,
        });
        fx.reset();
        group.bench_function(BenchmarkId::new(name, mode), |b| {
            b.iter(|| {
                fx.process(
                    black_box([&input, &input]),
                    black_box([&mut left, &mut right]),
                )
            });
        });
    }
}

pub(crate) fn bench_switch_all<C>(c: &mut Criterion, group_name: &str, frames: usize, config: C)
where
    C: Copy + FxSlot<TestPools>,
    TypedSlot<f64, C>: FxSlot<TestPools, Sample<f64>>,
    TypedSlot<i64, C>: FxSlot<TestPools, Sample<i64>>,
{
    let mut group = c.benchmark_group(group_name);
    group.throughput(Throughput::Elements(
        u64::try_from(frames).expect("bench frames"),
    ));
    pair(&mut group, "f32", frames, sw(config), 0.5_f32);
    pair(&mut group, "f64", frames, typed_sw::<f64, _>(config), 0.5);
    pair(
        &mut group,
        "i64",
        frames,
        typed_sw::<i64, _>(config),
        IMPULSE_I128,
    );
    group.finish();
}
