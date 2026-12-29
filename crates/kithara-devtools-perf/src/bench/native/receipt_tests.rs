use std::{
    fs,
    path::{Path, PathBuf},
};

use serde_json::{Value, json};
use tempfile::TempDir;

use super::{
    analysis::{self, Role, Sample, Verdict},
    receipt, replay,
    tests::declaration,
};
use crate::{bench::command::sha256, evidence};

struct Fixture {
    temp: TempDir,
    run: PathBuf,
    declaration: Value,
    samples: Vec<Sample>,
}

fn write(path: &Path, value: &Value) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    evidence::write_json(path, value).unwrap();
}

fn fixture(timed: bool) -> Fixture {
    let temp = TempDir::new().unwrap();
    let original = temp.path().join("original");
    let run = original.join("run");
    fs::create_dir_all(&run).unwrap();
    let producer = original.join("producer");
    fs::create_dir_all(&producer).unwrap();
    let pcm: Vec<_> = [0.25_f32, -0.25, 0.5, -0.5]
        .into_iter()
        .flat_map(f32::to_le_bytes)
        .collect();
    let truth = original.join("truth.pcm");
    fs::write(&truth, &pcm).unwrap();
    let input = original.join("input");
    fs::write(&input, b"synthetic encoded work").unwrap();
    let mut d = declaration();
    let c = &mut d["cases"][0];
    c["input"] = json!({"path":input,"sha256":sha256(b"synthetic encoded work")});
    for arm in ["candidate", "reference"] {
        c[arm]["truth"]["artifact"] = json!({"path":truth,"sha256":sha256(&pcm)});
    }
    fs::write(run.join("head"), b"synthetic executable, never run").unwrap();
    let inventory = json!([{"id":"factory-file","status":"available","precision":"f32","stages":["synthetic"],"topology":"synthetic"},{"id":"direct-file","status":"available","precision":"f32","stages":["synthetic"],"topology":"synthetic"}]);
    write(&run.join("head-inventory.json"), &inventory);
    let build = &mut d["builds"]["head"];
    build["target_dir"] = json!(producer.join("build-head"));
    build["executable_sha256"] = json!(sha256(b"synthetic executable, never run"));
    build["inventory_sha256"] = json!(sha256(&fs::read(run.join("head-inventory.json")).unwrap()));
    write(&run.join("head-build.json"), build);
    write(&producer.join("head-build.json"), build);
    write(&producer.join("head-inventory.json"), &inventory);
    for name in [
        "head-cargo.jsonl",
        "head-units.json",
        "head-resolve.json",
        "provenance.txt",
    ] {
        fs::write(producer.join(name), b"synthetic compile provenance").unwrap();
    }
    fs::write(run.join("provenance.txt"), b"synthetic controller").unwrap();
    let case = run.join("case-000");
    fs::create_dir(&case).unwrap();
    fs::copy(&input, case.join("input")).unwrap();
    for name in ["candidate", "reference"] {
        fs::write(case.join(format!("{name}.pcm")), &pcm).unwrap();
    }
    for kind in [
        "first_ready",
        "held_input",
        "seek_cancel",
        "resource",
        "completion",
    ] {
        let path = original.join(format!("{kind}.json"));
        write(
            &path,
            &json!({"kind":kind,"input_sha256":d["cases"][0]["input"]["sha256"],"source_shas":[d["builds"]["head"]["source_sha"]],"passed":true}),
        );
        d["cases"][0]["guards"][kind] =
            json!({"path":path,"sha256":sha256(&fs::read(&path).unwrap())});
    }
    let mut result = Fixture {
        temp,
        run,
        declaration: d,
        samples: Vec::new(),
    };
    for (name, candidate) in [("reference", false), ("candidate", true)] {
        invocation(&result, &format!("admit-{name}"), candidate, true);
    }
    if timed {
        measure(&mut result);
    } else {
        finish(&result, true, None, Verdict::Control);
    }
    result
}

fn measure(f: &mut Fixture) {
    invocation(f, "warmup-reference", false, false);
    invocation(f, "warmup-candidate", true, false);
    for (block, order) in analysis::orders().iter().enumerate() {
        for (position, candidate) in order.iter().copied().enumerate() {
            invocation(f, &format!("block-{block:02}-{position}"), candidate, false);
            let cost = if candidate { 0.5 } else { 1.0 };
            f.samples.push(Sample {
                block,
                position,
                candidate,
                frames: 2,
                sample_rate: 48000,
                phase_cpu: cost,
                phase_wall: cost,
                process_cpu: cost * 2.0,
                process_wall: cost * 2.0,
            });
        }
    }
    let report = analysis::analyze(Role::Control, &f.samples);
    finish(f, false, Some(&report), Verdict::Control);
}

