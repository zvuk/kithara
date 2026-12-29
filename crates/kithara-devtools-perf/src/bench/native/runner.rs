use std::{
    collections::BTreeMap, fs, fs::File, io::BufReader, path::Path, process::Command, time::Instant,
};

use anyhow::{Context, Result, ensure};
use cargo_metadata::{Message, MetadataCommand};
use kithara_devtools_context::Ctx;
use serde_json::{Value, json};
use tempfile::Builder;

use super::{
    admission::{self, Record},
    analysis::{self, Role, Sample, Verdict},
    declaration::{Arm, Build, Case, Declaration, Purpose},
};
use crate::{
    bench::{
        command::{Log, Request, sha256},
        executable::{Binary, build},
        result::AllocatorPolicy,
        source::{Sources, build_provenance, clean_commit, metadata, select_native},
    },
    evidence,
};

struct Built {
    binary: Binary,
    identity: Build,
    inventory: Value,
}

pub(in crate::bench) fn run(ctx: &Ctx, request: &Request, execute: bool) -> Result<()> {
    ensure!(
        cfg!(any(target_os = "macos", target_os = "linux")),
        "native observer unavailable on this platform"
    );
    ensure!(
        request.filter.is_empty()
            && request.allocator_policy == AllocatorPolicy::System
            && std::env::var_os("BENCH_PREFLIGHT").is_none(),
        "native mode uses its own declaration, no filter/allocator/ordinary preflight"
    );
    let path = request
        .native_preflight
        .as_ref()
        .or(request.native_declaration.as_ref());
    ensure!(
        execute == path.is_some(),
        "native build is compile-only; native run requires --native-preflight or --native-declaration"
    );
    let declaration = path.map(|path| Declaration::read(path)).transpose()?;
    let parent = ctx.root.join("bench-results");
    fs::create_dir_all(&parent)?;
    let results = Builder::new()
        .prefix("native-decode-")
        .tempdir_in(parent)?
        .keep();
    let mut log = Log::create(&results.join("run.log"))?;
    log.line(&format!("Native evidence: {}", results.display()))?;
    let sources = Sources::prepare(ctx, request, false, &mut log)?;
    let raw = declaration
        .as_ref()
        .map_or(&[][..], |(_, raw)| raw.as_slice());
    fs::write(results.join("declaration.json"), raw)?;
    fs::write(
        results.join("provenance.txt"),
        build_provenance(ctx, &sources, &sha256(raw), &mut log)?,
    )?;
    let built = prepare(
        ctx,
        request,
        &sources,
        declaration.as_ref().map(|(d, _)| d),
        &results,
        &mut log,
    )?;
    let Some((declaration, _)) = declaration.as_ref() else {
        return log.line("native-decode build complete; no workloads executed");
    };
    evidence::write_json(&results.join("sequence.json"), &analysis::orders())?;
    run_cases(
        declaration,
        &built,
        &results,
        request.native_preflight.is_some(),
        &sha256(raw),
        &mut log,
    )
}

