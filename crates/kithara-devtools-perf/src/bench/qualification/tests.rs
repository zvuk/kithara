use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
    process::Command,
};

use kithara_devtools_context::Ctx;
use serde_json::{Value, json};
use tempfile::TempDir;

use super::*;
use crate::{
    bench::{
        command::{
            sha256,
            tests::{command, qualification_declaration, qualification_fixture},
        },
        result::AllocatorPolicy,
        source::select,
    },
    evidence,
};

const IDENTITY: &str = "g/a";

fn case(id: &str) -> Value {
    json!({
        "id": id,
        "parameters": {"input": "shared"},
        "boundary": {
            "setup": "outside the measured action",
            "action": "one completed operation",
            "drop": "inside the measured action",
            "async_completion": "synchronous; no outstanding work",
        }
    })
}

fn declaration(pairs: u32, warmup_pairs: u32) -> String {
    let pair_order: Vec<Value> = (0..pairs)
        .map(|index| {
            if index % 2 == 0 {
                json!(["system", "candidate"])
            } else {
                json!(["candidate", "system"])
            }
        })
        .collect();
    json!({
        "format_version": 1,
        "system": {"target": "p:system", "policy": "system", "cases": [case(IDENTITY)]},
        "candidate": {"target": "p:candidate", "policy": "mimalloc", "cases": [case(IDENTITY)]},
        "filter": "g",
        "pairs": pairs,
        "warmup_pairs": warmup_pairs,
        "pair_order": pair_order,
        "confidence": 0.95,
        "metrics": {
            "allocated_bytes": {"primary": true, "useful_gain": 0.05, "non_regression": 0.05}
        },
        "host_policy": {
            "power_source": "ac",
            "thermal_state": "nominal",
            "max_competing_cpu_percent": 10.0
        }
    })
    .to_string()
}

fn arm_evidence(value: f64) -> ArmEvidence {
    ArmEvidence {
        target: "p:arm".to_owned(),
        executable_sha256: "hash".to_owned(),
        cases: BTreeMap::from([(
            IDENTITY.to_owned(),
            CaseEvidence {
                frames: 512,
                metrics: BTreeMap::from([("allocated_bytes".to_owned(), value)]),
            },
        )]),
    }
}

fn pair(index: u32, system: f64, candidate: f64) -> PairEvidence {
    PairEvidence {
        pair: index,
        system: arm_evidence(system),
        candidate: arm_evidence(candidate),
    }
}

fn decide_pairs(declaration: &str, pairs: &[PairEvidence]) -> Decision {
    let declaration = Declaration::parse(declaration).unwrap();
    decide(&declaration, "digest", pairs)
}

#[test]
fn median_interval_uses_independent_pairs_not_walsh_average_ranks() {
    let differences: Vec<_> = (0..20).map(f64::from).collect();
    assert_eq!(paired_interval(&differences, 0.95), Some((5.0, 14.0)));
    assert_eq!(paired_interval(&[1.0; 5], 0.95), None);
    assert_eq!(paired_interval(&[1.0; 6], 0.95), Some((1.0, 1.0)));
}

#[test]
fn missing_or_duplicate_pairs_cannot_grant_a_winner() {
    let mut pairs: Vec<_> = (1..=8).map(|index| pair(index, 1000.0, 800.0)).collect();
    pairs.pop();
    assert_eq!(
        decide_pairs(&declaration(8, 0), &pairs).cases[0].verdict,
        Verdict::Inconclusive
    );
    pairs.push(pair(7, 1000.0, 800.0));
    assert_eq!(
        decide_pairs(&declaration(8, 0), &pairs).cases[0].verdict,
        Verdict::Inconclusive
    );
}

#[test]
fn a_small_gain_cannot_grant_a_winner() {
    let pairs: Vec<_> = (1..=8).map(|index| pair(index, 1000.0, 980.0)).collect();
    assert_eq!(
        decide_pairs(&declaration(8, 0), &pairs).cases[0].verdict,
        Verdict::Inconclusive
    );
}

#[test]
fn duplicate_metric_keys_are_rejected() {
    let raw = declaration(8, 0).replace("\"allocated_bytes\":", "\"allocated_bytes\":{\"primary\":false,\"useful_gain\":0.0,\"non_regression\":0.0},\"allocated_bytes\":");
    assert!(
        Declaration::parse(&raw)
            .unwrap_err()
            .to_string()
            .contains("parse qualification declaration")
    );
}

