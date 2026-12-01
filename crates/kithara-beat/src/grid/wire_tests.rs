use std::num::NonZeroU32;

use kithara_sync::SourceGrid;
use kithara_test_utils::kithara;
use serde_json::{Value, json};

use super::{BeatGridError, BeatGridModel, GridBeat, RawBeatGrid, SCHEMA_VERSION, tests::raw};

fn regular_document() -> Value {
    json!({
        "schema_version": SCHEMA_VERSION,
        "state": "final",
        "model_id": "regular-wire",
        "revision": 7,
        "duration": 60.0,
        "bpm": 120.0,
        "beats": {"regular": {
            "phase": 0.25,
            "ordinals": {"first": -4, "count": 8},
            "confidence": [null, 0.75, null, 0.5, 1.0, null, 0.25, null]
        }},
        "downbeats": [
            {"at": 0.25, "beat_ordinal": -4},
            {"at": 2.25, "beat_ordinal": 0, "confidence": 1.0}
        ],
        "meter": {"beats_per_bar": 4, "origin_beat_ordinal": -4}
    })
}

fn round_trip(document: RawBeatGrid) -> (BeatGridModel, Value) {
    let before = BeatGridModel::try_from(document).expect("fixture geometry");
    let bytes = serde_json::to_vec(&before).expect("owning encoder");
    let encoded: Value = serde_json::from_slice(&bytes).expect("JSON output");
    let after: BeatGridModel = serde_json::from_slice(&bytes).expect("owning decoder");
    assert_eq!(before, after);
    for (a, b) in before.as_raw().beats.iter().zip(&after.as_raw().beats) {
        assert_eq!(a.at.to_bits(), b.at.to_bits());
        assert_eq!(a.ordinal, b.ordinal);
        assert_eq!(
            a.confidence.map(f32::to_bits),
            b.confidence.map(f32::to_bits)
        );
    }
    for (a, b) in before
        .as_raw()
        .downbeats
        .iter()
        .zip(&after.as_raw().downbeats)
    {
        assert_eq!(a.at.to_bits(), b.at.to_bits());
        assert_eq!(
            a.confidence.map(f32::to_bits),
            b.confidence.map(f32::to_bits)
        );
    }
    (after, encoded)
}

#[kithara::test(native)]
fn counted_timing_keeps_meter_downbeats_and_missing_confidence() {
    let input: RawBeatGrid = serde_json::from_value(regular_document()).expect("regular wire");
    let (model, encoded) = round_trip(input);
    assert_eq!(model.as_raw().beats.len(), 8);
    assert_eq!(model.as_raw().beats[0].ordinal, -4);
    assert_eq!(model.as_raw().beats[7].ordinal, 3);
    assert_eq!(model.as_raw().beats[0].confidence, None);
    assert_eq!(model.as_raw().beats[1].confidence, Some(0.75));
    assert_eq!(model.as_raw().downbeats[1].beat_ordinal, 0);
    assert_eq!(encoded["beats"]["regular"]["ordinals"]["count"], 8);
}

#[kithara::test(native)]
fn regular_confidence_is_required_even_when_every_entry_is_absent() {
    let mut input = regular_document();
    input["beats"]["regular"]["confidence"] = json!(vec![None::<f32>; 8]);
    let raw: RawBeatGrid = serde_json::from_value(input.clone()).expect("absent observations");
    let (model, encoded) = round_trip(raw);
    assert!(
        model
            .as_raw()
            .beats
            .iter()
            .all(|beat| beat.confidence.is_none())
    );
    assert_eq!(
        encoded["beats"]["regular"]["confidence"]
            .as_array()
            .map(Vec::len),
        Some(8)
    );

    input["beats"]["regular"]
        .as_object_mut()
        .expect("regular map")
        .remove("confidence");
    assert!(serde_json::from_value::<RawBeatGrid>(input).is_err());
}

