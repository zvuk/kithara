#![forbid(unsafe_code)]

use std::mem::size_of_val;

use criterion::{Criterion, Throughput};
use kithara_beat::{BeatGridModel, GridBeat, RawBeatGrid};
use kithara_test_utils::kithara_platform::time::Duration;
use serde::{Serialize, Serializer, ser::SerializeStruct};

mod consts {
    pub(super) const FIXTURE: &str = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/benches/fixtures/rounded_grid.json"
    ));
}

#[derive(Clone, Copy, Debug)]
enum Encoding {
    Points,
    Regular,
}

struct Prepared {
    model: BeatGridModel,
    points: Vec<u8>,
    regular: Vec<u8>,
    encoding: Encoding,
}

#[derive(Serialize)]
struct Points<'grid> {
    points: &'grid [GridBeat],
}

fn explicit_bytes(raw: &RawBeatGrid) -> Vec<u8> {
    let mut bytes = Vec::new();
    let mut serializer = serde_json::Serializer::new(&mut bytes);
    let fields = 7 + usize::from(raw.duration.is_some()) + usize::from(raw.meter.is_some());
    let mut doc = serializer
        .serialize_struct("RawBeatGrid", fields)
        .expect("JSON map");
    doc.serialize_field("state", &raw.state).expect("state");
    if let Some(duration) = raw.duration {
        doc.serialize_field("duration", &duration)
            .expect("duration");
    }
    if let Some(meter) = raw.meter {
        doc.serialize_field("meter", &meter).expect("meter");
    }
    doc.serialize_field("model_id", &raw.model_id)
        .expect("identity");
    doc.serialize_field("beats", &Points { points: &raw.beats })
        .expect("points");
    doc.serialize_field("downbeats", &raw.downbeats)
        .expect("downbeats");
    doc.serialize_field("bpm", &raw.bpm).expect("tempo");
    doc.serialize_field("schema_version", &raw.schema_version)
        .expect("schema");
    doc.serialize_field("revision", &raw.revision)
        .expect("revision");
    doc.end().expect("JSON end");
    bytes
}

fn encode(prepared: &Prepared) -> Vec<u8> {
    match prepared.encoding {
        Encoding::Points => explicit_bytes(std::hint::black_box(prepared.model.as_raw())),
        Encoding::Regular => serde_json::to_vec(std::hint::black_box(prepared.model.as_raw()))
            .expect("regular encoding"),
    }
}

fn decode(prepared: &Prepared) -> BeatGridModel {
    let bytes = match prepared.encoding {
        Encoding::Points => &prepared.points,
        Encoding::Regular => &prepared.regular,
    };
    serde_json::from_slice(std::hint::black_box(bytes)).expect("owning decoder")
}

fn prepare(encoding: Encoding) -> Prepared {
    if cfg!(not(any(feature = "nn", feature = "dsp"))) {
        let model: BeatGridModel =
            serde_json::from_str(consts::FIXTURE).expect("native grid excerpt");
        let points = explicit_bytes(model.as_raw());
        let regular = serde_json::to_vec(model.as_raw()).expect("owning encoder");
        let encoded: serde_json::Value = serde_json::from_slice(&regular).expect("JSON");
        assert!(encoded["beats"]["regular"].is_object());
        for bytes in [&points, &regular] {
            let decoded: BeatGridModel = serde_json::from_slice(bytes).expect("owning reader");
            assert_eq!(decoded, model);
        }
        let raw = model.as_raw();
        let marker_payload = size_of_val(raw.beats.as_slice())
            + size_of_val(raw.downbeats.as_slice())
            + size_of_val(model.geometry().beats())
            + size_of_val(model.geometry().downbeats());
        eprintln!(
            concat!(
                "grid_wire: beats={} explicit_bytes={} regular_bytes={} ",
                "logical_marker_payload_bytes={}"
            ),
            raw.beats.len(),
            points.len(),
            regular.len(),
            marker_payload
        );
        let prepared = Prepared {
            model,
            points,
            regular,
            encoding,
        };
        let expected = match encoding {
            Encoding::Points => &prepared.points,
            Encoding::Regular => &prepared.regular,
        };
        assert_eq!(&encode(&prepared), expected);
        assert_eq!(decode(&prepared), prepared.model);
        prepared
    } else {
        panic!("data-only benchmark requires detector features disabled");
    }
}

#[metabench::benchmark(GRID_ENCODE, "beat_grid_wire", "encode", gungraun_setup = prepare)]
#[bench::points(Encoding::Points)]
#[bench::regular(Encoding::Regular)]
fn encode_case(prepared: Prepared) -> Prepared {
    drop(std::hint::black_box(encode(std::hint::black_box(
        &prepared,
    ))));
    prepared
}

#[metabench::benchmark(GRID_DECODE, "beat_grid_wire", "decode", gungraun_setup = prepare)]
#[bench::points(Encoding::Points)]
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
    for (name, encoding) in [("points", Encoding::Points), ("regular", Encoding::Regular)] {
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
