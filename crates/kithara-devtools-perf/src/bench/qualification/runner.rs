use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
    process::Command,
};

use anyhow::{Context, Result, ensure};
use cargo_metadata::Metadata;
use kithara_devtools_context::Ctx;
use tempfile::Builder;

use super::{Arm, Declaration, Invocation, Receipt, decide, read_run};
use crate::{
    bench::{
        command::{Log, Request, selection_difference, sha256},
        executable::{Binary, build, callback_ids, ensure_no_criterion_results},
        source::{Sources, Target, build_provenance, metadata, select},
    },
    evidence,
};

struct BuiltArm<'a> {
    name: &'static str,
    declaration: &'a Arm,
    target: Target,
    binary: Binary,
    digest: String,
}

pub(in super::super) fn run(ctx: &Ctx) -> Result<()> {
    const DECLARATION_ENV: &str = "BENCH_QUALIFICATION";

    let raw = std::env::var(DECLARATION_ENV)
        .context("qualification requires a frozen UTF-8 BENCH_QUALIFICATION declaration")?;
    let declaration = Declaration::parse(&raw)?;
    let status = Command::new("git")
        .args(["status", "--porcelain"])
        .current_dir(&ctx.root)
        .output()
        .context("inspect qualification source checkout")?;
    ensure!(
        status.status.success() && status.stdout.is_empty(),
        "qualification requires a clean source checkout"
    );
    let results = create_directory(ctx)?;
    let mut log = Log::create(&results.join("run.log"))?;
    let sources = Sources::prepare(ctx, &Request::default(), false, &mut log)?;
    let arms = prepare(ctx, &sources, &declaration, &raw, &results, &mut log)?;
    log.line(&format!("Qualification evidence: {}", results.display()))?;
    let data = sources.scratch.path().join("qualification-criterion");
    preflight(&declaration, &arms, &results, &data, &mut log)?;
    let invocations = collect(&declaration, &arms, &results, &data, &mut log)?;
    finish(&results, &raw, invocations, &mut log)
}

fn create_directory(ctx: &Ctx) -> Result<PathBuf> {
    let parent = ctx.root.join("bench-results");
    fs::create_dir_all(&parent)?;
    Ok(Builder::new()
        .prefix("qualification-")
        .tempdir_in(parent)?
        .keep())
}

fn prepare<'a>(
    ctx: &Ctx,
    sources: &Sources,
    declaration: &'a Declaration,
    raw: &str,
    results: &Path,
    log: &mut Log,
) -> Result<[BuiltArm<'a>; 2]> {
    fs::write(results.join("declaration.json"), raw)?;
    let provenance = build_provenance(ctx, sources, &sha256(raw.as_bytes()), log)?;
    fs::write(results.join("provenance.txt"), provenance)?;
    let metadata = metadata(&sources.head, ctx.config.tools.program("cargo"))?;
    let system_target = resolve_arm(&metadata, &declaration.system, "system")?;
    let candidate_target = resolve_arm(&metadata, &declaration.candidate, "candidate")?;
    fs::create_dir(results.join("binaries"))?;
    let system = build_arm(
        ctx,
        sources,
        system_target,
        &declaration.system,
        "system",
        results,
        log,
    )?;
    let candidate = build_arm(
        ctx,
        sources,
        candidate_target,
        &declaration.candidate,
        "candidate",
        results,
        log,
    )?;
    Ok([system, candidate])
}

fn resolve_arm(metadata: &Metadata, arm: &Arm, name: &str) -> Result<Target> {
    let mut selected = select(metadata, &arm.target)?;
    ensure!(
        selected.len() == 1,
        "qualification arm {name:?} must select exactly one bench target"
    );
    let target = selected.remove(0);
    ensure!(
        arm.features()?
            == target
                .features
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>(),
        "qualification arm {name:?} target {} must declare its manifest-required features",
        arm.target
    );
    Ok(target)
}

fn build_arm<'a>(
    ctx: &Ctx,
    sources: &Sources,
    target: Target,
    arm: &'a Arm,
    name: &'static str,
    results: &Path,
    log: &mut Log,
) -> Result<BuiltArm<'a>> {
    let binary = build(
        &sources.head,
        &target,
        &sources.scratch.path().join(format!("qualify-{name}")),
        ctx,
        None,
        log,
    )?;
    let digest = binary.retain(&results.join("binaries").join(name))?;
    Ok(BuiltArm {
        name,
        declaration: arm,
        target,
        binary,
        digest,
    })
}

