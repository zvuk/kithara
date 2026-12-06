use std::fs;

use clap::Parser;
use serde_json::{Value, json};
use tempfile::TempDir;

use super::{
    admission::{self, Record},
    declaration::{Case, Declaration},
};
use crate::{bench::command::sha256, cli::PerfArgs};

#[derive(Parser)]
struct Cli {
    #[command(flatten)]
    perf: PerfArgs,
}

fn case() -> Value {
    let artifact = json!({"path":"independent.pcm","sha256":"a".repeat(64)});
    let truth = json!({"artifact":artifact,"origin":"independent authored PCM / ffmpeg pinned","precision":"f32","max_abs_error":0.0,"max_rms_error":0.0});
    json!({"id":"wav-control","role":"control","required":true,"format":"wav",
        "input":artifact,
        "sample_rate":48000,"channels":2,"frames":2,
        "equal_output":true,"candidate":{"source":"head","id":"factory-file","precision":"f32","sdk":null,"truth":truth},
        "reference":{"source":"head","id":"direct-file","precision":"f32","sdk":null,"truth":truth},"guards":{}})
}

pub(super) fn declaration() -> Value {
    json!({"format_version":1,"seed":20261203,"warmups":1,"blocks":30,"bootstrap_draws":10000,"lengths":[1,3,5],
        "purpose":"diagnostic","required_cases":["wav-control"],"cases":[case()],
        "builds":{"head":{"target":"p:b:","executable":"/pinned/head","target_dir":"/pinned/build-head","libraries":{},"source_sha":"a".repeat(40),"executable_sha256":"b".repeat(64),"lock_sha256":"c".repeat(64),
        "inventory_sha256":"d".repeat(64),"rustc":"rustc pinned","profile":"bench","features":[]}}})
}

fn validate(value: Value) -> bool {
    serde_json::from_value::<Declaration>(value)
        .unwrap()
        .validate()
        .is_ok()
}

#[test]
fn native_mode_admission_controls_freeze_protocol_matrix_and_precision() {
    let valid = declaration();
    assert!(validate(valid.clone()));
    for (field, value) in [
        ("blocks", json!(29)),
        ("warmups", json!(0)),
        ("seed", json!(1)),
        ("bootstrap_draws", json!(9999)),
        ("lengths", json!([3])),
    ] {
        let mut bad = valid.clone();
        bad[field] = value;
        assert!(!validate(bad), "{field}");
    }
    for purpose in ["improvement", "competitive"] {
        let mut bad = valid.clone();
        bad["purpose"] = json!(purpose);
        assert!(!validate(bad));
    }
    let mut bad = valid.clone();
    bad["required_cases"] = json!(["missing"]);
    assert!(!validate(bad));
    let mut bad = valid.clone();
    bad["cases"][0]["reference"]["precision"] = json!("s16");
    assert!(!validate(bad));
    let mut native = valid;
    native["cases"][0]["equal_output"] = json!(false);
    native["cases"][0]["reference"]["precision"] = json!("s16");
    assert!(validate(native));
}

#[test]
fn native_declaration_rejects_duplicate_keys_and_changed_artifacts() {
    let temp = TempDir::new().unwrap();
    let path = temp.path().join("declaration.json");
    fs::write(&path, serde_json::to_vec(&declaration()).unwrap()).unwrap();
    assert!(Declaration::read(&path).is_ok());
    fs::write(&path, b"{\"format_version\":1,\"format_version\":1}").unwrap();
    assert!(Declaration::read(&path).is_err());
    let artifact: super::declaration::Artifact =
        serde_json::from_value(json!({"path":path,"sha256":"a".repeat(64)})).unwrap();
    assert!(artifact.read().is_err());
}

#[test]
fn independent_pcm_rejects_truncation_content_nonfinite_and_missing_eof() {
    let case: Case = serde_json::from_value(case()).unwrap();
    let pcm: Vec<_> = [0.25_f32, -0.25, 0.5, -0.5]
        .into_iter()
        .flat_map(f32::to_le_bytes)
        .collect();
    let mut record:Record=serde_json::from_value(json!({"id":"factory-file","status":"available","precision":"f32",
        "frames":2,"sample_rate":48000,"channels":2,"eof":true,"pcm_sha256":sha256(&pcm),"teardown":true,"calls":1,"capture":true,"topology":"caller","stages":"decode",
        "phase":{"user_seconds":0.001,"system_seconds":0.001,"wall_seconds":0.01,"open_seconds":0.001,"ttfa_seconds":0.002}})).unwrap();
    record.validate(&case, "factory-file", "f32").unwrap();
    admission::verify_pcm(&case, &case.candidate.truth, &record, &pcm, &pcm).unwrap();
    let mut corrupt = pcm.clone();
    corrupt[3] = 0;
    record.pcm_sha256 = Some(sha256(&corrupt));
    assert!(admission::verify_pcm(&case, &case.candidate.truth, &record, &corrupt, &pcm).is_err());
    record.pcm_sha256 = Some(sha256(&pcm[..8]));
    assert!(admission::verify_pcm(&case, &case.candidate.truth, &record, &pcm[..8], &pcm).is_err());
    record.eof = false;
    assert!(record.validate(&case, "factory-file", "f32").is_err());
    record.eof = true;
    record.teardown = false;
    assert!(record.validate(&case, "factory-file", "f32").is_err());
    record.teardown = true;
    record.phase.user_seconds = f64::NAN;
    assert!(record.validate(&case, "factory-file", "f32").is_err());
}

