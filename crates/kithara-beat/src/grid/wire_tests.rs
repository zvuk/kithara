use std::num::NonZeroU32;

use kithara_sync::SourceGrid;
use kithara_test_utils::kithara;
use serde_json::{Value, json};

use super::{BeatGridError, BeatGridModel, GridBeat, RawBeatGrid, SCHEMA_VERSION, tests::raw};
use crate::consts;

fn regular_document() -> Value {
    json!({
        "v": SCHEMA_VERSION,
        "state": "final",
        "model": "regular-wire",
        "rev": 7,
        "bpm": 120.0,
        "dur": 60.0,
        "meter": [4, -4],
        "beats": [[-4, 0.25, 0.5, 8]]
    })
}

fn round_trip(document: RawBeatGrid) -> (BeatGridModel, Value) {
    let before = BeatGridModel::try_from(document).expect("fixture geometry");
    let bytes = serde_json::to_vec(&before).expect("owning encoder");
    let json = std::str::from_utf8(&bytes).expect("utf-8 JSON");
    assert!(
        !json.contains("null"),
        "wire format must stay null-free: {json}"
    );
    let v_pos = json.find("\"v\":").expect("v key");
    let state_pos = json.find("\"state\":").expect("state key");
    let beats_pos = json.find("\"beats\":").expect("beats key");
    assert!(v_pos < state_pos, "v must precede state: {json}");
    assert!(state_pos < beats_pos, "beats must trail envelope: {json}");

    let encoded: Value = serde_json::from_slice(&bytes).expect("JSON output");
    let after: BeatGridModel = serde_json::from_slice(&bytes).expect("owning decoder");
    assert_eq!(before, after);
    assert_eq!(bytes, serde_json::to_vec(&after).expect("canonical writer"));
    for (a, b) in before.as_raw().beats.iter().zip(&after.as_raw().beats) {
        assert_eq!(a.at.to_bits(), b.at.to_bits());
        assert_eq!(a.ordinal, b.ordinal);
    }
    assert_eq!(before.geometry().downbeats(), after.geometry().downbeats());
    (after, encoded)
}

#[kithara::test(native)]
fn counted_run_keeps_meter_and_derived_downbeats() {
    let input: RawBeatGrid = serde_json::from_value(regular_document()).expect("regular wire");
    let (model, encoded) = round_trip(input);
    assert_eq!(model.as_raw().beats.len(), 8);
    assert_eq!(model.as_raw().beats[0].ordinal, -4);
    assert_eq!(model.as_raw().beats[7].ordinal, 3);
    let downbeat_ordinals: Vec<_> = model
        .geometry()
        .downbeats()
        .iter()
        .map(|beat| beat.ordinal)
        .collect();
    assert_eq!(downbeat_ordinals, [-4, 0]);
    assert_eq!(encoded["beats"], json!([[-4, 0.25, 0.5, 8]]));
}

#[kithara::test(native)]
fn empty_beats_and_unset_meter_and_duration_round_trip() {
    let input: RawBeatGrid = serde_json::from_value(json!({
        "v": SCHEMA_VERSION,
        "state": "provisional",
        "model": "tempo-only",
        "rev": 1,
        "bpm": 128.0,
        "dur": 0.0,
        "meter": [0, 0],
        "beats": []
    }))
    .expect("minimal empty wire grid");
    let (model, encoded) = round_trip(input);
    assert!(model.as_raw().beats.is_empty());
    assert_eq!(model.as_raw().duration, None);
    assert_eq!(model.as_raw().meter, None);
    assert_eq!(encoded["dur"], 0.0);
    assert_eq!(encoded["meter"], json!([0, 0]));
    assert_eq!(encoded["beats"], json!([]));
}