fn prepare(
    ctx: &Ctx,
    request: &Request,
    sources: &Sources,
    declaration: Option<&Declaration>,
    results: &Path,
    log: &mut Log,
) -> Result<BTreeMap<String, Built>> {
    let mut built = BTreeMap::new();
    for (name, root) in [
        ("head", Some(sources.head.as_path())),
        ("base", sources.base.as_deref()),
    ] {
        let Some(root) = root else { continue };
        let available = metadata(root, ctx.config.tools.program("cargo"))?;
        let selected = select_native(&available, &request.target)?;
        ensure!(
            selected.len() == 1 && !request.target.is_empty(),
            "native mode requires exactly one manifest-owned --bench-target"
        );
        let target = &selected[0];
        let source_before = clean_commit(root, log)?;
        let cargo = results.join(format!("{name}-cargo.jsonl"));
        let binary = if let Some(declaration) = declaration {
            let pinned = declaration
                .builds
                .get(name)
                .context("declared native build missing")?;
            for (path, digest) in &pinned.libraries {
                ensure!(
                    sha256(&fs::read(path)?) == *digest,
                    "native dependency changed before admission"
                );
            }
            Binary::native_reuse(&pinned.executable, &pinned.target_dir, root, ctx, log)?
        } else {
            build(
                root,
                target,
                &results.join(format!("build-{name}")),
                ctx,
                Some(&cargo),
                log,
            )?
        };
        let digest = binary.retain(&results.join(name))?;
        if let Some(declaration) = declaration {
            ensure!(
                declaration.builds[name].executable_sha256 == digest,
                "native executable changed before admission"
            );
        }
        let listed = log.output(binary.command(results).arg("--list"), true)?;
        fs::write(
            results.join(format!("{name}-inventory.json")),
            &listed.stdout,
        )?;
        let inventory = admission::inventory(&listed.stdout)?;
        let rustc = log.output(
            Command::new(ctx.config.tools.program("rustc"))
                .arg("-vV")
                .current_dir(root),
            true,
        )?;
        let source_after = clean_commit(root, log)?;
        let source_sha = if source_before == source_after {
            source_before
        } else {
            None
        };
        let (executable, target_dir) = binary.native_artifact();
        let libraries = fs::read_dir(executable.parent().context("native executable directory")?)?
            .collect::<std::io::Result<Vec<_>>>()?
            .into_iter()
            .map(|entry| entry.path())
            .filter(|path| {
                path.extension()
                    .is_some_and(|ext| matches!(ext.to_str(), Some("dylib" | "so" | "dll")))
            })
            .map(|path| Ok((path.clone(), sha256(&fs::read(path)?))))
            .collect::<Result<BTreeMap<_, _>>>()?;
        let identity = Build {
            target: target.id(),
            executable: executable.to_owned(),
            target_dir: target_dir.to_owned(),
            libraries,
            source_sha,
            executable_sha256: digest,
            lock_sha256: sha256(&fs::read(root.join("Cargo.lock"))?),
            rustc: String::from_utf8(rustc.stdout)?,
            profile: "bench".to_owned(),
            features: target.features.clone(),
            inventory_sha256: sha256(&listed.stdout),
        };
        evidence::write_json(&results.join(format!("{name}-build.json")), &identity)?;
        if declaration.is_none() {
            let graph = MetadataCommand::new()
                .cargo_path(ctx.config.tools.program("cargo"))
                .current_dir(root)
                .other_options(vec!["--locked".to_owned()])
                .exec()?;
            evidence::write_json(&results.join(format!("{name}-resolve.json")), &graph)?;
            let mut units = Vec::new();
            for message in Message::parse_stream(BufReader::new(File::open(cargo)?)) {
                if let Message::CompilerArtifact(a) = message? {
                    units.push(json!({"package":a.package_id,"target":a.target,"features":a.features,"profile":a.profile}));
                }
            }
            evidence::write_json(&results.join(format!("{name}-units.json")), &units)?;
        }
        built.insert(
            name.to_owned(),
            Built {
                binary,
                identity,
                inventory,
            },
        );
    }
    if let Some(declaration) = declaration {
        ensure!(
            declaration.builds.len() == built.len(),
            "declared source/build count mismatch"
        );
        for (name, arm) in &built {
            ensure!(
                declaration.builds.get(name) == Some(&arm.identity),
                "native build identity mismatch for {name}; use retained build.json"
            );
            let root = if name == "head" {
                sources.head.as_path()
            } else {
                sources.base.as_deref().context("native base")?
            };
            let status = log.output(
                Command::new("git")
                    .args(["status", "--porcelain", "--untracked-files=normal"])
                    .current_dir(root),
                true,
            )?;
            ensure!(
                status.stdout.is_empty(),
                "native admission requires a clean source checkout"
            );
        }
    }
    Ok(built)
}