fn invocation(f: &Fixture, name: &str, candidate: bool, capture: bool) {
    let path = f.run.join("case-000").join(name);
    let arm = if candidate { "candidate" } else { "reference" };
    let cost = if candidate { 0.5 } else { 1.0 };
    let declared = &f.declaration["cases"][0][arm];
    let pcm_sha256 = capture.then(|| {
        let pcm = f.run.join(format!("case-000/{arm}.pcm"));
        sha256(&fs::read(pcm).unwrap())
    });
    let mut record = json!({
        "id":declared["id"], "status":"available", "precision":declared["precision"],
        "frames":2, "sample_rate":48000, "channels":2, "eof":true, "teardown":true,
        "calls":2, "capture":capture, "pcm_sha256":pcm_sha256,
        "topology":"synthetic", "stages":"synthetic",
        "phase":{"user_seconds":cost,"system_seconds":0.0,"wall_seconds":cost,"open_seconds":0.01,"ttfa_seconds":0.1}
    });
    if record["id"] == "native_decode/case/yuby" {
        record["frames_created"] = json!([2, -1]);
        record["sdk_sha256"] = declared["sdk"]["sha256"].clone();
    }
    fs::create_dir_all(&path).unwrap();
    let stdout = serde_json::to_vec(&record).unwrap();
    fs::write(path.join("stdout.txt"), &stdout).unwrap();
    let stderr = format!(
        "KITHARA_NATIVE_TIMING {}\n",
        json!({"user_seconds":cost*2.0,"system_seconds":0.0,"wall_seconds":cost*2.0})
    );
    fs::write(path.join("stderr.txt"), &stderr).unwrap();
    write(
        &path.join("attempt-start.json"),
        &json!({"id":record["id"],"input_sha256":f.declaration["cases"][0]["input"]["sha256"],"executable_sha256":f.declaration["builds"]["head"]["executable_sha256"],"capture":capture,"started_unix_ms":1000}),
    );
    write(
        &path.join("attempt.json"),
        &json!({"exit_code":0,"started_unix_ms":1000,"finished_unix_ms":3000,"monotonic_elapsed_seconds":2.0,"stdout_sha256":sha256(&stdout),"stderr_sha256":sha256(stderr.as_bytes()),"executable_sha256":f.declaration["builds"]["head"]["executable_sha256"]}),
    );
}

fn finish(f: &Fixture, untimed: bool, analysis: Option<&analysis::Analysis>, verdict: Verdict) {
    write(&f.run.join("declaration.json"), &f.declaration);
    write(&f.run.join("sequence.json"), &json!(analysis::orders()));
    let digest = sha256(&fs::read(f.run.join("declaration.json")).unwrap());
    write(
        &f.run.join("decision.json"),
        &json!({"declaration_sha256":digest,"untimed":untimed,"verdict":verdict,"cases":[{"id":"wav-control","required":true,"role":"control","cost_scope":if f.declaration["cases"][0]["equal_output"] == true {"equal-output-contract"} else {"native-api"},"verdict":verdict,"analysis":analysis}]}),
    );
}

#[test]
fn native_seal_relocates_truth_guards_and_build_provenance_without_executing() {
    let f = fixture(false);
    let output = f.temp.path().join("sealed");
    let digest = receipt::pack(&f.run, &output).unwrap();
    fs::rename(
        f.temp.path().join("original"),
        f.temp.path().join("original-retired"),
    )
    .unwrap();
    let report = replay::inspect(&output, &digest).unwrap();
    assert_eq!(report["verdict"], "Control");
    assert_eq!(report["untimed"], true);
    assert!(
        report["acceptance_scope"]
            .as_str()
            .unwrap()
            .contains("no cost acceptance")
    );
    assert!(receipt::pack(&output, &output).is_err());
    assert!(receipt::verify(&output, &"0".repeat(64)).is_err());
    fs::write(output.join("run/case-000/reference.pcm"), b"tampered").unwrap();
    assert!(replay::inspect(&output, &digest).is_err());
}

#[test]
fn native_seal_replays_all_120_samples_and_order_sensitivity_unrounded() {
    let f = fixture(true);
    let output = f.temp.path().join("sealed");
    let digest = receipt::pack(&f.run, &output).unwrap();
    let report = replay::inspect(&output, &digest).unwrap();
    let details = &report["observations"][0]["observations"];
    assert_eq!(details["measured_processes"], 120);
    assert_eq!(details["raw"].as_array().unwrap().len(), 120);
    let orders = details["order_sensitivity"].as_array().unwrap();
    assert_eq!(orders.len(), 2);
    for order in orders {
        assert_eq!(order["blocks"], 15);
        assert!((order["phase_cpu_ratio"].as_f64().unwrap() - 0.5).abs() < 1e-14);
    }
    let intervals = &report["decision"]["cases"][0]["analysis"]["phase_cpu"];
    assert_eq!(intervals.as_array().unwrap().len(), 3);
}