#[test]
fn a_frozen_declaration_binds_both_arms_to_one_case_contract() {
    let parsed = Declaration::parse(&declaration(2, 0)).unwrap();
    assert_eq!(parsed.system.policy, AllocatorPolicy::System);
    assert_eq!(parsed.candidate.policy, AllocatorPolicy::Mimalloc);
    assert_eq!(parsed.case_ids(), BTreeSet::from([IDENTITY.to_owned()]));
}

#[test]
fn allocator_features_do_not_change_the_workload_contract() {
    let mut value: Value = serde_json::from_str(&declaration(2, 0)).unwrap();
    value["system"]["target"] = json!("fixture-bench:sync_fx:bench-sync-fx");
    value["candidate"]["target"] = json!(
        "fixture-bench:sync_fx_mimalloc:bench-sync-fx,bench-mimalloc,bench-mimalloc-v2,bench-mimalloc-override"
    );
    Declaration::parse(&value.to_string()).unwrap();

    value["system"]["target"] = json!("fixture-bench:sync_fx:bench-sync-fx,bench-mimalloc");
    assert!(Declaration::parse(&value.to_string()).is_err());

    value["system"]["target"] = json!("fixture-bench:sync_fx:analysis");
    assert!(Declaration::parse(&value.to_string()).is_err());
}

#[test]
fn omitted_manifest_features_are_rejected_before_building() {
    check_omitted_features_child("omitted_manifest_features_child");
}

#[test]
fn candidate_omitted_features_are_rejected_before_either_build() {
    check_omitted_features_child("candidate_omitted_features_child");
}

