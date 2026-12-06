use std::{collections::BTreeSet, fs, path::Path};

use anyhow::{Context, Result, ensure};
use num_traits::AsPrimitive as _;
use serde_json::{Value, json};

use super::{
    admission::{self, Record},
    analysis::{self, Role, Sample, Verdict},
    declaration::{Arm, Build, Case, Declaration},
    receipt, runner,
};
use crate::bench::command::sha256;

pub(in crate::bench) fn report(directory: &Path, digest: &str) -> Result<()> {
    let value = inspect(directory, digest)?;
    println!("{}", serde_json::to_string_pretty(&value)?);
    ensure!(
        matches!(
            value["verdict"].as_str(),
            Some("Control" | "Improved" | "NoWorse")
        ),
        "sealed native evidence is nonpassing"
    );
    Ok(())
}

pub(super) fn inspect(directory: &Path, digest: &str) -> Result<Value> {
    let receipt = receipt::verify(directory, digest)?;
    let run = directory.join("run");
    let (mut declaration, raw) = Declaration::read(&run.join("declaration.json"))?;
    let stored: Value = serde_json::from_slice(&fs::read(run.join("decision.json"))?)?;
    ensure!(
        stored["declaration_sha256"] == sha256(&raw),
        "native decision declaration mismatch"
    );
    let untimed = stored["untimed"]
        .as_bool()
        .context("native decision timing scope")?;
    let sequence: Value = serde_json::from_slice(&fs::read(run.join("sequence.json"))?)?;
    ensure!(
        sequence == json!(analysis::orders()),
        "native process sequence differs from the frozen protocol"
    );
    validate_builds(&declaration, &run, directory)?;
    receipt::relocate(&mut declaration, directory, &receipt)?;
    let observed: BTreeSet<_> = fs::read_dir(&run)?
        .map(|e| Ok(e?.file_name().to_string_lossy().into_owned()))
        .collect::<Result<_>>()?;
    let expected: BTreeSet<_> = (0..declaration.cases.len())
        .map(|i| format!("case-{i:03}"))
        .collect();
    ensure!(
        observed
            .iter()
            .filter(|n| n.starts_with("case-"))
            .cloned()
            .collect::<BTreeSet<_>>()
            == expected,
        "native case count/set mismatch"
    );
    let mut cases = Vec::new();
    let mut required = Vec::new();
    let mut observations = Vec::new();
    for (index, case) in declaration.cases.iter().enumerate() {
        let path = run.join(format!("case-{index:03}"));
        let (verdict, analysis, details) = reproduce(case, &declaration, &path, &run, untimed)?;
        if case.required {
            required.push((if untimed { Role::Control } else { case.role }, verdict));
        }
        cases.push(json!({"id":case.id,"required":case.required,"role":case.role,"cost_scope":if case.equal_output{"equal-output-contract"}else{"native-api"},"verdict":verdict,"analysis":analysis}));
        observations.push(json!({"id":case.id,"observations":details}));
    }
    let verdict = analysis::combine(&required);
    let reproduced = json!({"declaration_sha256":sha256(&raw),"untimed":untimed,"verdict":verdict,"cases":cases});
    ensure!(
        reproduced == stored,
        "native unrounded verdict/report does not reproduce from retained work"
    );
    Ok(
        json!({"format_version":1,"receipt_sha256":digest,"verdict":verdict,"untimed":untimed,
        "acceptance_scope":if untimed{"untimed admission only; no cost acceptance"}else{"frozen declared native scope; no whole-product claim"},
        "decision":reproduced,"observations":observations,"external_sdk_identities":receipt.external_sdks,
        "source_builds":declaration.builds,"interval_scope":"approximate conditional 95% L1/L3/L5; no outlier deletion or implicit margin"}),
    )
}

fn validate_builds(declaration: &Declaration, run: &Path, directory: &Path) -> Result<()> {
    for (name, build) in &declaration.builds {
        let retained: Build = serde_json::from_slice(&fs::read(
            directory.join("builds").join(name).join("build.json"),
        )?)?;
        let executed: Build =
            serde_json::from_slice(&fs::read(run.join(format!("{name}-build.json")))?)?;
        ensure!(
            retained == *build && executed == *build,
            "native source/build identity mismatch"
        );
        ensure!(
            sha256(&fs::read(run.join(name))?) == build.executable_sha256,
            "native executable identity mismatch"
        );
        let raw = fs::read(run.join(format!("{name}-inventory.json")))?;
        ensure!(
            sha256(&raw) == build.inventory_sha256,
            "native inventory identity mismatch"
        );
        admission::inventory(&raw)?;
    }
    Ok(())
}

