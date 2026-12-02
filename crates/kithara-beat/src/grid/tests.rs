use std::num::NonZeroU16;

use kithara_sync::Meter;
use kithara_test_utils::kithara;

use super::{BeatGridError, BeatGridModel, BeatGridState, GridBeat, RawBeatGrid, SCHEMA_VERSION};
use crate::consts;

fn beat(ordinal: i16) -> GridBeat {
    GridBeat {
        at: consts::ORIGIN + f64::from(ordinal) * consts::PERIOD,
        ordinal: i64::from(ordinal),
    }
}

pub(super) fn raw(beats: Vec<GridBeat>) -> RawBeatGrid {
    RawBeatGrid {
        beats,
        state: BeatGridState::Provisional,
        duration: Some(60.0),
        meter: None,
        model_id: "track-42".to_owned(),
        bpm: consts::BPM,
        schema_version: SCHEMA_VERSION,
        revision: 1,
    }
}

#[kithara::test(native)]
#[case::dense(false)]
#[case::sparse(true)]
fn a_rounded_grid_uses_compact_json_without_changing_any_beat(#[case] sparse: bool) {
    let period = 60.0 / 145.1;
    let beats: Vec<GridBeat> = (0..800_i32)
        .filter(|index| !sparse || index % 29 != 13)
        .map(|index| GridBeat {
            at: ((1.234_567_891_23 + f64::from(index) * period) * 1e9).round() / 1e9,
            ordinal: i64::from(index) - 4,
        })
        .collect();
    let mut document = raw(beats);
    document.bpm = 145.1;
    document.duration = Some(500.0);
    document.meter = Some(Meter {
        beats_per_bar: NonZeroU16::new(4).expect("nonzero bar length"),
        origin_beat_ordinal: -4,
    });
    let model = BeatGridModel::try_from(document).expect("rounded fixture is valid");
    let bytes = serde_json::to_vec(&model).expect("grid serializes");
    let json = std::str::from_utf8(&bytes).expect("utf-8 JSON");
    let encoded: serde_json::Value = serde_json::from_slice(&bytes).expect("encoded JSON");

    assert_eq!(encoded["v"], 1);
    assert_eq!(encoded["meter"], serde_json::json!([4, -4]));
    assert_eq!(encoded["dur"], 500.0);
    assert!(
        encoded
            .as_object()
            .expect("document object")
            .keys()
            .all(|key| key.len() <= 5),
        "all top-level keys must remain short: {json}"
    );
    assert!(
        !json.contains("null"),
        "wire format must not contain nulls: {json}"
    );
    let expected_runs = if sparse { 29 } else { 1 };
    assert_eq!(
        encoded["beats"].as_array().map(Vec::len),
        Some(expected_runs),
        "expected compact tuple runs in {json}"
    );

    let restored: BeatGridModel = serde_json::from_slice(&bytes).expect("owning reader");
    assert_eq!(restored, model);
    for (before, after) in model.as_raw().beats.iter().zip(&restored.as_raw().beats) {
        assert_eq!(before.at.to_bits(), after.at.to_bits());
        assert_eq!(before.ordinal, after.ordinal);
    }
    assert_eq!(
        model.geometry().downbeats(),
        restored.geometry().downbeats()
    );
    assert!(bytes.len() < model.as_raw().beats.len() * 8);
}

fn rejects(raw: RawBeatGrid) -> BeatGridError {
    BeatGridModel::try_from(raw).expect_err("the document contradicts itself")
}