#[kithara::test(native)]
#[case::negative_dur("/dur", json!(-1.0))]
#[case::null_dur("/dur", Value::Null)]
#[case::unset_meter_nonzero_origin("/meter", json!([0, 3]))]
#[case::unset_meter_negative_origin("/meter", json!([0, -1]))]
#[case::null_meter("/meter", Value::Null)]
#[case::short_meter("/meter", json!([4]))]
#[case::zero_count("/beats", json!([[0, 0.25, 0.5, 0]]))]
#[case::oversized_count("/beats", json!([[0, 0.25, 0.5, 65_536]]))]
#[case::negative_count("/beats", json!([[0, 0.25, 0.5, -1]]))]
#[case::single_beat_nonzero_step("/beats", json!([[0, 0.25, 0.5, 1]]))]
#[case::multi_beat_zero_step("/beats", json!([[0, 0.25, 0.0, 2]]))]
#[case::multi_beat_negative_step("/beats", json!([[0, 0.25, -0.5, 2]]))]
#[case::ordinal_overflow("/beats", json!([[i64::MAX, 0.25, 0.5, 2]]))]
#[case::overlapping_runs("/beats", json!([[0, 0.25, 0.5, 4], [3, 2.25, 0.5, 2]]))]
#[case::duplicate_run_start("/beats", json!([[0, 0.25, 0.5, 4], [0, 2.25, 0.5, 2]]))]
#[case::unrepresentable_timing("/beats", json!([[0, f64::MAX, 0.5, 2]]))]
#[case::collapsed_times("/beats", json!([[0, 0.25, 1e-12, 65_535]]))]
#[case::backwards_times("/beats", json!([[0, 2.0, 0.0, 1], [1, 1.0, 0.0, 1]]))]
fn malformed_runs_and_fields_are_rejected(#[case] path: &str, #[case] value: Value) {
    let mut document = regular_document();
    *document.pointer_mut(path).expect("fixture path") = value;
    assert!(
        serde_json::from_value::<RawBeatGrid>(document).is_err(),
        "{path}"
    );
}

#[kithara::test(native)]
fn negative_zero_wire_sentinels_are_rejected() {
    let neg_zero_dur = r#"{
        "v": 1, "state": "final", "model": "regular-wire", "rev": 7,
        "bpm": 120.0, "dur": -0.0, "meter": [0, 0], "beats": []
    }"#;
    assert!(serde_json::from_str::<RawBeatGrid>(neg_zero_dur).is_err());

    let neg_zero_step = r#"{
        "v": 1, "state": "final", "model": "regular-wire", "rev": 7,
        "bpm": 120.0, "dur": 60.0, "meter": [0, 0], "beats": [[0, 0.25, -0.0, 1]]
    }"#;
    assert!(serde_json::from_str::<RawBeatGrid>(neg_zero_step).is_err());
}

#[kithara::test(native)]
fn total_wire_beats_past_limit_are_rejected() {
    assert!(usize::from(u16::MAX) * 5 > consts::MAX_WIRE_BEATS);
    let mut document = regular_document();
    document["dur"] = json!(0.0);
    document["meter"] = json!([0, 0]);
    document["beats"] = json!([
        [0, 0.25, 0.5, u16::MAX],
        [65_535, 32_767.75, 0.5, u16::MAX],
        [131_070, 65_535.25, 0.5, u16::MAX],
        [196_605, 98_302.75, 0.5, u16::MAX],
        [262_140, 131_070.25, 0.5, u16::MAX],
    ]);
    let error = serde_json::from_value::<RawBeatGrid>(document).expect_err("over wire cap");
    assert!(error.to_string().contains("maximum"), "{error}");
}

#[kithara::test(native)]
#[case::legacy_schema_version("schema_version", json!(1))]
#[case::legacy_downbeats("downbeats", json!([]))]
#[case::legacy_confidence("confidence", json!([]))]
#[case::legacy_regular("regular", json!({}))]
#[case::legacy_points("points", json!([]))]
fn unknown_and_legacy_fields_are_rejected(#[case] key: &str, #[case] value: Value) {
    let mut document = regular_document();
    document
        .as_object_mut()
        .expect("document object")
        .insert(key.to_owned(), value);
    let error = serde_json::from_value::<RawBeatGrid>(document).expect_err("unknown field");
    assert!(error.to_string().contains("unknown field"), "{error}");
}