fn reproduce(
    case: &Case,
    declaration: &Declaration,
    path: &Path,
    run: &Path,
    untimed: bool,
) -> Result<(Verdict, Option<analysis::Analysis>, Value)> {
    let allowed: BTreeSet<_> = [
        "admit-reference",
        "admit-candidate",
        "warmup-reference",
        "warmup-candidate",
    ]
    .into_iter()
    .map(str::to_owned)
    .chain((0..30).flat_map(|b| (0..4).map(move |p| format!("block-{b:02}-{p}"))))
    .collect();
    for entry in fs::read_dir(path)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            ensure!(
                allowed.contains(entry.file_name().to_str().context("native attempt name")?),
                "unexpected native attempt; fixed cardinality violated"
            );
        }
    }
    let admission = admit(case, declaration, path, run);
    let admitted = match admission {
        Ok(v) => v,
        Err(_) => Verdict::Invalid,
    };
    let started: Vec<_> = fs::read_dir(path)?
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with("block-") || n.starts_with("warmup-"))
        .collect();
    if untimed || !matches!(admitted, Verdict::Control) {
        ensure!(
            started.is_empty(),
            "unadmitted/untimed native case contains timing attempts"
        );
        return Ok((admitted, None, json!({"measured_processes":0})));
    }
    let guard = runner::guards(case, declaration).unwrap_or(Verdict::Invalid);
    if !matches!(guard, Verdict::Control) {
        ensure!(
            started.is_empty(),
            "native timing began without admitted owner guards"
        );
        return Ok((guard, None, json!({"measured_processes":0})));
    }
    match samples(case, declaration, path) {
        Ok((samples, observations)) => {
            let result = analysis::analyze(case.role, &samples);
            let details = json!({"measured_processes":samples.len(),"started_measured_processes":started.iter().filter(|n|n.starts_with("block-")).count(),"order_sensitivity":order_sensitivity(&samples),"raw":observations});
            Ok((result.verdict, Some(result), details))
        }
        Err(_) => Ok((
            Verdict::Invalid,
            None,
            json!({"measured_processes":started.iter().filter(|n|n.starts_with("block-")).count(),"read_error":true}),
        )),
    }
}

fn admit(case: &Case, declaration: &Declaration, path: &Path, run: &Path) -> Result<Verdict> {
    ensure!(
        sha256(&fs::read(path.join("input"))?) == case.input.sha256,
        "native retained input mismatch"
    );
    let mut captures = Vec::new();
    for (name, arm) in [
        ("reference", &case.reference),
        ("candidate", &case.candidate),
    ] {
        let raw = fs::read(run.join(format!("{}-inventory.json", arm.source)))?;
        let inventory = admission::inventory(&raw)?;
        let entry = inventory
            .as_array()
            .context("native inventory")?
            .iter()
            .find(|e| e["id"] == arm.id)
            .context("native declared arm absent")?;
        if entry["status"] == "unavailable" {
            return Ok(Verdict::Unavailable);
        }
        ensure!(
            entry["precision"] == arm.precision,
            "native inventory precision mismatch"
        );
        let Some((record, _)) = runner::read_invocation(
            &path.join(format!("admit-{name}")),
            arm,
            case,
            true,
            &declaration.builds[&arm.source].executable_sha256,
        )?
        else {
            return Ok(Verdict::Invalid);
        };
        let capture = fs::read(path.join(format!("{name}.pcm")))?;
        if admission::verify_pcm(
            case,
            &arm.truth,
            &record,
            &capture,
            &arm.truth.artifact.read()?,
        )
        .is_err()
        {
            return Ok(Verdict::RejectedSafety);
        }
        captures.push(record.pcm_sha256);
    }
    ensure!(
        !case.equal_output || captures[0] == captures[1],
        "native equal-output contract mismatch"
    );
    Ok(Verdict::Control)
}

