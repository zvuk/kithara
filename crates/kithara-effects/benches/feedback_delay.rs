#![forbid(unsafe_code)]

use std::env;

use criterion::{BenchmarkId, Criterion, Throughput};
use num_traits::ToPrimitive;
use serde_json::json;

mod support;
mod typed_support;

use support::feedback_delay::{
    CASES, GROUP, Prepared, delay_config, observe, prepare, process_once,
};
use typed_support::probe::{bench_switch_all, observe as observe_typed, switch_observation};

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
    let probe_len = frames.to_usize().expect("bounded case") * 2 + 256;
    let switch = switch_observation(config, probe_len, 1e-6);
    observe(
        &prepared.identity,
        &json!({"timing": {"policy": "system", "inner_backend": "system"}, "switch": switch}),
    );
    drop(prepared);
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
    let config = delay_config(480.0);
    let frames = 512;
    bench_switch_all(criterion, "feedback_delay_switch_512", frames, config);
    if env::var_os("KITHARA_BENCH_OBSERVATIONS").is_some() {
        let obs = json!({"switch": switch_observation(config, frames, 1e-6)});
        observe_typed("feedback_delay_switch_48khz/frames_512", &obs);
    }
}

metabench::main!(
    criterion = criterion_benchmarks,
    benchmarks = [FEEDBACK_COMB],
    allocator = std::alloc::System,
);