#[kithara::test(native)]
#[case::missing_dur("dur")]
#[case::missing_meter("meter")]
#[case::missing_beats("beats")]
fn required_fields_cannot_be_omitted(#[case] key: &str) {
    let mut document = regular_document();
    document
        .as_object_mut()
        .expect("document object")
        .remove(key);
    assert!(serde_json::from_value::<RawBeatGrid>(document).is_err());
}

#[kithara::test(native)]
#[case::zero_bpm("/bpm", json!(0.0))]
#[case::past_duration("/dur", json!(0.5))]
#[case::negative_start("/beats", json!([[-4, -10.0, 0.5, 8]]))]
fn decoded_runs_still_pass_common_domain_validation(#[case] path: &str, #[case] value: Value) {
    let mut document = regular_document();
    *document.pointer_mut(path).expect("fixture path") = value;
    let raw: RawBeatGrid = serde_json::from_value(document).expect("valid wire structure");
    assert!(BeatGridModel::try_from(raw).is_err(), "{path}");
}

#[kithara::test(native)]
#[case::zero(0)]
#[case::future(2)]
fn another_schema_version_is_refused(#[case] version: u32) {
    let mut document = regular_document();
    document["v"] = json!(version);
    let raw: RawBeatGrid = serde_json::from_value(document).expect("wire structure");
    assert!(matches!(
        BeatGridModel::try_from(raw),
        Err(BeatGridError::Schema {
            expected: 1,
            found,
        }) if found == version
    ));
}

#[kithara::test(native)]
#[case::minimum(i64::MIN)]
#[case::negative(-4)]
#[case::zero(0)]
#[case::maximum(i64::MAX - 7)]
fn runs_preserve_large_origins(#[case] first: i64) {
    let mut document = regular_document();
    document["meter"] = json!([0, 0]);
    document["beats"] = json!([[first, 0.25, 0.5, 8]]);
    let raw: RawBeatGrid = serde_json::from_value(document).expect("representable range");
    let (model, _) = round_trip(raw);
    assert_eq!(model.as_raw().beats[0].ordinal, first);
    assert_eq!(model.as_raw().beats[7].ordinal, first + 7);
}

#[kithara::test(native)]
fn runs_preserve_the_maximum_single_run_count() {
    let mut document = regular_document();
    document["dur"] = json!(0.0);
    document["beats"] = json!([[-4, 0.25, 0.5, u16::MAX]]);
    let raw: RawBeatGrid = serde_json::from_value(document).expect("bounded maximum count");
    let (model, encoded) = round_trip(raw);
    assert_eq!(model.as_raw().beats.len(), usize::from(u16::MAX));
    assert_eq!(encoded["beats"].as_array().map(Vec::len), Some(1));
}

#[kithara::test(native)]
fn a_long_contiguous_grid_splits_across_multiple_runs() {
    let beats = (0..=u16::MAX)
        .map(|index| GridBeat {
            at: 0.25 + f64::from(index),
            ordinal: i64::from(index),
        })
        .collect();
    let mut document = raw(beats);
    document.duration = None;
    let (model, encoded) = round_trip(document);
    assert_eq!(model.as_raw().beats.len(), usize::from(u16::MAX) + 1);
    let runs = encoded["beats"].as_array().expect("runs array");
    assert_eq!(runs.len(), 2);
    assert_eq!(runs[0][3], u16::MAX);
    assert_eq!(runs[1][3], 1);
}

#[kithara::test(native)]
fn a_positive_zero_origin_stays_a_single_run() {
    let times = [
        0.0,
        0.413507925,
        0.827015851,
        1.240523777,
        1.654031702,
        2.067539628,
        2.481047553,
        2.894555479,
        3.308063404,
        3.72157133,
        4.135079256,
        4.548587181,
        4.962095107,
        5.375603032,
        5.789110958,
        6.202618883,
    ];
    let beats = (0..16)
        .zip(times)
        .map(|(ordinal, at)| GridBeat {
            at,
            ordinal: i64::from(ordinal),
        })
        .collect();
    let mut document = raw(beats);
    document.bpm = 145.1;
    let (model, encoded) = round_trip(document);
    assert_eq!(model.as_raw().beats[0].at.to_bits(), 0.0_f64.to_bits());
    assert_eq!(encoded["beats"].as_array().map(Vec::len), Some(1));
}

