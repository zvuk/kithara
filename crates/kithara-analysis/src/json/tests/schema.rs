use std::num::NonZeroU32;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use kithara_test_utils::kithara;
use serde_json::{Value, json};

use crate::{AnalysisJsonError, JsonFields, MAX_BUCKETS, TrackAnalysis, consts::MAX_ENERGY_FRAMES};

fn bundle() -> Value {
    json!({
        "v": 1, "id": "test", "sr": 100, "origin": 0.0, "dur": 4.0,
        "extent": 400, "complete": true,
        "grid": {"v":1, "state":"final", "model":"test", "rev":1, "bpm":120.0,
            "dur":4.0, "meter":[4,0], "beats":[[0,0.25,0.5,8]]},
        "beat_confidence": 0.75,
        "key": {"camelot":"8A", "strength":0.5},
        "energy": {"step_frames":200, "db_min":-72.0, "db_max":0.0,
            "count":2, "data":STANDARD.encode([1,2,3,4,5,6,7,8,9,10])},
        "loudness": {"lufs":-8.5, "true_peak_dbtp":-0.5, "lra":5.0},
        "bounds": {"first_sound":0.25, "last_sound":3.5, "threshold_dbfs":-48.0},
        "waveform": {"span_frames":200, "count":2,
            "data":STANDARD.encode([1,2,3,4,5,6,7,8,9,10,11,12,13,14,15,16])},
        "tags":{"energy":"test-map"}
    })
}

fn round_trip(value: &Value) -> TrackAnalysis<Option<NonZeroU32>> {
    let snapshot = TrackAnalysis::from_json(&value.to_string()).expect("valid document");
    let encoded = snapshot.to_json(JsonFields::all()).expect("compact JSON");
    assert!(!encoded.contains("null"));
    assert_eq!(
        serde_json::from_str::<Value>(&encoded).expect("JSON"),
        *value
    );
    snapshot
}

#[kithara::test]
fn subsets_preserve_exact_field_presence_and_planar_order() {
    round_trip(&json!({"v":1, "origin":0.00000000025}));
    let mut full = bundle();
    let snapshot = round_trip(&full);
    assert_eq!(snapshot.source_sample_rate(), NonZeroU32::new(100));
    assert_eq!(
        snapshot.energy().expect("map").samples()[0],
        [1, 3, 5, 7, 9, 0]
    );
    assert_eq!(
        snapshot.waveform().expect("waveform").quantized_buckets()[1],
        [2, 4, 6, 8, 10, 12, 14, 16]
    );
    assert_eq!(
        snapshot.active_bounds().expect("bounds").last_sound_frame(),
        350
    );
    assert_eq!(snapshot.fingerprint().energy(), Some("test-map"));
    full.as_object_mut().expect("object").remove("waveform");
    round_trip(&full);
    round_trip(&json!({"v":1,"sr":100,"energy":full["energy"]}));
    round_trip(&json!({"v":1,"grid":full["grid"]}));
    let key = round_trip(&json!({"v":1,"key":{"camelot":"12B"}}));
    assert_eq!(key.musical_key().expect("key").camelot(), "12B");
    let timed = round_trip(&json!({
        "v":1,"grid":full["grid"],"key":full["key"],
        "loudness":full["loudness"],"bounds":full["bounds"]
    }));
    assert_eq!(timed.source_sample_rate(), None);
    assert_eq!(timed.sound_bounds_seconds(), Some((0.25, 3.5, -48.0)));
    assert_eq!(timed.duration_seconds(), None);
    assert!(timed.active_bounds().is_none());
}

#[kithara::test]
fn gaps_stay_unmeasured() {
    let snapshot = round_trip(&json!({
        "v":1, "sr":100, "extent":400, "missing":[[0,200]], "complete":false,
        "energy":bundle()["energy"]
    }));
    assert_eq!(snapshot.missing(), vec![0..200]);
    let map = snapshot.energy().expect("energy");
    assert_eq!(map.coverage(), snapshot.coverage());
    assert_eq!(map.band_db(0, 0), None);
    assert!(map.band_db(0, 1).is_some());
}

#[kithara::test]
fn frame_fields_require_a_rate() {
    let mut value = bundle();
    value["missing"] = json!([]);
    for name in ["energy", "waveform", "extent", "missing"] {
        let input = json!({"v":1, (name):value[name]});
        assert!(
            TrackAnalysis::from_json(&input.to_string()).is_err(),
            "{name}"
        );
    }
}