#[test]
fn native_cli_is_explicit_and_inventory_requires_unique_stage_ids() {
    assert!(
        Cli::try_parse_from([
            "perf",
            "bench",
            "build",
            "--bench-mode",
            "native-decode",
            "--bench-target",
            "p:b"
        ])
        .is_ok()
    );
    assert!(
        Cli::try_parse_from([
            "perf",
            "bench",
            "run",
            "--native-preflight",
            "a",
            "--native-declaration",
            "b"
        ])
        .is_err()
    );
    assert!(admission::inventory(b"[]").is_err());
    let entry = json!({"id":"a","status":"available","precision":"f32","stages":["decode"],"topology":"sync"});
    assert!(admission::inventory(&serde_json::to_vec(&json!([entry])).unwrap()).is_ok());
    assert!(admission::inventory(&serde_json::to_vec(&json!([entry, entry])).unwrap()).is_err());
}

#[test]
fn complete_shipping_matrix_cannot_be_replaced_by_optional_apple_or_direct_controls() {
    let mut d = declaration();
    let mut cases = Vec::new();
    let mut ids = Vec::new();
    for format in ["wav", "mp3", "aac-adts", "aac-mp4", "flac"] {
        for rate in [44100, 48000] {
            let mut c = case();
            let id = format!("{format}-{rate}");
            c["id"] = json!(id);
            c["format"] = json!(format);
            c["sample_rate"] = json!(rate);
            c["role"] = json!("shipping");
            c["candidate"]["id"] = json!("native_decode/case/factory_file");
            c["reference"]["id"] = json!("native_decode/case/yuby");
            c["reference"]["precision"] = json!("s16");
            c["equal_output"] = json!(false);
            cases.push(c);
            ids.push(id);
        }
    }
    d["purpose"] = json!("competitive");
    d["cases"] = json!(cases);
    d["required_cases"] = json!(ids);
    assert!(validate(d.clone()));
    let mut missing = d.clone();
    missing["cases"][0]["required"] = json!(false);
    missing["required_cases"].as_array_mut().unwrap().remove(0);
    assert!(!validate(missing));
    let mut optional = d.clone();
    optional["cases"][0]["candidate"]["id"] = json!("native_decode/case/apple");
    assert!(!validate(optional));
    d["cases"][0]["candidate"]["id"] = json!("native_decode/case/direct_file");
    assert!(!validate(d));
}

#[test]
fn native_arms_keep_independent_precision_and_headroom_truth() {
    let mut value = case();
    value["equal_output"] = json!(false);
    value["reference"]["precision"] = json!("s16");
    value["reference"]["truth"]["precision"] = json!("s16");
    let case: Case = serde_json::from_value(value).unwrap();
    let float: Vec<_> = [1.25_f32, -1.25, 0.5, -0.5]
        .into_iter()
        .flat_map(f32::to_le_bytes)
        .collect();
    let integer: Vec<_> = [32767_i16, -32768, 16384, -16384]
        .into_iter()
        .flat_map(i16::to_le_bytes)
        .collect();
    let mut record:Record=serde_json::from_value(json!({"id":"factory-file","status":"available","precision":"f32","frames":2,"sample_rate":48000,"channels":2,"eof":true,"pcm_sha256":sha256(&float),"teardown":true,"calls":1,"capture":true,"topology":"caller","stages":"decode","phase":{"user_seconds":0.001,"system_seconds":0.001,"wall_seconds":0.01,"open_seconds":0.001,"ttfa_seconds":0.002}})).unwrap();
    admission::verify_pcm(&case, &case.candidate.truth, &record, &float, &float).unwrap();
    record.precision = "s16".to_owned();
    record.pcm_sha256 = Some(sha256(&integer));
    admission::verify_pcm(&case, &case.reference.truth, &record, &integer, &integer).unwrap();
    assert!(
        admission::verify_pcm(&case, &case.candidate.truth, &record, &integer, &float).is_err()
    );
}

#[test]
fn source_optimization_cannot_change_the_frozen_pcm_contract() {
    let mut d = declaration();
    d["purpose"] = json!("improvement");
    d["builds"]["base"] = d["builds"]["head"].clone();
    let mut c = case();
    c["id"] = json!("optimization");
    c["role"] = json!("optimization");
    c["reference"]["source"] = json!("base");
    c["reference"]["id"] = c["candidate"]["id"].clone();
    d["cases"].as_array_mut().unwrap().push(c);
    d["required_cases"] = json!(["wav-control", "optimization"]);
    assert!(validate(d.clone()));
    d["cases"][1]["candidate"]["truth"]["max_abs_error"] = json!(0.001);
    assert!(!validate(d));
}

#[test]
fn native_evidence_commands_require_explicit_destination_and_trusted_digest() {
    assert!(
        Cli::try_parse_from(["perf", "bench", "native-seal", "run", "--output", "sealed"]).is_ok()
    );
    assert!(Cli::try_parse_from(["perf", "bench", "native-seal", "run"]).is_err());
    assert!(
        Cli::try_parse_from([
            "perf",
            "bench",
            "native-report",
            "sealed",
            "--receipt-sha256",
            &"a".repeat(64)
        ])
        .is_ok()
    );
    assert!(Cli::try_parse_from(["perf", "bench", "native-report", "sealed"]).is_err());
}