#[kithara::test(native)]
fn arbitrary_subnanosecond_times_stay_single_beat_runs_and_exact() {
    let start = 0.123_456_789_123_456_78_f64;
    let beats = (0..8_i32)
        .map(|index| GridBeat {
            at: start + f64::from(index) * 0.000_000_000_1,
            ordinal: i64::from(index),
        })
        .collect();
    let (_, encoded) = round_trip(raw(beats));
    let runs = encoded["beats"].as_array().expect("runs array");
    assert_eq!(runs.len(), 8);
    assert!(runs.iter().all(|run| run[3] == 1 && run[2] == 0.0));
}

#[kithara::test(native)]
fn a_native_grid_excerpt_keeps_every_published_bit() {
    let fixture = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/benches/fixtures/rounded_grid.json"
    ));
    let document: RawBeatGrid = serde_json::from_str(fixture).expect("native grid excerpt");
    assert_eq!(document.beats.len(), 128);
    for beat in &document.beats {
        let at = (beat.at * 1e9).round() / 1e9;
        assert_eq!(at.to_bits(), beat.at.to_bits());
    }
    let (model, encoded) = round_trip(document);
    assert_eq!(model.geometry().downbeats().len(), 32);
    assert_eq!(encoded["beats"].as_array().map(Vec::len), Some(4));
}

#[kithara::test(native)]
fn single_beat_runs_preserve_every_finite_time_scale() {
    let times = [
        -0.0,
        f64::from_bits(1),
        f64::MIN_POSITIVE,
        1e-100,
        0.123_456_789_123_456_78,
        1e100,
        f64::MAX.next_down(),
        f64::MAX,
    ];
    let beats = (0..8_i32)
        .zip(times)
        .map(|(ordinal, at)| GridBeat {
            at,
            ordinal: i64::from(ordinal),
        })
        .collect();
    let mut document = raw(beats);
    document.duration = None;
    let (_, encoded) = round_trip(document);
    let runs = encoded["beats"].as_array().expect("runs array");
    assert_eq!(runs.len(), 8);
    assert!(runs.iter().all(|run| run[3] == 1));
}

#[kithara::test(native)]
fn multi_tempo_intervals_and_seams_compress_without_changing_source_grid() {
    let beats = (0..32_i32)
        .map(|index| {
            let at = if index < 16 {
                0.25 + f64::from(index) * 0.5
            } else {
                8.25 + f64::from(index - 16) * 0.4
            };
            GridBeat {
                // Published grids are nanosecond-rounded; raw f64 sums like
                // 13.850000000000001 are not.
                at: (at * consts::NANOS_PER_SECOND).round() / consts::NANOS_PER_SECOND,
                ordinal: i64::from(index),
            }
        })
        .collect();
    let document = raw(beats);
    let before = BeatGridModel::try_from(document.clone()).expect("two source tempos");
    let (after, encoded) = round_trip(document);
    assert_eq!(encoded["beats"].as_array().map(Vec::len), Some(2));
    let rate = NonZeroU32::new(48_000).expect("sample rate");
    let a = SourceGrid::new(before.geometry(), rate, Some(48_000 * 60), true).expect("source");
    let b = SourceGrid::new(after.geometry(), rate, Some(48_000 * 60), true).expect("source");
    for frame in [0.0, 12_000.0, 395_999.0, 396_000.0, 396_001.0, 415_200.0] {
        assert_eq!(a.interval_at_frame(frame), b.interval_at_frame(frame));
        assert_eq!(a.beat_at_frame(frame), b.beat_at_frame(frame));
        assert_eq!(a.bpm_at_frame(frame), b.bpm_at_frame(frame));
        let beat = a.beat_at_frame(frame).expect("covered frame");
        assert_eq!(a.frame_at_beat(beat), b.frame_at_beat(beat));
    }
}