fn check_omitted_features_child(child: &str) {
    let mut declaration = qualification_declaration();
    declaration["system"]["target"] = json!("fixture-bench:kernel");
    declaration["candidate"]["target"] = json!("fixture-bench:alt");
    Declaration::parse(&declaration.to_string()).unwrap();
    let output = Command::new(std::env::current_exe().unwrap())
        .args(kithara_devtools_context::common::child_test_args(
            module_path!(),
            child,
        ))
        .env("BENCH_QUALIFICATION", declaration.to_string())
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && stdout.contains("test result: ok. 1 passed;"),
        "{stdout}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
#[ignore = "run: just test run --lane=tooling '--narrow=package(=kithara-devtools-perf) & test(=bench::qualification::tests::omitted_manifest_features_are_rejected_before_building)'"]
fn omitted_manifest_features_child() {
    let (_temp, ctx) = qualification_fixture(IDENTITY);
    let targets = select(ctx.metadata().unwrap(), "fixture-bench:kernel").unwrap();
    assert_eq!(targets[0].features, ["portable", "spectrum"]);
    check_missing_features_before_build(&ctx, "system");
}

#[test]
#[ignore = "run: just test run --lane=tooling '--narrow=package(=kithara-devtools-perf) & test(=bench::qualification::tests::candidate_omitted_features_are_rejected_before_either_build)'"]
fn candidate_omitted_features_child() {
    let (_temp, ctx) = qualification_fixture(IDENTITY);
    let manifest = ctx.root.join("Cargo.toml");
    let text = fs::read_to_string(&manifest).unwrap();
    fs::write(
        &manifest,
        text.replacen("required-features = [\"spectrum\", \"portable\"]\n", "", 1),
    )
    .unwrap();
    command(&ctx.root, "git", &["add", "Cargo.toml"]);
    command(
        &ctx.root,
        "git",
        &[
            "-c",
            "core.hooksPath=/dev/null",
            "commit",
            "--quiet",
            "-m",
            "featureless system",
        ],
    );
    let ctx = Ctx::load_from_manifest(&manifest).unwrap();
    let system = select(ctx.metadata().unwrap(), "fixture-bench:kernel").unwrap();
    let candidate = select(ctx.metadata().unwrap(), "fixture-bench:alt").unwrap();
    assert!(system[0].features.is_empty());
    assert_eq!(candidate[0].features, ["portable", "spectrum"]);
    check_missing_features_before_build(&ctx, "candidate");
}

fn check_missing_features_before_build(ctx: &Ctx, arm: &str) {
    let error = super::run(ctx).unwrap_err();
    let results = fs::read_dir(ctx.root.join("bench-results"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let log = fs::read_to_string(results.join("run.log")).unwrap();
    assert!(!log.contains("\"--no-run\""), "{log}");
    assert!(evidence::directories(&results).unwrap().is_empty());
    assert!(
        error
            .to_string()
            .starts_with(&format!("qualification arm {arm:?} target ")),
        "{error:#}"
    );
    assert!(
        error
            .to_string()
            .contains("must declare its manifest-required features"),
        "{error:#}"
    );
}

#[test]
fn a_declaration_that_cannot_carry_a_verdict_is_rejected() {
    let base: Value = serde_json::from_str(&declaration(2, 0)).unwrap();
    let mut unequal = base.clone();
    unequal["candidate"]["cases"] = json!([case("g/b")]);
    let mut same_target = base.clone();
    same_target["candidate"]["target"] = json!("p:system");
    let mut system_only = base.clone();
    system_only["candidate"]["policy"] = json!("counting");
    let mut wrong_system = base.clone();
    wrong_system["system"]["policy"] = json!("alloc-disabler");
    let mut no_primary = base.clone();
    no_primary["metrics"]["allocated_bytes"]["primary"] = json!(false);
    let mut unknown_metric = base.clone();
    unknown_metric["metrics"]["latency"] =
        json!({"primary": true, "useful_gain": 0.1, "non_regression": 0.1});
    let mut negative_bound = base.clone();
    negative_bound["metrics"]["allocated_bytes"]["non_regression"] = json!(-0.1);
    let mut bad_order = base.clone();
    bad_order["pair_order"] = json!([["system", "system"], ["candidate", "system"]]);
    let mut unbalanced = base.clone();
    unbalanced["pair_order"] = json!([["system", "candidate"], ["system", "candidate"]]);
    let mut unequal_features = base.clone();
    unequal_features["candidate"]["target"] = json!("p:candidate:other");
    let mut short_order = base.clone();
    short_order["pair_order"] = json!([["system", "candidate"]]);
    let mut no_warmup_room = base.clone();
    no_warmup_room["warmup_pairs"] = json!(2);
    let mut bad_confidence = base.clone();
    bad_confidence["confidence"] = json!(1.0);
    let mut bad_host = base.clone();
    bad_host["host_policy"]["thermal_state"] = json!("warm");
    let mut empty_cases = base.clone();
    empty_cases["system"]["cases"] = json!([]);
    let mut bad_target = base;
    bad_target["system"]["target"] = json!("system");
    for (name, invalid) in [
        ("unequal", unequal),
        ("same target", same_target),
        ("system-only candidate", system_only),
        ("wrong system policy", wrong_system),
        ("no primary metric", no_primary),
        ("unknown metric", unknown_metric),
        ("negative bound", negative_bound),
        ("bad order", bad_order),
        ("unbalanced order", unbalanced),
        ("unequal features", unequal_features),
        ("short order", short_order),
        ("no warm-up room", no_warmup_room),
        ("bad confidence", bad_confidence),
        ("bad host policy", bad_host),
        ("empty cases", empty_cases),
        ("bad target", bad_target),
    ] {
        assert!(
            Declaration::parse(&invalid.to_string()).is_err(),
            "{name}: {invalid}"
        );
    }
}

#[test]
fn a_consistent_improvement_beyond_the_useful_gain_selects_the_candidate() {
    let pairs: Vec<_> = (1..=8).map(|index| pair(index, 1000.0, 800.0)).collect();
    let decision = decide_pairs(&declaration(8, 0), &pairs);
    assert_eq!(decision.cases[0].verdict, Verdict::Candidate);
    assert_eq!(decision.retained_pairs, 8);
    let metric = &decision.cases[0].metrics["allocated_bytes"];
    assert_eq!(metric.outcome, Outcome::Improved);
    assert_eq!(metric.interval, Some([-0.2, -0.2]));
}

#[test]
fn a_regression_beyond_its_bound_retains_system() {
    let pairs: Vec<_> = (1..=8).map(|index| pair(index, 1000.0, 1200.0)).collect();
    let decision = decide_pairs(&declaration(8, 0), &pairs);
    assert_eq!(decision.cases[0].verdict, Verdict::SystemRetained);
    assert_eq!(
        decision.cases[0].metrics["allocated_bytes"].outcome,
        Outcome::Regressed
    );
}

#[test]
fn host_noise_across_the_bound_is_inconclusive() {
    let pairs: Vec<_> = (1..=8)
        .map(|index| {
            if index % 2 == 0 {
                pair(index, 1000.0, 900.0)
            } else {
                pair(index, 1000.0, 1100.0)
            }
        })
        .collect();
    let decision = decide_pairs(&declaration(8, 0), &pairs);
    assert_eq!(decision.cases[0].verdict, Verdict::Inconclusive);
    assert_eq!(
        decision.cases[0].metrics["allocated_bytes"].outcome,
        Outcome::Undecided
    );
}

#[test]
fn too_few_retained_pairs_cannot_grant_a_winner() {
    let pairs: Vec<_> = (1..=3).map(|index| pair(index, 1000.0, 800.0)).collect();
    let decision = decide_pairs(&declaration(3, 0), &pairs);
    assert_eq!(decision.cases[0].verdict, Verdict::Inconclusive);
    let metric = &decision.cases[0].metrics["allocated_bytes"];
    assert_eq!(metric.outcome, Outcome::Unavailable);
    assert_eq!(metric.interval, None);
    assert_eq!(metric.retained_pairs, 3);
}

#[test]
fn warm_up_pairs_are_retained_but_never_decide() {
    let mut pairs: Vec<_> = (1..=8).map(|index| pair(index, 1000.0, 800.0)).collect();
    pairs[0].candidate = arm_evidence(100_000.0);
    let decision = decide_pairs(&declaration(8, 1), &pairs);
    assert_eq!(decision.retained_pairs, 7);
    assert_eq!(decision.cases[0].verdict, Verdict::Candidate);
}

#[test]
fn missing_metric_evidence_cannot_grant_a_winner() {
    let mut pairs: Vec<_> = (1..=8).map(|index| pair(index, 1000.0, 800.0)).collect();
    pairs[3]
        .system
        .cases
        .get_mut(IDENTITY)
        .unwrap()
        .metrics
        .clear();
    let decision = decide_pairs(&declaration(8, 0), &pairs);
    assert_eq!(decision.cases[0].verdict, Verdict::Inconclusive);
    assert_eq!(
        decision.cases[0].metrics["allocated_bytes"].outcome,
        Outcome::Unavailable
    );

    let mut zero_baseline: Vec<_> = (1..=8).map(|index| pair(index, 0.0, 0.0)).collect();
    zero_baseline[0].candidate = arm_evidence(64.0);
    let decision = decide_pairs(&declaration(8, 0), &zero_baseline);
    assert_eq!(decision.cases[0].verdict, Verdict::Inconclusive);
}

#[test]
fn a_mixed_improvement_and_regression_stays_inconclusive() {
    let declaration = json!({
        "format_version": 1,
        "system": {"target": "p:system", "policy": "system", "cases": [case(IDENTITY)]},
        "candidate": {"target": "p:candidate", "policy": "mimalloc", "cases": [case(IDENTITY)]},
        "filter": "g",
        "pairs": 8,
        "warmup_pairs": 0,
        "pair_order": (0..8).map(|index| if index % 2 == 0 { json!(["system", "candidate"]) } else { json!(["candidate", "system"]) }).collect::<Vec<_>>(),
        "confidence": 0.95,
        "metrics": {
            "allocated_bytes": {"primary": true, "useful_gain": 0.05, "non_regression": 0.05},
            "rss_bytes": {"primary": false, "useful_gain": 0.05, "non_regression": 0.05}
        },
        "host_policy": {"power_source": "ac", "thermal_state": "nominal", "max_competing_cpu_percent": 10.0}
    })
    .to_string();
    let pairs: Vec<_> = (1..=8)
        .map(|index| {
            let mut evidence = pair(index, 1000.0, 800.0);
            evidence
                .system
                .cases
                .get_mut(IDENTITY)
                .unwrap()
                .metrics
                .insert("rss_bytes".to_owned(), 1000.0);
            evidence
                .candidate
                .cases
                .get_mut(IDENTITY)
                .unwrap()
                .metrics
                .insert("rss_bytes".to_owned(), 1200.0);
            evidence
        })
        .collect();
    let decision = decide_pairs(&declaration, &pairs);
    assert_eq!(decision.cases[0].verdict, Verdict::Inconclusive);
    assert_eq!(
        decision.cases[0].metrics["rss_bytes"].outcome,
        Outcome::Regressed
    );
}

#[test]
fn a_published_decision_names_its_scope_and_frozen_policy() {
    let pairs: Vec<_> = (1..=8).map(|index| pair(index, 1000.0, 800.0)).collect();
    let decision = decide_pairs(&declaration(8, 0), &pairs);
    let value = serde_json::to_value(&decision).unwrap();
    assert_eq!(value["system_target"], "p:system");
    assert_eq!(value["candidate_target"], "p:candidate");
    assert_eq!(value["system_policy"], "system");
    assert_eq!(value["candidate_policy"], "mimalloc");
    assert_eq!(value["platform"], std::env::consts::OS);
    assert_eq!(value["architecture"], std::env::consts::ARCH);
    assert_eq!(value["confidence"], 0.95);
    assert_eq!(value["host_policy"]["power_source"], "ac");
    assert_eq!(value["host_policy"]["max_competing_cpu_percent"], 10.0);
    assert_eq!(value["cases"][0]["verdict"], "candidate");
    assert_eq!(value["cases"][0]["fingerprint"].as_str().unwrap().len(), 64);
}

struct Run {
    _temp: TempDir,
    root: PathBuf,
}

fn write_arm(root: &Path, pair: u32, arm: &str, bytes: u64, frames: u64) {
    let directory = root.join(format!("pair-{pair:03}")).join(arm);
    fs::create_dir_all(&directory).unwrap();
    let allocation = format!(
        r#"{{"entries":[{{"identity":"{IDENTITY}","results":{{"alloc_tracker":{{"metrics":{{"Allocations":{{"value":2}},"Allocated bytes":{{"value":{bytes}}}}},"raw_artifacts":[]}}}}}}]}}"#
    );
    fs::write(directory.join("allocation.json"), &allocation).unwrap();
    let policy = if arm == "system" {
        "system"
    } else {
        "mimalloc"
    };
    let observation = json!({
        "identity": IDENTITY,
        "observation": {
            "timing": {"policy": policy, "inner_backend": policy},
            "case": case(IDENTITY),
            "host": {"power_source": "ac", "thermal_state": "nominal", "competing_cpu_percent": 1.0},
            "phases": {"ready": 10},
            "cpu": {"user_seconds": 0.5, "system_seconds": 0.25},
            "frames": {"rendered": frames},
            "os_memory": {"rss_bytes": 1024, "physical_footprint_bytes": 2048}
        }
    });
    fs::write(
        directory.join("observations.jsonl"),
        format!("{observation}\n"),
    )
    .unwrap();
    let binary = root.join("binaries").join(arm);
    fs::write(&binary, format!("{arm} executable")).unwrap();
    evidence::write_json(
        &directory.join("meta.json"),
        &Invocation {
            pair,
            arm: arm.to_owned(),
            target: format!("p:{arm}:"),
            policy: if arm == "system" {
                AllocatorPolicy::System
            } else {
                AllocatorPolicy::Mimalloc
            },
            inner_backend: policy.to_owned(),
            features: Vec::new(),
            executable_sha256: sha256(&fs::read(&binary).unwrap()),
            exit_code: Some(0),
            allocation_sha256: Some(sha256(allocation.as_bytes())),
            observations_sha256: Some(sha256(
                &fs::read(directory.join("observations.jsonl")).unwrap(),
            )),
            started_unix_ms: u64::from(pair) * 4 + u64::from((pair % 2 == 1) != (arm == "system")),
            finished_unix_ms: u64::from(pair) * 4
                + u64::from((pair % 2 == 1) != (arm == "system"))
                + 1,
        },
    )
    .unwrap();
}

fn refresh_receipt(root: &Path) {
    let raw = fs::read(root.join("declaration.json")).unwrap();
    let declaration = Declaration::parse(std::str::from_utf8(&raw).unwrap()).unwrap();
    let mut invocations = BTreeMap::new();
    for pair in 1..=declaration.pairs {
        for name in ["system", "candidate"] {
            let relative = format!("pair-{pair:03}/{name}/meta.json");
            invocations.insert(
                relative.clone(),
                sha256(&fs::read(root.join(relative)).unwrap()),
            );
        }
    }
    evidence::write_json(
        &root.join("receipt.json"),
        &Receipt {
            format_version: 1,
            declaration_sha256: sha256(&raw),
            provenance_sha256: sha256(&fs::read(root.join("provenance.txt")).unwrap()),
            invocations,
        },
    )
    .unwrap();
}

fn run(pairs: u32) -> Run {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().to_path_buf();
    fs::create_dir(root.join("binaries")).unwrap();
    let raw = declaration(pairs, 0);
    fs::write(root.join("declaration.json"), &raw).unwrap();
    fs::write(root.join("provenance.txt"), "source and toolchain fixture").unwrap();
    for pair in 1..=pairs {
        write_arm(&root, pair, "system", 1000, 512);
        write_arm(&root, pair, "candidate", 800, 512);
    }
    refresh_receipt(&root);
    Run { _temp: temp, root }
}

#[test]
fn metadata_tampering_is_rejected_without_rebinding_the_receipt() {
    let fixture = run(8);
    let path = fixture.root.join("pair-001/system/meta.json");
    let mut bytes = fs::read(&path).unwrap();
    bytes.push(b' ');
    fs::write(path, bytes).unwrap();
    assert!(
        read_run(&fixture.root)
            .unwrap_err()
            .to_string()
            .contains("metadata digest mismatch")
    );
}

#[test]
fn changed_target_features_order_host_and_effective_parameters_are_rejected() {
    for (field, value) in [
        ("target", json!("p:other:")),
        ("features", json!(["other"])),
        ("started_unix_ms", json!(0)),
    ] {
        let fixture = run(8);
        let path = fixture.root.join("pair-002/system/meta.json");
        let mut invocation: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        invocation[field] = value;
        evidence::write_json(&path, &invocation).unwrap();
        refresh_receipt(&fixture.root);
        assert!(read_run(&fixture.root).is_err(), "{field}");
    }
    for (field, value) in [
        (
            "host",
            json!({"power_source": "battery", "thermal_state": "nominal", "competing_cpu_percent": 1.0}),
        ),
        (
            "host",
            json!({"power_source": "ac", "thermal_state": "nominal", "competing_cpu_percent": 11.0}),
        ),
        (
            "host",
            json!({"power_source": "ac", "thermal_state": "critical", "competing_cpu_percent": 1.0}),
        ),
        ("case", case("g/other")),
    ] {
        let fixture = run(8);
        let path = fixture.root.join("pair-001/system/observations.jsonl");
        let mut observation: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        observation["observation"][field] = value;
        fs::write(&path, format!("{observation}\n")).unwrap();
        let meta = fixture.root.join("pair-001/system/meta.json");
        let mut invocation: Value = serde_json::from_slice(&fs::read(&meta).unwrap()).unwrap();
        invocation["observations_sha256"] = json!(sha256(&fs::read(&path).unwrap()));
        evidence::write_json(&meta, &invocation).unwrap();
        refresh_receipt(&fixture.root);
        assert!(read_run(&fixture.root).is_err(), "{field}");
    }
}

#[test]
fn a_complete_run_decides_every_declared_case() {
    let fixture = run(8);
    let (declaration, digest, pairs) = read_run(&fixture.root).unwrap();
    assert_eq!(declaration.pairs, 8);
    assert_eq!(
        digest,
        sha256(&fs::read(fixture.root.join("declaration.json")).unwrap())
    );
    assert_eq!(pairs.len(), 8);
    let decision = decide(&declaration, &digest, &pairs);
    assert_eq!(decision.cases[0].verdict, Verdict::Candidate);
    assert_eq!(
        decision.cases[0].metrics["allocated_bytes"].outcome,
        Outcome::Improved
    );
}

#[test]
fn missing_duplicated_and_failed_invocations_prevent_qualification() {
    let missing = run(8);
    fs::remove_dir_all(missing.root.join("pair-008/candidate")).unwrap();
    assert!(read_run(&missing.root).is_err());

    let duplicated = run(8);
    fs::create_dir(duplicated.root.join("pair-009")).unwrap();
    assert!(read_run(&duplicated.root).is_err());

    let retried = run(8);
    fs::rename(
        retried.root.join("pair-008/candidate"),
        retried.root.join("pair-008/candidate-again"),
    )
    .unwrap();
    assert!(read_run(&retried.root).is_err());

    let failed = run(8);
    let meta = failed.root.join("pair-002/system/meta.json");
    let mut value: Value = serde_json::from_slice(&fs::read(&meta).unwrap()).unwrap();
    value["exit_code"] = json!(1);
    evidence::write_json(&meta, &value).unwrap();
    refresh_receipt(meta.parent().unwrap().parent().unwrap().parent().unwrap());
    let error = read_run(&failed.root).unwrap_err();
    assert!(
        format!("{error:#}").contains("did not exit successfully"),
        "{error:#}"
    );
}

#[test]
fn a_changed_artifact_or_declaration_digest_is_rejected() {
    for name in ["allocation.json", "observations.jsonl"] {
        let changed = run(8);
        let path = changed.root.join("pair-003/candidate").join(name);
        let mut bytes = fs::read(&path).unwrap();
        bytes.extend_from_slice(b" ");
        fs::write(&path, bytes).unwrap();
        let error = read_run(&changed.root).unwrap_err();
        assert!(
            format!("{error:#}").contains("digest mismatch"),
            "{name}: {error:#}"
        );
    }
    let rebound = run(8);
    let meta = rebound.root.join("pair-003/candidate/meta.json");
    let mut value: Value = serde_json::from_slice(&fs::read(&meta).unwrap()).unwrap();
    value["allocation_sha256"] = json!("0".repeat(64));
    evidence::write_json(&meta, &value).unwrap();
    refresh_receipt(meta.parent().unwrap().parent().unwrap().parent().unwrap());
    let error = read_run(&rebound.root).unwrap_err();
    assert!(
        format!("{error:#}").contains("digest mismatch"),
        "{error:#}"
    );
    let binary = run(8);
    fs::write(binary.root.join("binaries/candidate"), "replaced").unwrap();
    let error = read_run(&binary.root).unwrap_err();
    assert!(
        format!("{error:#}").contains("executable digest mismatch"),
        "{error:#}"
    );
    let rebound = run(8);
    fs::write(rebound.root.join("declaration.json"), declaration(9, 0)).unwrap();
    let error = read_run(&rebound.root).unwrap_err();
    assert!(
        format!("{error:#}").contains("declaration digest mismatch"),
        "{error:#}"
    );
}

#[test]
fn backend_misattribution_and_unestablished_selection_are_rejected() {
    let misattributed = run(8);
    let path = misattributed
        .root
        .join("pair-001/candidate/observations.jsonl");
    let observation = json!({
        "identity": IDENTITY,
        "observation": {
            "timing": {"policy": "mimalloc", "inner_backend": "system"},
            "case": case(IDENTITY),
            "host": {"power_source": "ac", "thermal_state": "nominal", "competing_cpu_percent": 1.0},
            "phases": {"ready": 10},
            "cpu": {"user_seconds": 0.5, "system_seconds": 0.25},
            "frames": {"rendered": 512},
            "os_memory": {"rss_bytes": 1024}
        }
    });
    fs::write(&path, format!("{observation}\n")).unwrap();
    let meta = misattributed.root.join("pair-001/candidate/meta.json");
    let mut value: Value = serde_json::from_slice(&fs::read(&meta).unwrap()).unwrap();
    value["observations_sha256"] = json!(sha256(&fs::read(&path).unwrap()));
    evidence::write_json(&meta, &value).unwrap();
    refresh_receipt(meta.parent().unwrap().parent().unwrap().parent().unwrap());
    let error = read_run(&misattributed.root).unwrap_err();
    assert!(
        format!("{error:#}").contains("allocator selection"),
        "{error:#}"
    );

    let unestablished = run(8);
    let path = unestablished
        .root
        .join("pair-001/system/observations.jsonl");
    let observation = json!({
        "identity": IDENTITY,
        "observation": {
            "case": case(IDENTITY),
            "host": {"power_source": "ac", "thermal_state": "nominal", "competing_cpu_percent": 1.0},
            "phases": {"ready": 10},
            "cpu": {"user_seconds": 0.5, "system_seconds": 0.25},
            "frames": {"rendered": 512},
            "os_memory": {"rss_bytes": 1024}
        }
    });
    fs::write(&path, format!("{observation}\n")).unwrap();
    let meta = unestablished.root.join("pair-001/system/meta.json");
    let mut value: Value = serde_json::from_slice(&fs::read(&meta).unwrap()).unwrap();
    value["observations_sha256"] = json!(sha256(&fs::read(&path).unwrap()));
    evidence::write_json(&meta, &value).unwrap();
    refresh_receipt(meta.parent().unwrap().parent().unwrap().parent().unwrap());
    let error = read_run(&unestablished.root).unwrap_err();
    assert!(
        format!("{error:#}").contains("exactly one allocator selection"),
        "{error:#}"
    );
}

#[test]
fn a_second_allocator_registration_is_rejected() {
    let fixture = run(8);
    let path = fixture.root.join("pair-001/candidate/observations.jsonl");
    let observation = json!({
        "identity": IDENTITY,
        "observation": {
            "timing": {"policy": "mimalloc", "inner_backend": "mimalloc"},
            "case": case(IDENTITY),
            "host": {"power_source": "ac", "thermal_state": "nominal", "competing_cpu_percent": 1.0},
            "allocator": {"policy": "system", "inner_backend": "system"},
            "phases": {"ready": 10},
            "cpu": {"user_seconds": 0.5, "system_seconds": 0.25},
            "frames": {"rendered": 512},
            "os_memory": {"rss_bytes": 1024}
        }
    });
    fs::write(&path, format!("{observation}\n")).unwrap();
    let meta = fixture.root.join("pair-001/candidate/meta.json");
    let mut value: Value = serde_json::from_slice(&fs::read(&meta).unwrap()).unwrap();
    value["observations_sha256"] = json!(sha256(&fs::read(&path).unwrap()));
    evidence::write_json(&meta, &value).unwrap();
    refresh_receipt(meta.parent().unwrap().parent().unwrap().parent().unwrap());
    let error = read_run(&fixture.root).unwrap_err();
    assert!(
        format!("{error:#}").contains("multiple allocator registrations"),
        "{error:#}"
    );
}

#[test]
fn arms_that_did_different_work_are_rejected() {
    let fixture = run(8);
    let path = fixture.root.join("pair-004/candidate/observations.jsonl");
    let observation = json!({
        "identity": IDENTITY,
        "observation": {
            "timing": {"policy": "mimalloc", "inner_backend": "mimalloc"},
            "case": case(IDENTITY),
            "host": {"power_source": "ac", "thermal_state": "nominal", "competing_cpu_percent": 1.0},
            "phases": {"ready": 10},
            "cpu": {"user_seconds": 0.5, "system_seconds": 0.25},
            "frames": {"rendered": 256},
            "os_memory": {"rss_bytes": 1024}
        }
    });
    fs::write(&path, format!("{observation}\n")).unwrap();
    let meta = fixture.root.join("pair-004/candidate/meta.json");
    let mut value: Value = serde_json::from_slice(&fs::read(&meta).unwrap()).unwrap();
    value["observations_sha256"] = json!(sha256(&fs::read(&path).unwrap()));
    evidence::write_json(&meta, &value).unwrap();
    refresh_receipt(meta.parent().unwrap().parent().unwrap().parent().unwrap());
    let error = read_run(&fixture.root).unwrap_err();
    assert!(
        format!("{error:#}").contains("different frame counts"),
        "{error:#}"
    );
}

#[test]
fn a_case_without_its_required_observations_is_rejected() {
    for missing in ["phases", "frames", "cpu", "os_memory", "case", "host"] {
        let fixture = run(8);
        let path = fixture.root.join("pair-001/system/observations.jsonl");
        let mut observation: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        observation["observation"]
            .as_object_mut()
            .unwrap()
            .remove(missing);
        fs::write(&path, format!("{observation}\n")).unwrap();
        let meta = fixture.root.join("pair-001/system/meta.json");
        let mut value: Value = serde_json::from_slice(&fs::read(&meta).unwrap()).unwrap();
        value["observations_sha256"] = json!(sha256(&fs::read(&path).unwrap()));
        evidence::write_json(&meta, &value).unwrap();
        refresh_receipt(meta.parent().unwrap().parent().unwrap().parent().unwrap());
        assert!(read_run(&fixture.root).is_err(), "{missing}");
    }
}

#[test]
fn system_only_policy_evidence_cannot_qualify_the_candidate_arm() {
    let fixture = run(8);
    let path = fixture.root.join("pair-001/candidate/observations.jsonl");
    let observation = json!({
        "identity": IDENTITY,
        "observation": {
            "timing": {"policy": "mimalloc", "inner_backend": "mimalloc"},
            "case": case(IDENTITY),
            "host": {"power_source": "ac", "thermal_state": "nominal", "competing_cpu_percent": 1.0},
            "heap": {
                "held_bytes": 0,
                "peak_bytes": 0,
                "baseline_bytes": 64,
                "window": "reset_peak; one process; live_bytes; peak_bytes",
                "policy": "counting",
                "inner_backend": "system"
            },
            "phases": {"ready": 10},
            "cpu": {"user_seconds": 0.5, "system_seconds": 0.25},
            "frames": {"rendered": 512},
            "os_memory": {"rss_bytes": 1024}
        }
    });
    fs::write(&path, format!("{observation}\n")).unwrap();
    let meta = fixture.root.join("pair-001/candidate/meta.json");
    let mut value: Value = serde_json::from_slice(&fs::read(&meta).unwrap()).unwrap();
    value["observations_sha256"] = json!(sha256(&fs::read(&path).unwrap()));
    evidence::write_json(&meta, &value).unwrap();
    refresh_receipt(meta.parent().unwrap().parent().unwrap().parent().unwrap());
    let error = read_run(&fixture.root).unwrap_err();
    assert!(
        format!("{error:#}").contains("guard/heap observation"),
        "{error:#}"
    );
}

#[test]
fn passing_callback_tail_does_not_bypass_host_policy_or_inconclusive_verdict() {
    let fixture = run(8);
    let mixed_pairs: Vec<_> = (1..=8)
        .map(|i| pair(i, 1000.0, if i % 2 == 0 { 800.0 } else { 1150.0 }))
        .collect();
    assert_eq!(
        decide_pairs(&declaration(8, 0), &mixed_pairs).cases[0].verdict,
        Verdict::Inconclusive
    );

    let path = fixture.root.join("pair-001/candidate/observations.jsonl");
    let mut obs: Value = serde_json::from_slice(&fs::read(&path).expect("read obs")).expect("json");
    obs["observation"]["host"]["power_source"] = json!("battery");
    obs["observation"]["callback_tail"] = crate::callback_tail::sample_observation_json();
    fs::write(&path, format!("{obs}\n")).expect("write obs");
    let meta = fixture.root.join("pair-001/candidate/meta.json");
    let mut value: Value =
        serde_json::from_slice(&fs::read(&meta).expect("read meta")).expect("json");
    value["observations_sha256"] = json!(sha256(&fs::read(&path).expect("read obs bytes")));
    evidence::write_json(&meta, &value).expect("write meta");
    refresh_receipt(&fixture.root);
    assert!(read_run(&fixture.root).is_err());
}