fn run_cases(
    declaration: &Declaration,
    built: &BTreeMap<String, Built>,
    results: &Path,
    preflight: bool,
    digest: &str,
    log: &mut Log,
) -> Result<()> {
    let mut decisions = Vec::new();
    let mut required = Vec::new();
    for (index, case) in declaration.cases.iter().enumerate() {
        let directory = results.join(format!("case-{index:03}"));
        fs::create_dir(&directory)?;
        let result = admit(case, built, &directory, log);
        let verdict = match result {
            Ok(verdict) => verdict,
            Err(error) => {
                fs::write(directory.join("admission-error.txt"), format!("{error:#}"))?;
                Verdict::Invalid
            }
        };
        let mut analysis = None;
        let mut verdict = verdict;
        if matches!(verdict, Verdict::Control) && !preflight {
            verdict = match guards(case, declaration) {
                Ok(v) => v,
                Err(error) => {
                    fs::write(directory.join("guard-error.txt"), format!("{error:#}"))?;
                    Verdict::Invalid
                }
            };
            if matches!(verdict, Verdict::Control) {
                match collect(case, built, &directory, log) {
                    Ok(samples) => {
                        let report = analysis::analyze(case.role, &samples);
                        verdict = report.verdict;
                        analysis = Some(report);
                    }
                    Err(error) => {
                        fs::write(
                            directory.join("measurement-error.txt"),
                            format!("{error:#}"),
                        )?;
                        verdict = Verdict::Invalid;
                    }
                }
            }
        }
        log.line(&format!("native {}: {verdict:?}", case.id))?;
        if case.required {
            required.push((case.role, verdict));
        }
        decisions.push(json!({"id":case.id,"required":case.required,"role":case.role,"cost_scope":if case.equal_output {"equal-output-contract"}else{"native-api"},"verdict":verdict,"analysis":analysis}));
    }
    let verdict = if preflight {
        analysis::combine(
            &required
                .iter()
                .map(|(_, v)| (Role::Control, *v))
                .collect::<Vec<_>>(),
        )
    } else {
        analysis::combine(&required)
    };
    evidence::write_json(
        &results.join("decision.json"),
        &json!({"declaration_sha256":digest,"untimed":preflight,"verdict":verdict,"cases":decisions}),
    )?;
    log.line(&format!(
        "native-mode-admission-controls: {verdict:?}; {}",
        results.display()
    ))?;
    ensure!(
        matches!(
            verdict,
            Verdict::Control | Verdict::Improved | Verdict::NoWorse
        ),
        "native result is {verdict:?}; retained {}",
        results.display()
    );
    Ok(())
}

fn admit(
    case: &Case,
    built: &BTreeMap<String, Built>,
    directory: &Path,
    log: &mut Log,
) -> Result<Verdict> {
    let input = case.input.read()?;
    fs::write(directory.join("input"), input)?;
    let mut captures = Vec::new();
    for (name, arm) in control_arms(case) {
        let binary = &built[&arm.source];
        if !admission::arm_available(&binary.inventory, arm)? {
            return Ok(Verdict::Unavailable);
        }
        let truth = arm.truth.artifact.read()?;
        let capture = directory.join(format!("{name}.pcm"));
        let invocation = directory.join(format!("admit-{name}"));
        fs::create_dir(&invocation)?;
        let Some((record, _)) = invoke(
            binary,
            arm,
            case,
            &directory.join("input"),
            Some(&capture),
            &invocation,
            log,
        )?
        else {
            return Ok(Verdict::Invalid);
        };
        if let Err(error) =
            admission::verify_pcm(case, &arm.truth, &record, &fs::read(&capture)?, &truth)
        {
            fs::write(directory.join("pcm-rejection.txt"), format!("{error:#}"))?;
            return Ok(Verdict::RejectedSafety);
        }
        captures.push(record.pcm_sha256);
    }
    ensure!(
        !case.equal_output || captures[0] == captures[1],
        "native f32 identity differs between controls"
    );
    Ok(Verdict::Control)
}