#[kithara::test(native)]
#[case::zero_count("/beats/regular/ordinals/count", json!(0))]
#[case::oversized_count("/beats/regular/ordinals/count", json!(65_536))]
#[case::negative_count("/beats/regular/ordinals/count", json!(-1))]
#[case::overflowing_origin("/beats/regular/ordinals/first", json!(i64::MAX))]
#[case::short_confidence("/beats/regular/confidence", json!([null]))]
#[case::zero_bpm("/bpm", json!(0.0))]
#[case::negative_bpm("/bpm", json!(-0.5))]
#[case::overflowing_period("/bpm", json!(f64::MIN_POSITIVE))]
#[case::overflowing_phase("/beats/regular/phase", json!(f64::MAX))]
#[case::independent_period("/beats/regular/period", json!(0.4))]
#[case::empty_ordinals("/beats/regular/ordinals", json!([]))]
#[case::repeated_ordinal("/beats/regular/ordinals", json!([-4, -3, -2, -1, 0, 1, 2, 2]))]
#[case::inexact_offset("/beats/regular/ordinals", json!([0, 1, 2, 3, 4, 5, 6, 9_007_199_254_740_993_i64]))]
#[case::overflowing_offset("/beats/regular/ordinals", json!([i64::MIN, -6, -5, -4, -3, -2, -1, i64::MAX]))]
fn malformed_laws_counts_and_ordinal_arithmetic_are_rejected(
    #[case] path: &str,
    #[case] value: Value,
) {
    let mut document = regular_document();
    if path == "/beats/regular/period" {
        document["beats"]["regular"]
            .as_object_mut()
            .expect("law")
            .insert("period".to_owned(), value);
    } else {
        *document.pointer_mut(path).expect("fixture path") = value;
    }
    assert!(
        serde_json::from_value::<RawBeatGrid>(document).is_err(),
        "{path}"
    );
}

#[kithara::test(native)]
fn a_large_declared_count_requires_its_actual_confidence_entries() {
    let mut document = regular_document();
    document["beats"]["regular"]["ordinals"]["count"] = json!(65_535);
    let error = serde_json::from_value::<RawBeatGrid>(document).expect_err("short sidecar");
    assert!(error.to_string().contains("confidence length"));
}

#[kithara::test(native)]
#[case::unknown_field("junk", json!(1), "unknown field")]
#[case::zero_count("count", json!(0), "nonzero u16")]
fn counted_ordinals_report_their_invalid_field(
    #[case] field: &str,
    #[case] value: Value,
    #[case] diagnostic: &str,
) {
    let mut document = regular_document();
    document["beats"]["regular"]["ordinals"]
        .as_object_mut()
        .expect("counted ordinals")
        .insert(field.to_owned(), value);
    let error = serde_json::from_value::<RawBeatGrid>(document).expect_err("invalid counted form");
    assert!(error.to_string().contains(diagnostic), "{error}");
}

#[kithara::test(native)]
#[case::invalid_confidence("/beats/regular/confidence/1", json!(1.5))]
#[case::contradictory_downbeat("/downbeats/0/at", json!(0.26))]
#[case::past_duration("/duration", json!(0.5))]
#[case::negative_time("/beats/regular/phase", json!(-10.0))]
fn decoded_regular_timing_still_passes_common_domain_validation(
    #[case] path: &str,
    #[case] value: Value,
) {
    let mut document = regular_document();
    *document.pointer_mut(path).expect("fixture path") = value;
    let raw: RawBeatGrid = serde_json::from_value(document).expect("valid wire structure");
    assert!(BeatGridModel::try_from(raw).is_err(), "{path}");
}

#[kithara::test(native)]
fn an_old_schema_is_not_reinterpreted_as_current_geometry() {
    let mut document = regular_document();
    document["schema_version"] = json!(1);
    let raw: RawBeatGrid = serde_json::from_value(document).expect("wire structure");
    assert!(matches!(
        BeatGridModel::try_from(raw),
        Err(BeatGridError::Schema {
            expected: 2,
            found: 1
        })
    ));
}