#[test]
fn native_replay_rejects_relabelled_control_and_unexpected_attempts() {
    let f = fixture(false);
    let mut decision: Value =
        serde_json::from_slice(&fs::read(f.run.join("decision.json")).unwrap()).unwrap();
    decision["verdict"] = json!("NoWorse");
    write(&f.run.join("decision.json"), &decision);
    let output = f.temp.path().join("forged");
    let digest = receipt::pack(&f.run, &output).unwrap();
    assert!(replay::inspect(&output, &digest).is_err());
    let f = fixture(true);
    invocation(&f, "block-30-0", true, false);
    let output = f.temp.path().join("extra");
    let digest = receipt::pack(&f.run, &output).unwrap();
    assert!(replay::inspect(&output, &digest).is_err());
}

#[test]
fn native_replay_retains_failed_attempt_instead_of_selecting_119_good_samples() {
    let f = fixture(true);
    let path = f.run.join("case-000/block-00-0/attempt.json");
    let mut meta: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    meta["exit_code"] = json!(1);
    write(&path, &meta);
    let partial: Vec<_> = f
        .samples
        .iter()
        .filter(|s| s.block != 0 || s.position != 0)
        .cloned()
        .collect();
    let report = analysis::analyze(Role::Control, &partial);
    finish(&f, false, Some(&report), Verdict::Incomplete);
    let output = f.temp.path().join("failed");
    let digest = receipt::pack(&f.run, &output).unwrap();
    let report = replay::inspect(&output, &digest).unwrap();
    assert_eq!(report["verdict"], "Incomplete");
    assert!(output.join("run/case-000/block-00-0/attempt.json").exists());
}

fn available_yuby(f: &mut Fixture, sdk: Option<&Path>, candidate: bool) {
    let (arm, index) = if candidate {
        ("candidate", 0)
    } else {
        ("reference", 1)
    };
    f.declaration["cases"][0][arm]["id"] = json!("native_decode/case/yuby");
    f.declaration["cases"][0][arm]["sdk"] = sdk.map_or(
        Value::Null,
        |path| json!({"path":path,"sha256":sha256(&fs::read(path).unwrap())}),
    );
    let path = f.run.join("head-inventory.json");
    let mut inventory: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    inventory[index]["id"] = json!("native_decode/case/yuby");
    inventory[index]["precision"] = json!("s16");
    inventory[index]["sdk_sha256"] = f.declaration["cases"][0][arm]["sdk"]["sha256"].clone();
    f.declaration["cases"][0][arm]["precision"] = json!("s16");
    f.declaration["cases"][0]["equal_output"] = json!(false);
    let pcm: Vec<_> = [8192_i16, -8192, 16384, -16384]
        .into_iter()
        .flat_map(i16::to_le_bytes)
        .collect();
    fs::write(f.run.join(format!("case-000/{arm}.pcm")), pcm).unwrap();
    write(&path, &inventory);
    f.declaration["builds"]["head"]["inventory_sha256"] = json!(sha256(&fs::read(&path).unwrap()));
    let producer = f.temp.path().join("original/producer");
    write(&producer.join("head-inventory.json"), &inventory);
    for path in [
        f.run.join("head-build.json"),
        producer.join("head-build.json"),
    ] {
        write(&path, &f.declaration["builds"]["head"]);
    }
    invocation(f, &format!("admit-{arm}"), candidate, true);
    finish(f, true, None, Verdict::Control);
}

#[test]
fn native_replay_requires_sdk_identity_for_available_yuby() {
    let mut f = fixture(false);
    available_yuby(&mut f, None, true);
    let output = f.temp.path().join("missing-sdk");
    let digest = receipt::pack(&f.run, &output).unwrap();
    assert!(replay::inspect(&output, &digest).is_err());
}

#[test]
fn native_replay_checks_bound_external_sdk_without_original_file() {
    let mut f = fixture(false);
    let sdk = f.temp.path().join("original/sdk.bin");
    fs::write(&sdk, b"synthetic external SDK identity").unwrap();
    available_yuby(&mut f, Some(&sdk), true);
    let output = f.temp.path().join("bound-sdk");
    let digest = receipt::pack(&f.run, &output).unwrap();
    let sdk_digest = sha256(&fs::read(&sdk).unwrap());
    let receipt_path = output.join("receipt.json");
    let mut receipt: Value = serde_json::from_slice(&fs::read(&receipt_path).unwrap()).unwrap();
    assert_eq!(receipt["external_sdks"][sdk.to_str().unwrap()], sdk_digest);
    fs::rename(&sdk, sdk.with_extension("retired")).unwrap();
    assert_eq!(
        replay::inspect(&output, &digest).unwrap()["verdict"],
        "Control"
    );
    receipt["external_sdks"][sdk.to_str().unwrap()] = json!("0".repeat(64));
    write(&receipt_path, &receipt);
    let mismatched = sha256(&fs::read(&receipt_path).unwrap());
    assert!(replay::inspect(&output, &mismatched).is_err());
}