#[kithara::test]
fn only_versioned_objects_with_known_non_null_fields_are_valid() {
    for input in [
        r#"{}"#,
        r#"{"v":1"#,
        r#"{"v":1}{}"#,
        r#"{"v":1,"v":1}"#,
        r#"{"v":1,"sr":0}"#,
        r#"{"v":1,"key":null}"#,
        r#"{"v":1,"key":["8A"]}"#,
        r#"{"v":1,"key":{"camelot":"9Z"}}"#,
        r#"{"v":1,"key":{"camelot":"8A","strength":null}}"#,
        r#"{"v":1,"key":{"camelot":"8A","strength":1.1}}"#,
        r#"{"v":1,"key":{"camelot":"8A","strength":1.00000001}}"#,
        r#"{"v":1,"key":{"camelot":"8A","strength":1e80}}"#,
        r#"{"v":1,"dur":-1.0}"#,
        r#"{"v":1,"origin":-0.5}"#,
        r#"{"v":1,"beat_confidence":-0.1}"#,
        r#"{"v":1,"beat_confidence":-1e-50}"#,
        r#"{"v":1,"beat_confidence":-1e-400}"#,
        r#"{"v":1,"beat_confidence":-0.0}"#,
        r#"{"v":1,"sr":1,"extent":10,"missing":[[3,5],[4,7]]}"#,
        r#"{"v":1,"sr":1,"extent":10,"missing":[[3,11]]}"#,
        r#"{"v":1,"sr":1,"extent":10,"complete":true,"missing":[[3,5]]}"#,
    ] {
        assert!(TrackAnalysis::from_json(input).is_err(), "{input}");
    }
    assert!(matches!(
        TrackAnalysis::from_json(r#"{"v":2}"#),
        Err(AnalysisJsonError::Version {
            expected: 1,
            found: 2
        })
    ));
    for path in [
        "",
        "/grid",
        "/key",
        "/energy",
        "/loudness",
        "/bounds",
        "/waveform",
        "/tags",
    ] {
        let mut value = bundle();
        value.pointer_mut(path).expect("object")["unknown"] = json!(1);
        assert!(
            TrackAnalysis::from_json(&value.to_string()).is_err(),
            "{path}"
        );
    }
}

#[kithara::test]
fn invalid_metrics_and_payloads_fail_before_publication() {
    for (path, bad) in [
        ("/beat_confidence", json!(1.1)),
        ("/bounds/first_sound", json!(3.75)),
        ("/loudness/lra", json!(-1.0)),
        ("/energy/db_min", json!(0.0)),
        ("/energy/step_frames", json!(0)),
        ("/energy/count", json!(MAX_ENERGY_FRAMES + 1)),
        ("/energy/data", json!(STANDARD.encode([0; 11]))),
        ("/energy/data", json!("!".repeat(16))),
        ("/waveform/count", json!(MAX_BUCKETS + 1)),
        ("/waveform/span_frames", json!(0)),
        ("/waveform/data", json!(STANDARD.encode([0; 15]))),
        ("/waveform/data", json!(STANDARD.encode([0; 18]))),
    ] {
        let mut value = bundle();
        *value.pointer_mut(path).expect("field") = bad;
        assert!(
            TrackAnalysis::from_json(&value.to_string()).is_err(),
            "{path}"
        );
    }
}

#[kithara::test]
fn excessive_counts_take_precedence_over_bad_data() {
    for (field, limit) in [("energy", MAX_ENERGY_FRAMES), ("waveform", MAX_BUCKETS)] {
        let mut input = bundle();
        input[field]["count"] = json!(limit + 1);
        input[field]["data"] = json!("!");
        assert!(matches!(
            TrackAnalysis::from_json(&input.to_string()),
            Err(AnalysisJsonError::TooLarge)
        ));
    }
}

#[kithara::test]
fn both_counts_are_checked_before_decoding_either_payload() {
    let mut input = bundle();
    input["energy"]["data"] = json!("!!!!!!!!!!!!!!==");
    input["waveform"]["count"] = json!(MAX_BUCKETS + 1);
    assert!(matches!(
        TrackAnalysis::from_json(&input.to_string()),
        Err(AnalysisJsonError::TooLarge)
    ));
    let oversized = format!(
        r#"{{"v":1,"sr":1,"energy":{{"step_frames":1,"db_min":-72,"db_max":0,"data":"","count":{}}}}}"#,
        "9".repeat(1_000_000)
    );
    assert!(matches!(
        TrackAnalysis::from_json(&oversized),
        Err(AnalysisJsonError::Invalid("count"))
    ));
}

#[kithara::test]
fn delivered_energy_cannot_claim_a_native_layout() {
    let input = round_trip(&json!({"v":1,"sr":100,"energy":bundle()["energy"]}));
    let energy = input.energy().expect("map");
    assert_eq!(energy.channel_layout(), None);
    assert!(energy.band_db(0, 0).is_some());
    let native = TrackAnalysis::builder()
        .source_sample_rate(energy.sample_rate())
        .revision(1)
        .token("foreign".into())
        .energy(energy.clone())
        .coverage(input.coverage().clone())
        .build();
    assert!(native.write_to(&mut Vec::new()).is_err());
}

#[kithara::test]
fn selection_omits_provenance_and_unselected_artifacts() {
    let input = bundle();
    let snapshot = round_trip(&input);
    let json = snapshot
        .to_json(JsonFields::KEY | JsonFields::GRID)
        .expect("subset");
    let subset = round_trip(&serde_json::from_str(&json).expect("JSON"));
    assert_eq!(subset.source_sample_rate(), None);
    assert_eq!(subset.grid(), snapshot.grid());
    assert_eq!(subset.key(), snapshot.key());
    assert!(subset.grid_confidence().is_none());
    assert!(subset.energy().is_none());
    assert!(subset.waveform().is_none());
    assert!(subset.active_bounds().is_none());
    assert!(subset.loudness().is_none());
    assert!(subset.fingerprint().energy().is_none());
}

#[kithara::test]
fn a_waveform_subset_preserves_the_original_coverage_horizon() {
    let full = bundle();
    let mut value = json!({
        "v":1, "sr":100, "energy":full["energy"], "waveform":full["waveform"],
        "missing":[[20, 40]]
    });
    value["waveform"]["span_frames"] = json!(201);
    let source = round_trip(&value);
    assert_eq!(source.source_frames(), 400);
    let json = source.to_json(JsonFields::WAVEFORM).expect("waveform");
    let subset = TrackAnalysis::from_json(&json).expect("preserved horizon");
    assert_eq!(subset.source_frames(), source.source_frames());
    assert_eq!(subset.coverage(), source.coverage());
    assert_eq!(subset.waveform(), source.waveform());
    assert!(subset.energy().is_none());
    assert_eq!(subset.extent(), None);
}

#[kithara::test]
fn escaped_plane_lengths_are_bounded_in_any_field_order() {
    let valid = r#"{"v":1,"sr":1,"ene\u0072gy":{"d\u0061ta":"\/\/\/\/\/\/8\u003d","step_frames":1,"db_min":-72.0,"db_max":0.0,"co\u0075nt":1}}"#;
    let snapshot = TrackAnalysis::from_json(valid).expect("escaped data");
    assert_eq!(
        snapshot.energy().expect("map").samples()[0],
        [255, 255, 255, 255, 255, 0]
    );
    let oversized = r#"{"v":1,"sr":1,"waveform":{"data":"\u0041","span_frames":1,"count":524289}}"#;
    assert!(matches!(
        TrackAnalysis::from_json(oversized),
        Err(AnalysisJsonError::TooLarge)
    ));
    let long = format!(
        r#"{{"v":1,"sr":1,"energy":{{"count":1,"step_frames":1,"db_min":-72,"db_max":0,"data":"{}"}}}}"#,
        r"\u0041".repeat(100_000)
    );
    assert!(matches!(
        super::super::preflight::check(&long),
        Err(AnalysisJsonError::Invalid("base64 length"))
    ));
}

#[kithara::test]
fn confidence_can_travel_without_a_grid() {
    let value = json!({"v":1, "beat_confidence":0.5, "tags":{"beat":"test-detector"}});
    let snapshot = round_trip(&value);
    assert!(snapshot.grid().is_none());
    assert_eq!(snapshot.grid_confidence(), Some(0.5));
    let selected = snapshot
        .to_json(JsonFields::BEAT_CONFIDENCE | JsonFields::PROVENANCE)
        .expect("confidence with provenance");
    assert_eq!(
        serde_json::from_str::<Value>(&selected).expect("JSON"),
        value
    );
}

#[kithara::test]
fn escaped_input_limits_containers_outside_strings() {
    let nested = format!(
        r#"{{"v":1,"id":"\u0041","energy":{{"data":{}0{},"count":1}}}}"#,
        "[".repeat(1024),
        "]".repeat(1024)
    );
    assert!(matches!(
        TrackAnalysis::from_json(&nested),
        Err(AnalysisJsonError::TooLarge)
    ));
    round_trip(&json!({"v":1, "id":format!("\"\\{}", "[".repeat(1024))}));
}