fn samples(
    case: &Case,
    declaration: &Declaration,
    path: &Path,
) -> Result<(Vec<Sample>, Vec<Value>)> {
    for (name, arm) in [
        ("warmup-reference", &case.reference),
        ("warmup-candidate", &case.candidate),
    ] {
        if read(&path.join(name), arm, case, declaration)?.is_none() {
            return Ok((Vec::new(), Vec::new()));
        }
    }
    let mut samples = Vec::new();
    let mut observations = Vec::new();
    for (block, order) in analysis::orders().iter().enumerate() {
        for (position, candidate) in order.iter().copied().enumerate() {
            let arm = if candidate {
                &case.candidate
            } else {
                &case.reference
            };
            let directory = path.join(format!("block-{block:02}-{position}"));
            let Some((record, process)) = read(&directory, arm, case, declaration)? else {
                observations.push(json!({"block":block,"position":position,"candidate":candidate,"accepted":false,"attempt":serde_json::from_slice::<Value>(&fs::read(directory.join("attempt.json"))?)?}));
                continue;
            };
            let process_cpu = process["user_seconds"]
                .as_f64()
                .context("native user CPU")?
                + process["system_seconds"]
                    .as_f64()
                    .context("native system CPU")?;
            let process_wall = process["wall_seconds"]
                .as_f64()
                .context("native process wall")?;
            let frames: f64 = record.frames.as_();
            let seconds = frames / f64::from(record.sample_rate);
            samples.push(Sample {
                block,
                position,
                candidate,
                frames: record.frames,
                sample_rate: record.sample_rate,
                phase_cpu: record.phase.user_seconds + record.phase.system_seconds,
                phase_wall: record.phase.wall_seconds,
                process_cpu,
                process_wall,
            });
            observations.push(json!({"block":block,"position":position,"candidate":candidate,"accepted":true,"frames":record.frames,"calls":record.calls,"phase_cpu_per_media_second":(record.phase.user_seconds+record.phase.system_seconds)/seconds,"phase_wall_seconds":record.phase.wall_seconds,"open_seconds":record.phase.open_seconds,"ttfa_seconds":record.phase.ttfa_seconds,"process_cpu_seconds":process_cpu,"process_wall_seconds":process_wall,"topology":record.topology,"stages":record.stages,"os_memory":memory(&directory)?}));
        }
    }
    Ok((samples, observations))
}

fn read(
    path: &Path,
    arm: &Arm,
    case: &Case,
    declaration: &Declaration,
) -> Result<Option<(Record, Value)>> {
    runner::read_invocation(
        path,
        arm,
        case,
        false,
        &declaration.builds[&arm.source].executable_sha256,
    )
}

fn memory(directory: &Path) -> Result<Value> {
    let path = directory.join("memory.jsonl");
    if !path.exists() {
        return Ok(json!({"status":"unavailable","scope":"observer did not supply OS memory"}));
    }
    let mut final_sample = Value::Null;
    let mut peak: Option<u64> = None;
    for line in fs::read_to_string(path)?.lines() {
        let row: Value = serde_json::from_str(line)?;
        if let Some(value) = row["lifetime_peak_physical_footprint_bytes"].as_u64() {
            peak = Some(peak.map_or(value, |previous| previous.max(value)));
        }
        if row["phase"] == "final_after_exit_before_reap" {
            final_sample = row;
        }
    }
    Ok(
        json!({"status":if peak.is_some() && !final_sample.is_null(){"measured"}else{"unavailable"},"scope":"direct child OS footprint; not Rust allocations","lifetime_peak_physical_footprint_bytes":peak,"final_after_exit_before_reap":final_sample}),
    )
}

fn order_sensitivity(samples: &[Sample]) -> Value {
    if samples.len() != 120 {
        return Value::Null;
    }
    let mut output = Vec::new();
    for (label, pattern) in [
        ("ABBA", [false, true, true, false]),
        ("BAAB", [true, false, false, true]),
    ] {
        let mut cpu = Vec::new();
        let mut wall = Vec::new();
        for (block, _) in analysis::orders()
            .iter()
            .enumerate()
            .filter(|(_, o)| **o == pattern)
        {
            let mut c = 0.0;
            let mut w = 0.0;
            for sample in samples.iter().filter(|s| s.block == block) {
                let sign = if sample.candidate { 0.5 } else { -0.5 };
                let frames: f64 = sample.frames.as_();
                let seconds = frames / f64::from(sample.sample_rate);
                c += sign * (sample.phase_cpu / seconds).ln();
                w += sign * (sample.phase_wall / seconds).ln();
            }
            cpu.push(c);
            wall.push(w);
        }
        cpu.sort_by(f64::total_cmp);
        wall.sort_by(f64::total_cmp);
        output.push(json!({"order":label,"blocks":cpu.len(),"phase_cpu_ratio":cpu[7].exp(),"phase_wall_ratio":wall[7].exp(),"scope":"order-specific point estimates; never substitute for all L1/L3/L5 bounds"}));
    }
    json!(output)
}