#[test]
fn native_replay_accepts_timed_yuby_reference_without_pcm_capture() {
    let mut f = fixture(false);
    let sdk = f.temp.path().join("original/sdk.bin");
    fs::write(&sdk, b"synthetic external SDK identity").unwrap();
    available_yuby(&mut f, Some(&sdk), false);
    measure(&mut f);
    let output = f.temp.path().join("timed-yuby");
    let digest = receipt::pack(&f.run, &output).unwrap();
    fs::remove_file(sdk).unwrap();
    let report = replay::inspect(&output, &digest).unwrap();
    assert_eq!(report["untimed"], false);
    assert_eq!(report["verdict"], "Control");
    assert_eq!(
        report["observations"][0]["observations"]["measured_processes"],
        120
    );
}

#[test]
fn native_replay_keeps_direct_child_memory_separate_from_descendants_and_host() {
    let f = fixture(true);
    let path = f.run.join("case-000/block-00-0/memory.jsonl");
    let rows = [
        json!({"kind":"start"}),
        json!({"kind":"sample","phase":"periodic","pid":10,"lifetime_peak_physical_footprint_bytes":100}),
        json!({"kind":"descendant_sample","phase":"periodic","pid":20,"lifetime_peak_physical_footprint_bytes":9000}),
        json!({"kind":"host","lifetime_peak_physical_footprint_bytes":20000}),
        json!({"kind":"sample","phase":"final_after_exit_before_reap","pid":10,"physical_footprint_bytes":128,"lifetime_peak_physical_footprint_bytes":200}),
        json!({"kind":"descendant_sample","phase":"final_after_exit_before_reap","pid":20,"lifetime_peak_physical_footprint_bytes":10000}),
        json!({"kind":"exit"}),
    ];
    let raw = rows
        .iter()
        .map(Value::to_string)
        .collect::<Vec<_>>()
        .join("\n");
    fs::write(path, raw).unwrap();
    let output = f.temp.path().join("memory-scope");
    let digest = receipt::pack(&f.run, &output).unwrap();
    let report = replay::inspect(&output, &digest).unwrap();
    let memory = &report["observations"][0]["observations"]["raw"][0]["os_memory"];
    assert_eq!(memory["status"], "measured");
    assert_eq!(memory["lifetime_peak_physical_footprint_bytes"], 200);
    assert_eq!(memory["final_after_exit_before_reap"]["pid"], 10);
    assert_eq!(
        memory["final_after_exit_before_reap"]["physical_footprint_bytes"],
        128
    );
}

#[cfg(unix)]
mod native {
    use super::*;

    #[test]
    fn native_seal_rejects_symlink_evidence_and_existing_output() {
        let f = fixture(false);
        let output = f.temp.path().join("sealed");
        receipt::pack(&f.run, &output).unwrap();
        assert!(receipt::pack(&f.run, &output).is_err());
        std::os::unix::fs::symlink(f.run.join("declaration.json"), f.run.join("alias")).unwrap();
        assert!(receipt::pack(&f.run, &f.temp.path().join("symlink")).is_err());
    }
}

#[test]
fn yuby_requires_matching_inventory_and_complete_per_call_work() {
    let mut f = fixture(false);
    let sdk = f.temp.path().join("authorized");
    fs::write(&sdk, b"authorized adapter").unwrap();
    available_yuby(&mut f, Some(&sdk), true);
    let case: super::declaration::Case =
        serde_json::from_value(f.declaration["cases"][0].clone()).unwrap();
    let arm = &case.candidate;
    let mut inventory =
        super::admission::inventory(&fs::read(f.run.join("head-inventory.json")).unwrap()).unwrap();
    assert!(super::admission::arm_available(&inventory, arm).unwrap());
    inventory[0]["sdk_sha256"] = json!("f".repeat(64));
    assert!(super::admission::arm_available(&inventory, arm).is_err());
    inventory[0]["status"] = json!("unavailable");
    assert!(!super::admission::arm_available(&inventory, arm).unwrap());
    let mut record: super::admission::Record = serde_json::from_slice(
        &fs::read(f.run.join("case-000/admit-candidate/stdout.txt")).unwrap(),
    )
    .unwrap();
    record.validate_sdk(arm).unwrap();
    for counts in [vec![1, -1], vec![2, 0], vec![-1, -1], vec![1, 1, -1]] {
        record.frames_created = Some(counts);
        assert!(record.validate_sdk(arm).is_err());
    }
    record.frames_created = Some(vec![2, -1]);
    record.sdk_sha256 = Some("0".repeat(64));
    assert!(record.validate_sdk(arm).is_err());
}