/// The published example is the contract, field for field.
#[kithara::test(native)]
fn the_documented_example_parses_into_the_grid_it_shows() {
    let document = r#"{
      "v": 1,
      "state": "provisional",
      "model": "track-42",
      "rev": 1,
      "bpm": 120.0,
      "dur": 60.0,
      "meter": [4, 0],
      "beats": [
        [0, 0.25, 0.5, 2],
        [60, 30.25, 0.0, 1]
      ]
    }"#;

    let model: BeatGridModel = serde_json::from_str(document).expect("the example is a grid");

    assert_eq!(model.as_raw().model_id, "track-42");
    assert_eq!(model.as_raw().revision, 1);
    assert_eq!(model.as_raw().state, BeatGridState::Provisional);
    assert_eq!(model.as_raw().duration, Some(60.0));
    assert_eq!(model.as_raw().bpm, consts::BPM);
    assert_eq!(
        model
            .as_raw()
            .beats
            .iter()
            .map(|beat| beat.ordinal)
            .collect::<Vec<_>>(),
        [0, 1, 60],
        "the ordinal is the beat's own number, not its place in the list"
    );
    assert_eq!(
        model.as_raw().meter.map(|meter| meter.beats_per_bar.get()),
        Some(4)
    );
    assert_eq!(
        model
            .geometry()
            .downbeats()
            .iter()
            .map(|beat| beat.ordinal)
            .collect::<Vec<_>>(),
        [0, 60]
    );
}

/// A server document reaches a validated grid only through the checks.
#[kithara::test(native)]
fn a_document_that_contradicts_itself_never_deserializes_into_a_grid() {
    let document = r#"{
      "v": 1, "state": "final", "model": "track-42", "rev": 0,
      "bpm": 120.0, "dur": 60.0, "meter": [0, 0],
      "beats": [[1, 1.0, 0.0, 1], [2, 0.5, 0.0, 1]]
    }"#;

    assert!(
        serde_json::from_str::<BeatGridModel>(document).is_err(),
        "plain deserialization must not walk past the conversion"
    );
}

#[kithara::test(native)]
fn a_grid_round_trips_through_its_own_serialization() {
    let mut document = raw(vec![beat(0), beat(1), beat(60)]);
    document.meter = Some(Meter {
        beats_per_bar: NonZeroU16::new(4).expect("nonzero bar length"),
        origin_beat_ordinal: 0,
    });
    let model = BeatGridModel::try_from(document).expect("a grid with derived downbeats");

    let json = serde_json::to_string(&model).expect("a grid serializes");
    let back: BeatGridModel = serde_json::from_str(&json).expect("its own output is a grid");

    assert_eq!(back, model);
    assert!(!json.contains("null"), "no null values on wire: {json}");
    assert!(
        !json.contains("confidence"),
        "confidence stays off the wire: {json}"
    );
    assert!(
        !json.contains("downbeats"),
        "downbeats are derived from meter rather than carried on wire: {json}"
    );
}

#[kithara::test(native)]
fn an_unknown_length_encodes_as_zero_and_round_trips_to_none() {
    let mut document = raw(vec![beat(0), beat(1)]);
    document.duration = None;

    let model = BeatGridModel::try_from(document).expect("a grid may outlive a known length");
    let json = serde_json::to_string(&model).expect("a grid serializes");
    let encoded: serde_json::Value = serde_json::from_str(&json).expect("valid JSON");
    let restored: BeatGridModel = serde_json::from_str(&json).expect("round trips back");

    assert_eq!(encoded["dur"], 0.0);
    assert_eq!(restored.as_raw().duration, None);

    for invalid in [0.0, -1.0] {
        let mut bad = raw(Vec::new());
        bad.duration = Some(invalid);
        assert!(matches!(rejects(bad), BeatGridError::Time { .. }));
    }
}

/// BPM alone is a capability, and the smallest one a producer can publish.
#[kithara::test(native)]
fn a_tempo_with_no_markers_is_a_grid() {
    let mut document = raw(Vec::new());
    document.duration = None;

    let model = BeatGridModel::try_from(document).expect("a tempo is a claim on its own");

    assert_eq!(model.as_raw().bpm, consts::BPM);
    assert!(model.as_raw().beats.is_empty());
}

