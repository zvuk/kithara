use std::{fmt::Write as _, io::Cursor};

use kithara_beat::RawBeatGrid;
use kithara_test_utils::{kithara, memory};

#[global_allocator]
static HEAP: memory::Counting = memory::Counting;

#[kithara::test(native)]
fn run_array_is_bounded_before_materializing_the_input() {
    let (witness, observed) = memory::measure(|| String::with_capacity(4096));
    std::hint::black_box(&witness);
    assert!(
        observed.held >= 4096,
        "allocator measurement must be active"
    );
    drop(witness);
    let mut wire = String::from(
        r#"{"meter":[0,0],"state":"final","model":"bounded-input","bpm":120.0,"dur":0.0,"v":1,"rev":1,"beats":["#,
    );
    for ordinal in 0..327_680 {
        if ordinal != 0 {
            wire.push(',');
        }
        write!(&mut wire, "[{ordinal},0.0,0.0,1]").expect("fixture string");
    }
    wire.push_str("]}");
    let mut reader = Cursor::new(wire.as_bytes());
    let (result, heap) = memory::measure(|| serde_json::from_reader::<_, RawBeatGrid>(&mut reader));
    let error = result.expect_err("more than the 262144-beat contract");
    eprintln!(
        "wire_budget: peak={} consumed={} input={}",
        heap.peak,
        reader.position(),
        wire.len()
    );
    assert!(error.to_string().contains("maximum"), "{error}");
    assert!(
        heap.peak < wire.len() * 2,
        "must not stage the entire run array: {heap:?}"
    );
    assert!(
        reader.position() < u64::try_from(wire.len()).expect("fixture length"),
        "the reader must reject the first excess beat before consuming the array tail"
    );
}