pub(super) fn guards(case: &Case, declaration: &Declaration) -> Result<Verdict> {
    let mut kinds = vec![
        "first_ready",
        "held_input",
        "seek_cancel",
        "resource",
        "completion",
    ];
    if declaration.purpose == Purpose::Competitive {
        kinds.push("shipping_artifact");
    }
    for kind in kinds {
        let Some(artifact) = case.guards.get(kind) else {
            return Ok(Verdict::Incomplete);
        };
        let receipt: Value = serde_json::from_slice(&artifact.read()?)?;
        ensure!(
            receipt["kind"] == kind
                && receipt["input_sha256"] == case.input.sha256
                && [&case.candidate, &case.reference]
                    .iter()
                    .all(|arm| receipt["source_shas"].as_array().is_some_and(
                        |s| s.contains(&json!(declaration.builds[&arm.source].source_sha))
                    )),
            "guard identity mismatch"
        );
        match receipt["passed"].as_bool() {
            Some(true) => {}
            Some(false) => return Ok(Verdict::RejectedSafety),
            None => return Ok(Verdict::Invalid),
        }
    }
    Ok(Verdict::Control)
}

fn collect(
    case: &Case,
    built: &BTreeMap<String, Built>,
    directory: &Path,
    log: &mut Log,
) -> Result<Vec<Sample>> {
    let input = directory.join("input");
    for (name, arm) in warmup_arms(case) {
        let path = directory.join(name);
        fs::create_dir(&path)?;
        if invoke(&built[&arm.source], arm, case, &input, None, &path, log)?.is_none() {
            return Ok(Vec::new());
        }
    }
    let mut samples = Vec::new();
    for (block, order) in analysis::orders().iter().enumerate() {
        for (position, candidate) in order.iter().copied().enumerate() {
            let arm = if candidate {
                &case.candidate
            } else {
                &case.reference
            };
            let path = directory.join(format!("block-{block:02}-{position}"));
            fs::create_dir(&path)?;
            let Some((record, process)) =
                invoke(&built[&arm.source], arm, case, &input, None, &path, log)?
            else {
                continue;
            };
            samples.push(sample_of(
                (block, position, candidate),
                &record,
                &process,
                ["process user CPU", "process sys CPU", "process wall"],
            )?);
        }
    }
    Ok(samples)
}

/// Admission try names bound to the case's control arms.
pub(super) fn control_arms(case: &Case) -> [(&str, &Arm); 2] {
    [
        ("reference", &case.reference),
        ("candidate", &case.candidate),
    ]
}

