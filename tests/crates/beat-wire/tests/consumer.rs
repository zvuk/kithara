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

fn model(bpm: f64, start: f64, step: f64) -> BeatGridModel {
    BeatGridModel::try_from(RawBeatGrid {
        state: BeatGridState::Final,
        duration: None,
        meter: None,
        model_id: "data-only-consumer".to_owned(),
        beats: (0..8)
            .map(|ordinal| GridBeat {
                confidence: None,
                at: start + f64::from(ordinal) * step,
                ordinal: i64::from(ordinal),
            })
            .collect(),
        downbeats: Vec::new(),
        bpm,
        schema_version: SCHEMA_VERSION,
        revision: 1,
    })
    .expect("finite consumer grid")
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
fn a_regular_document_cannot_supply_an_independent_period() {
    let before = model(120.0, 0.25, 0.5);
    let mut wire = serde_json::to_value(before).expect("owning writer");
    let regular = wire["beats"]["regular"]
        .as_object_mut()
        .expect("regular law");
    regular.insert("period".to_owned(), serde_json::json!(0.4));
    assert!(serde_json::from_value::<RawBeatGrid>(wire).is_err());
}

#[kithara::test(native)]
fn a_regular_document_has_one_tempo_and_an_idempotent_round_trip() {
    let before = model(120.0, 0.25, 0.5);
    let first = serde_json::to_vec(&before).expect("owning writer");
    let value: serde_json::Value = serde_json::from_slice(&first).expect("document");
    assert!(value["beats"]["regular"].get("period").is_none());
    let after: BeatGridModel = serde_json::from_slice(&first).expect("owning reader");
    assert_eq!(before, after);
    assert_eq!(first, serde_json::to_vec(&after).expect("canonical writer"));
}