#[kithara::test(native)]
#[case::minimum(i64::MIN)]
#[case::negative(-4)]
#[case::zero(0)]
#[case::maximum(i64::MAX - 7)]
fn counted_ordinals_preserve_large_origins(#[case] first: i64) {
    let mut document = regular_document();
    document["beats"]["regular"]["ordinals"]["first"] = json!(first);
    document.as_object_mut().expect("document").remove("meter");
    document["downbeats"] = json!([]);
    let raw: RawBeatGrid = serde_json::from_value(document).expect("representable range");
    let (model, _) = round_trip(raw);
    assert_eq!(model.as_raw().beats[0].ordinal, first);
    assert_eq!(model.as_raw().beats[7].ordinal, first + 7);
}

#[kithara::test(native)]
fn counted_timing_preserves_the_maximum_count() {
    let mut document = regular_document();
    document["beats"]["regular"]["ordinals"]["count"] = json!(u16::MAX);
    document["beats"]["regular"]["confidence"] = json!(vec![None::<f32>; usize::from(u16::MAX)]);
    document
        .as_object_mut()
        .expect("document")
        .remove("duration");
    let raw: RawBeatGrid = serde_json::from_value(document).expect("bounded maximum count");
    let (model, _) = round_trip(raw);
    assert_eq!(model.as_raw().beats.len(), usize::from(u16::MAX));
}

#[kithara::test(native)]
fn a_long_sparse_grid_uses_listed_regular_ordinals() {
    let beats = (0..=u16::MAX)
        .map(|index| {
            let ordinal = i64::from(index) * 2;
            GridBeat {
                at: 0.25 + f64::from(index),
                ordinal,
                confidence: None,
            }
        })
        .collect();
    let mut document = raw(beats, Vec::new());
    document.duration = None;
    let (model, encoded) = round_trip(document);
    assert_eq!(model.as_raw().beats.len(), usize::from(u16::MAX) + 1);
    assert!(encoded["beats"]["regular"]["ordinals"].is_array());
}

#[kithara::test(native)]
fn a_positive_zero_origin_does_not_force_explicit_points() {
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
            confidence: None,
        })
        .collect();
    let mut document = raw(beats, Vec::new());
    document.bpm = 145.1;
    let (model, encoded) = round_trip(document);
    assert_eq!(model.as_raw().beats[0].at.to_bits(), 0.0_f64.to_bits());
    assert!(encoded["beats"]["regular"].is_object());
}

#[kithara::test(native)]
fn arbitrary_subnanosecond_times_stay_explicit_and_exact() {
    let start = 0.123_456_789_123_456_78_f64;
    let beats = (0..8_i32)
        .map(|index| GridBeat {
            at: start + f64::from(index) * 0.000_000_000_1,
            ordinal: i64::from(index),
            confidence: None,
        })
        .collect();
    let (_, encoded) = round_trip(raw(beats, Vec::new()));
    assert!(encoded["beats"]["points"].is_array());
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
    let (_, encoded) = round_trip(document);
    assert!(encoded["beats"]["regular"].is_object());
}

#[kithara::test(native)]
fn explicit_transport_preserves_every_finite_time_scale() {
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
            confidence: None,
        })
        .collect();
    let mut document = raw(beats, Vec::new());
    document.duration = None;
    let (_, encoded) = round_trip(document);
    assert!(encoded["beats"]["points"].is_array());
}

#[kithara::test(native)]
fn nonuniform_native_intervals_and_seams_do_not_change_after_transport() {
    let beats = (0..32_i32)
        .map(|index| GridBeat {
            at: if index < 16 {
                0.25 + f64::from(index) * 0.5
            } else {
                8.25 + f64::from(index - 16) * 0.4
            },
            ordinal: i64::from(index),
            confidence: Some(0.5),
        })
        .collect();
    let document = raw(beats, Vec::new());
    let before = BeatGridModel::try_from(document.clone()).expect("two source tempos");
    let (after, encoded) = round_trip(document);
    assert!(encoded["beats"]["points"].is_array());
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