fn process_times(process: &Value, labels: [&'static str; 3]) -> Result<(f64, f64)> {
    let [user_label, system_label, wall_label] = labels;
    let process_cpu = process["user_seconds"].as_f64().context(user_label)?
        + process["system_seconds"].as_f64().context(system_label)?;
    let process_wall = process["wall_seconds"].as_f64().context(wall_label)?;
    Ok((process_cpu, process_wall))
}

/// One measurement sample from a retained invocation record and process metrics.
pub(super) fn sample_of(
    slot: (usize, usize, bool),
    record: &Record,
    process: &Value,
    labels: [&'static str; 3],
) -> Result<Sample> {
    let (block, position, candidate) = slot;
    let (process_cpu, process_wall) = process_times(process, labels)?;
    Ok(Sample {
        block,
        position,
        candidate,
        frames: record.frames,
        sample_rate: record.sample_rate,
        phase_cpu: record.phase.user_seconds + record.phase.system_seconds,
        phase_wall: record.phase.wall_seconds,
        process_cpu,
        process_wall,
    })
}

/// Warmup try names bound to the case's control arms.
pub(super) fn warmup_arms(case: &Case) -> [(&str, &Arm); 2] {
    [
        ("warmup-reference", &case.reference),
        ("warmup-candidate", &case.candidate),
    ]
}

fn invoke(
    binary: &Built,
    arm: &Arm,
    case: &Case,
    input: &Path,
    capture: Option<&Path>,
    directory: &Path,
    log: &mut Log,
) -> Result<Option<(Record, Value)>> {
    let child = binary.binary.command(directory);
    let mut observer = Command::new(std::env::current_exe()?);
    observer.arg("measure-child");
    if cfg!(target_os = "macos") {
        observer
            .arg("--memory-samples")
            .arg(directory.join("memory.jsonl"));
    }
    observer
        .arg("--")
        .arg(child.get_program())
        .arg(if capture.is_some() {
            "--admit"
        } else {
            "--run"
        })
        .arg(&arm.id)
        .arg(input);
    if let Some(capture) = capture {
        observer.arg(capture);
    }
    if let Some(sdk) = &arm.sdk {
        sdk.read()?;
        observer
            .arg("--sdk")
            .arg(sdk.path.canonicalize()?)
            .arg(&sdk.sha256)
            .arg(case.frames.to_string());
    }
    observer.current_dir(child.get_current_dir().context("native child cwd")?);
    for (key, value) in child.get_envs() {
        if let Some(value) = value {
            observer.env(key, value);
        } else {
            observer.env_remove(key);
        }
    }
    let started = evidence::unix_ms()?;
    let clock = Instant::now();
    evidence::write_json(
        &directory.join("attempt-start.json"),
        &json!({"state":"launch_requested","started_unix_ms":started,"id":arm.id,"input_sha256":case.input.sha256,"executable_sha256":binary.identity.executable_sha256,"capture":capture.is_some()}),
    )?;
    let output = log.attempt(&mut observer, true)?;
    fs::write(directory.join("stdout.txt"), &output.stdout)?;
    fs::write(directory.join("stderr.txt"), &output.stderr)?;
    evidence::write_json(
        &directory.join("attempt.json"),
        &json!({"started_unix_ms":started,"finished_unix_ms":evidence::unix_ms()?,"monotonic_elapsed_seconds":clock.elapsed().as_secs_f64(),"exit_code":output.status.code(),"exit_status":output.status.to_string(),"stdout_sha256":sha256(&output.stdout),"stderr_sha256":sha256(&output.stderr),"executable_sha256":binary.identity.executable_sha256}),
    )?;
    read_invocation(
        directory,
        arm,
        case,
        capture.is_some(),
        &binary.identity.executable_sha256,
    )
}

pub(super) fn read_invocation(
    directory: &Path,
    arm: &Arm,
    case: &Case,
    capture: bool,
    digest: &str,
) -> Result<Option<(Record, Value)>> {
    let stdout = fs::read(directory.join("stdout.txt"))?;
    let stderr_bytes = fs::read(directory.join("stderr.txt"))?;
    let meta: Value = serde_json::from_slice(&fs::read(directory.join("attempt.json"))?)?;
    ensure!(
        meta["stdout_sha256"] == sha256(&stdout)
            && meta["stderr_sha256"] == sha256(&stderr_bytes)
            && meta["executable_sha256"] == digest,
        "native invocation digest/identity mismatch"
    );
    let start: Value = serde_json::from_slice(&fs::read(directory.join("attempt-start.json"))?)?;
    ensure!(
        start["id"] == arm.id
            && start["input_sha256"] == case.input.sha256
            && start["executable_sha256"] == digest
            && start["capture"] == capture
            && start["started_unix_ms"] == meta["started_unix_ms"],
        "native invocation start identity mismatch"
    );
    let stderr = std::str::from_utf8(&stderr_bytes)?;
    let metrics: Vec<_> = stderr
        .lines()
        .filter_map(|line| line.strip_prefix("KITHARA_NATIVE_TIMING "))
        .collect();
    if meta["exit_code"] != 0
        || metrics.len() != 1
        || stderr.contains("KITHARA_NATIVE_OBSERVATION_INCOMPLETE")
    {
        return Ok(None);
    }
    let record: Record = serde_json::from_slice(&stdout)?;
    record.validate(case, &arm.id, &arm.precision)?;
    record.validate_sdk(arm)?;
    ensure!(
        record.capture == capture && (capture || record.pcm_sha256.is_none()),
        "timed native work must not capture/hash PCM"
    );
    let process: Value = serde_json::from_str(metrics[0])?;
    ensure!(
        ["user_seconds", "system_seconds", "wall_seconds"]
            .iter()
            .all(|key| process[key]
                .as_f64()
                .is_some_and(|v| v.is_finite() && v >= 0.0)),
        "invalid native process metrics"
    );
    ensure!(
        record.phase.wall_seconds <= process["wall_seconds"].as_f64().context("process wall")?
            && record.phase.user_seconds + record.phase.system_seconds
                <= process["user_seconds"].as_f64().context("process user")?
                    + process["system_seconds"].as_f64().context("process sys")?,
        "phase exceeds process lifetime observations"
    );
    Ok(Some((record, process)))
}

#[cfg(test)]
mod tests {
    use std::fs;

    use serde_json::{Value, json};

    use super::{
        super::{
            admission::{Phase, Record},
            analysis::Verdict,
            declaration::{Artifact, Declaration},
            tests::declaration,
        },
        control_arms, guards, sample_of, warmup_arms,
    };
    use crate::bench::command::sha256;

    #[test]
    fn control_and_warmup_arms_bind_reference_then_candidate() {
        let d: Declaration = serde_json::from_value(declaration()).expect("declaration");
        let case = &d.cases[0];
        assert_eq!(
            control_arms(case).map(|(name, arm)| (name, arm.id.as_str())),
            [
                ("reference", case.reference.id.as_str()),
                ("candidate", case.candidate.id.as_str())
            ]
        );
        assert_eq!(
            warmup_arms(case).map(|(name, _)| name),
            ["warmup-reference", "warmup-candidate"]
        );
    }

    #[test]
    fn owner_guards_bind_sources_input_and_safety_before_measurement() {
        let mut d: Declaration = serde_json::from_value(declaration()).unwrap();
        let temp = tempfile::TempDir::new().unwrap();
        assert_eq!(guards(&d.cases[0], &d).unwrap(), Verdict::Incomplete);
        for kind in [
            "first_ready",
            "held_input",
            "seek_cancel",
            "resource",
            "completion",
        ] {
            let path = temp.path().join(kind);
            let raw=serde_json::to_vec(&json!({"kind":kind,"input_sha256":d.cases[0].input.sha256,"source_shas":[d.builds["head"].source_sha],"passed":true})).unwrap();
            fs::write(&path, &raw).unwrap();
            d.cases[0].guards.insert(
                kind.to_owned(),
                Artifact {
                    path,
                    sha256: sha256(&raw),
                },
            );
        }
        assert_eq!(guards(&d.cases[0], &d).unwrap(), Verdict::Control);
        let artifact = d.cases[0].guards.get_mut("resource").unwrap();
        let mut raw: Value = serde_json::from_slice(&artifact.read().unwrap()).unwrap();
        raw["passed"] = json!(false);
        let raw = serde_json::to_vec(&raw).unwrap();
        fs::write(&artifact.path, &raw).unwrap();
        artifact.sha256 = sha256(&raw);
        assert_eq!(guards(&d.cases[0], &d).unwrap(), Verdict::RejectedSafety);
        d.cases[0].input.sha256 = "e".repeat(64);
        assert!(guards(&d.cases[0], &d).is_err());
    }

    #[test]
    fn sample_of_maps_phase_and_process_metrics() {
        let record = Record {
            id: "arm".to_owned(),
            status: "available".to_owned(),
            precision: "f32".to_owned(),
            frames: 4800,
            sample_rate: 48_000,
            channels: 2,
            eof: true,
            pcm_sha256: None,
            phase: Phase {
                user_seconds: 0.1,
                system_seconds: 0.05,
                wall_seconds: 0.2,
                open_seconds: 0.0,
                ttfa_seconds: 0.0,
            },
            teardown: true,
            calls: 1,
            sdk_sha256: None,
            frames_created: None,
            capture: false,
            topology: "t".to_owned(),
            stages: "s".to_owned(),
        };
        let process = json!({"user_seconds":1.0,"system_seconds":0.5,"wall_seconds":2.0});
        let sample = sample_of(
            (3, 1, true),
            &record,
            &process,
            ["process user CPU", "process sys CPU", "process wall"],
        )
        .expect("sample");
        assert_eq!(sample.block, 3);
        assert_eq!(sample.position, 1);
        assert!(sample.candidate);
        assert_eq!(sample.frames, 4800);
        assert!((sample.phase_cpu - 0.15).abs() < f64::EPSILON);
        assert!((sample.process_cpu - 1.5).abs() < f64::EPSILON);
        assert!((sample.process_wall - 2.0).abs() < f64::EPSILON);
    }
}
