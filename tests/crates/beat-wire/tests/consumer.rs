use kithara_beat::{BeatGridModel, BeatGridState, GridBeat, RawBeatGrid, SCHEMA_VERSION};
use kithara_test_utils::kithara;

fn assert_number(text: &str, expected: u64) {
    let actual: f64 = serde_json::from_str(text).expect("JSON number");
    eprintln!(
        "number={text} expected={expected:016x} actual={:016x}",
        actual.to_bits()
    );
    assert_eq!(actual.to_bits(), expected);
}

#[kithara::test(native)]
fn bpm_is_correctly_rounded_without_fixture_feature_unification() {
    assert_number("126.41862205356769", 0x405f_9aca_b427_5d49);
}

#[kithara::test(native)]
fn phase_is_correctly_rounded_without_fixture_feature_unification() {
    assert_number("0.9224475931693281", 0x3fed_84b0_d09d_f52a);
}

#[kithara::test(native)]
fn point_is_correctly_rounded_without_fixture_feature_unification() {
    assert_number("95.26375717042679", 0x4057_d0e1_65c1_4463);
}

fn raw(bpm: f64, start: f64, step: f64, count: u32) -> RawBeatGrid {
    assert_eq!(SCHEMA_VERSION, 1);
    RawBeatGrid {
        bpm,
        state: BeatGridState::Final,
        duration: None,
        meter: None,
        model_id: "data-only-consumer".to_owned(),
        beats: (0..count)
            .map(|ordinal| GridBeat {
                at: start + f64::from(ordinal) * step,
                ordinal: i64::from(ordinal),
            })
            .collect(),
        schema_version: SCHEMA_VERSION,
        revision: 1,
    }
}

fn model(bpm: f64, start: f64, step: f64) -> BeatGridModel {
    BeatGridModel::try_from(raw(bpm, start, step, 8)).expect("finite consumer grid")
}

#[kithara::test(native)]
#[case::raw_writer(true)]
#[case::validated_model(false)]
fn wire_limit_applies_to_models_and_writers(#[case] writer: bool) {
    let allowed = raw(120.0, 0.25, 0.5, 262_144);
    if writer {
        let bytes = serde_json::to_vec(&allowed).expect("wire limit itself is writable");
        let back: BeatGridModel = serde_json::from_slice(&bytes).expect("own reader accepts limit");
        assert_eq!(back.as_raw().beats.len(), 262_144);
    } else {
        assert!(BeatGridModel::try_from(allowed).is_ok());
    }
    let denied = raw(120.0, 0.25, 0.5, 262_145);
    let rejected = if writer {
        serde_json::to_vec(&denied).is_err()
    } else {
        BeatGridModel::try_from(denied).is_err()
    };
    assert!(
        rejected,
        "the wire count limit must also constrain its writer and validated model"
    );
}

#[kithara::test(native)]
#[case::raw(false)]
#[case::validated(true)]
fn wire_document_requires_an_object(#[case] validated: bool) {
    let positional = serde_json::json!([[0, 0], "final", "track", [], 120.0, 0.0, 1, 1]);
    let rejected = if validated {
        serde_json::from_value::<BeatGridModel>(positional).is_err()
    } else {
        serde_json::from_value::<RawBeatGrid>(positional).is_err()
    };
    assert!(rejected, "the wire document must be an object");
}

#[kithara::test(native)]
fn extreme_meter_origin_does_not_invent_bar_lines() {
    let document = serde_json::json!({
        "v": 1, "state": "final", "model": "extreme-meter", "rev": 1,
        "bpm": 120.0, "dur": 0.0, "meter": [4, i64::MAX],
        "beats": [[i64::MIN, 0.25, 0.5, 4]]
    });
    let model: BeatGridModel = serde_json::from_value(document).expect("representable ordinals");
    let bars: Vec<_> = model
        .geometry()
        .downbeats()
        .iter()
        .map(|beat| beat.ordinal)
        .collect();
    assert_eq!(bars, [i64::MIN + 3]);
}

#[kithara::test(native)]
fn a_data_only_consumer_preserves_bpm_and_point_bits() {
    let before = model(
        f64::from_bits(0x405f_9aca_b427_5d49),
        f64::from_bits(0x4057_d0e1_65c1_4463),
        0.125,
    );
    let wire = serde_json::to_vec(&before).expect("owning writer");
    let after: BeatGridModel = serde_json::from_slice(&wire).expect("owning reader");
    assert_eq!(before.as_raw().bpm.to_bits(), after.as_raw().bpm.to_bits());
    for (a, b) in before.as_raw().beats.iter().zip(&after.as_raw().beats) {
        assert_eq!(a.at.to_bits(), b.at.to_bits());
    }
}

#[kithara::test(native)]
fn a_document_rejects_unknown_legacy_fields() {
    let before = model(120.0, 0.25, 0.5);
    for (field, extra) in [
        ("downbeats", serde_json::json!([])),
        ("schema_version", serde_json::json!(1)),
    ] {
        let mut wire = serde_json::to_value(&before).expect("owning writer");
        wire.as_object_mut()
            .expect("wire document")
            .insert(field.to_owned(), extra);
        assert!(
            serde_json::from_value::<RawBeatGrid>(wire).is_err(),
            "{field}"
        );
    }
}

#[kithara::test(native)]
fn a_regular_document_encodes_as_one_tuple_with_idempotent_round_trip() {
    let before = model(120.0, 0.25, 0.5);
    let first = serde_json::to_vec(&before).expect("owning writer");
    let value: serde_json::Value = serde_json::from_slice(&first).expect("document");
    assert_eq!(value["v"], 1);
    assert_eq!(value["beats"].as_array().map(Vec::len), Some(1));
    let after: BeatGridModel = serde_json::from_slice(&first).expect("owning reader");
    assert_eq!(before, after);
    assert_eq!(first, serde_json::to_vec(&after).expect("canonical writer"));
}
