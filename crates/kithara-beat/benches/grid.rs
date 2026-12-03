#![forbid(unsafe_code)]

use std::mem::size_of_val;

use criterion::{Criterion, Throughput};
use kithara_beat::BeatGridModel;
use kithara_test_utils::kithara_platform::time::Duration;

mod consts {
    pub(super) const FIXTURE: &str = include_str!("fixtures/rounded_grid.json");
}

#[derive(Clone, Copy, Debug)]
enum Encoding {
    Irregular,
    Regular,
}

struct Prepared {
    model: BeatGridModel,
    bytes: Vec<u8>,
}

fn encode(prepared: &Prepared) -> Vec<u8> {
    serde_json::to_vec(std::hint::black_box(prepared.model.as_raw())).expect("owning encoder")
}

fn decode(prepared: &Prepared) -> BeatGridModel {
    serde_json::from_slice(std::hint::black_box(&prepared.bytes)).expect("owning decoder")
}

fn prepare(encoding: Encoding) -> Prepared {
    if cfg!(not(any(feature = "nn", feature = "dsp"))) {
        let model: BeatGridModel =
            serde_json::from_str(consts::FIXTURE).expect("native grid excerpt");
        let model = match encoding {
            Encoding::Regular => model,
            Encoding::Irregular => {
                let mut raw = model.as_raw().clone();
                for beat in &mut raw.beats {
                    beat.at += 1.23e-10;
                }
                BeatGridModel::try_from(raw).expect("shifted irregular beats preserve ordering")
            }
        };
        let bytes = serde_json::to_vec(model.as_raw()).expect("owning encoder");
        let value: serde_json::Value = serde_json::from_slice(&bytes).expect("document");
        let (name, expected_runs) = match encoding {
            Encoding::Irregular => ("irregular", 128),
            Encoding::Regular => ("regular", 4),
        };
        assert_eq!(value["beats"].as_array().map(Vec::len), Some(expected_runs));
        let raw = model.as_raw();
        let marker_payload = size_of_val(raw.beats.as_slice())
            + size_of_val(model.geometry().beats())
            + size_of_val(model.geometry().downbeats());
        eprintln!(
            "grid_wire: form={name} beats={} runs={expected_runs} bytes={} logical_marker_payload_bytes={marker_payload}",
            raw.beats.len(),
            bytes.len(),
        );
        let prepared = Prepared { model, bytes };
        assert_eq!(encode(&prepared), prepared.bytes);
        assert_eq!(decode(&prepared), prepared.model);
        prepared
    } else {
        panic!("data-only benchmark requires detector features disabled");
    }
}

#[metabench::benchmark(GRID_ENCODE, "beat_grid_wire", "encode", gungraun_setup = prepare)]
#[bench::irregular(Encoding::Irregular)]
#[bench::regular(Encoding::Regular)]
fn encode_case(prepared: Prepared) -> Prepared {
    drop(std::hint::black_box(encode(std::hint::black_box(
        &prepared,
    ))));
    prepared
}

#[metabench::benchmark(GRID_DECODE, "beat_grid_wire", "decode", gungraun_setup = prepare)]
#[bench::irregular(Encoding::Irregular)]
#[bench::regular(Encoding::Regular)]
fn decode_case(prepared: Prepared) -> Prepared {
    drop(std::hint::black_box(decode(std::hint::black_box(
        &prepared,
    ))));
    prepared
}

fn criterion_benchmarks(c: &mut Criterion) {
    let mut group = c.benchmark_group("beat_grid_wire");
    group.sample_size(20);
    group.warm_up_time(Duration::from_secs(1));
    group.measurement_time(Duration::from_secs(1));
    for (name, encoding) in [
        ("irregular", Encoding::Irregular),
        ("regular", Encoding::Regular),
    ] {
        let prepared = prepare(encoding);
        group.throughput(Throughput::Elements(
            u64::try_from(prepared.model.as_raw().beats.len()).expect("beat count"),
        ));
        group.bench_function(format!("encode/{name}"), |b| {
            b.iter_with_large_drop(|| encode(std::hint::black_box(&prepared)));
        });
        group.bench_function(format!("decode/{name}"), |b| {
            b.iter_with_large_drop(|| decode(std::hint::black_box(&prepared)));
        });
    }
    group.finish();
}

metabench::main!(
    criterion = criterion_benchmarks,
    benchmarks = [GRID_ENCODE, GRID_DECODE],
    allocator = std::alloc::System,
);