/// A grid that begins or ends mid-track keeps the ordinals of its own beats.
#[kithara::test(native)]
fn islands_keep_their_ordinals_across_the_gap_between_them() {
    let model = BeatGridModel::try_from(raw(vec![beat(-4), beat(-3), beat(80), beat(81)]))
        .expect("two islands of a single grid");

    assert_eq!(
        model
            .as_raw()
            .beats
            .iter()
            .map(|beat| beat.ordinal)
            .collect::<Vec<_>>(),
        [-4, -3, 80, 81],
        "the gap costs no ordinals and the head reaches back before the origin"
    );
}

#[kithara::test(native)]
fn a_tempo_no_detector_could_have_measured_is_refused() {
    for bpm in [0.0, -120.0, f64::NAN, f64::INFINITY] {
        let mut document = raw(Vec::new());
        document.bpm = bpm;
        assert!(
            matches!(rejects(document), BeatGridError::Bpm { .. }),
            "{bpm} was accepted as a tempo"
        );
    }
}

#[kithara::test(native)]
fn a_marker_outside_the_media_timeline_is_refused() {
    for at in [f64::NAN, f64::INFINITY, -0.5] {
        let mut mark = beat(1);
        mark.at = at;
        assert!(
            matches!(rejects(raw(vec![mark])), BeatGridError::Time { .. }),
            "{at} s was accepted as a position"
        );
    }

    let mut past = beat(1);
    past.at = 60.5;
    assert!(matches!(
        rejects(raw(vec![past])),
        BeatGridError::PastDuration { .. }
    ));
}

#[kithara::test(native)]
fn markers_that_do_not_advance_are_refused() {
    let repeated_time = vec![
        beat(0),
        GridBeat {
            ordinal: 1,
            ..beat(0)
        },
    ];
    assert!(matches!(
        rejects(raw(repeated_time)),
        BeatGridError::Order { .. }
    ));

    let repeated_ordinal = vec![
        beat(0),
        GridBeat {
            ordinal: 0,
            ..beat(1)
        },
    ];
    assert!(matches!(
        rejects(raw(repeated_ordinal)),
        BeatGridError::Order { .. }
    ));
}

#[kithara::test(native)]
fn a_document_from_another_schema_is_refused() {
    let mut document = raw(Vec::new());
    document.schema_version = SCHEMA_VERSION + 1;
    assert!(matches!(rejects(document), BeatGridError::Schema { .. }));

    let mut nameless = raw(Vec::new());
    nameless.model_id = String::new();
    assert!(matches!(rejects(nameless), BeatGridError::ModelId));
}

#[kithara::test]
fn checked_geometry_preserves_the_wire_beats_meter_and_tempo() {
    let raw = RawBeatGrid {
        meter: Some(Meter {
            beats_per_bar: NonZeroU16::new(4).expect("meter"),
            origin_beat_ordinal: 0,
        }),
        ..raw((0..8).map(beat).collect())
    };
    let model = BeatGridModel::try_from(raw.clone()).expect("checked wire geometry");
    assert_eq!(model.geometry().bpm(), raw.bpm);
    assert_eq!(model.geometry().meter(), raw.meter);
    assert_eq!(model.geometry().duration(), raw.duration);
    let beats: Vec<_> = model
        .geometry()
        .beats()
        .iter()
        .map(|beat| (beat.at, beat.ordinal))
        .collect();
    let downbeats: Vec<_> = model
        .geometry()
        .downbeats()
        .iter()
        .map(|beat| (beat.at, beat.ordinal))
        .collect();
    assert_eq!(
        beats,
        raw.beats
            .iter()
            .map(|beat| (beat.at, beat.ordinal))
            .collect::<Vec<_>>()
    );
    assert_eq!(downbeats, vec![(beat(0).at, 0), (beat(4).at, 4)]);
    let restored: RawBeatGrid = model.into();
    assert_eq!(restored, raw);
}