fn preflight(
    declaration: &Declaration,
    arms: &[BuiltArm<'_>; 2],
    results: &Path,
    data: &Path,
    log: &mut Log,
) -> Result<()> {
    fs::create_dir_all(data)?;
    let declared = declaration.case_ids();
    for arm in arms {
        let (listed, raw_list) = arm.binary.ids(&declaration.filter, data, log)?;
        fs::write(
            results
                .join("binaries")
                .join(format!("{}-list.txt", arm.name)),
            raw_list,
        )?;
        let ids: BTreeSet<_> = listed.iter().cloned().collect();
        ensure!(
            ids == declared,
            "qualification arm {:?} does not resolve the declared cases; {}",
            arm.name,
            selection_difference(&declared, &ids)
        );
        let output = arm.binary.test(&declaration.filter, data, log)?;
        fs::write(
            results
                .join("binaries")
                .join(format!("{}-test.txt", arm.name)),
            &output,
        )?;
        ensure!(
            callback_ids(&output)? == listed,
            "qualification untimed callbacks differ from inventory"
        );
        ensure_no_criterion_results(data)?;
    }
    Ok(())
}

fn collect(
    declaration: &Declaration,
    arms: &[BuiltArm<'_>; 2],
    results: &Path,
    data: &Path,
    log: &mut Log,
) -> Result<BTreeMap<String, String>> {
    let mut invocations = BTreeMap::new();
    for (index, order) in declaration.pair_order.iter().enumerate() {
        let pair = u32::try_from(index + 1).context("qualification pair index")?;
        fs::create_dir(results.join(format!("pair-{pair:03}")))?;
        for name in order {
            let arm = arms
                .iter()
                .find(|arm| arm.name == name)
                .context("qualification built arm")?;
            let digest = invoke(declaration, pair, arm, results, data, log)?;
            invocations.insert(format!("pair-{pair:03}/{name}/meta.json"), digest);
        }
    }
    Ok(invocations)
}

fn invoke(
    declaration: &Declaration,
    pair: u32,
    arm: &BuiltArm<'_>,
    results: &Path,
    data: &Path,
    log: &mut Log,
) -> Result<String> {
    let directory = results.join(format!("pair-{pair:03}")).join(arm.name);
    fs::create_dir(&directory)?;
    let allocation = directory.join("allocation.json");
    let observations = directory.join("observations.jsonl");
    let started_unix_ms = evidence::unix_ms()?;
    let output = arm.binary.allocate(
        &declaration.filter,
        &allocation,
        &directory.join("allocation.md"),
        &observations,
        data,
        log,
    )?;
    let finished_unix_ms = evidence::unix_ms()?;
    fs::write(directory.join("stdout.txt"), &output.stdout)?;
    fs::write(directory.join("stderr.txt"), &output.stderr)?;
    evidence::write_json(
        &directory.join("meta.json"),
        &Invocation {
            pair,
            arm: arm.name.to_owned(),
            target: arm.target.id(),
            policy: arm.declaration.policy,
            inner_backend: arm.declaration.policy.inner_backend().to_owned(),
            features: arm.target.features.clone(),
            executable_sha256: arm.digest.clone(),
            exit_code: output.status.code(),
            allocation_sha256: optional_digest(&allocation)?,
            observations_sha256: optional_digest(&observations)?,
            started_unix_ms,
            finished_unix_ms,
        },
    )?;
    Ok(sha256(&fs::read(directory.join("meta.json"))?))
}

fn finish(
    results: &Path,
    raw: &str,
    invocations: BTreeMap<String, String>,
    log: &mut Log,
) -> Result<()> {
    evidence::write_json(
        &results.join("receipt.json"),
        &Receipt {
            format_version: 1,
            declaration_sha256: sha256(raw.as_bytes()),
            provenance_sha256: sha256(&fs::read(results.join("provenance.txt"))?),
            invocations,
        },
    )?;
    let (declaration, digest, pairs) = read_run(results)?;
    let decision = decide(&declaration, &digest, &pairs);
    evidence::write_json(&results.join("decision.json"), &decision)?;
    for case in &decision.cases {
        log.line(&format!(
            "{}: {:?} ({})",
            case.identity, case.verdict, case.reason
        ))?;
    }
    Ok(())
}

fn optional_digest(path: &Path) -> Result<Option<String>> {
    if !path.exists() {
        return Ok(None);
    }
    Ok(Some(sha256(
        &fs::read(path).with_context(|| format!("read {}", path.display()))?,
    )))
}
