use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::Write as _,
    fs,
    path::Path,
};

use anyhow::{Context, Result, ensure};
use clap::Args;
use kithara_devtools::Ctx;

use crate::{
    config::{AfterDraft, CiCheckKind, CiLaneConfig, CiProjectConfig, KitharaExt},
    consts,
};

#[derive(Debug, Args)]
pub(crate) struct GitlabArgs {
    /// Compare the committed output without writing it.
    #[arg(long)]
    check: bool,
}

pub(crate) fn run(args: &GitlabArgs, ctx: &Ctx) -> Result<()> {
    let ext = KitharaExt::from_ctx(ctx)?;
    ext.ci.validate()?;
    let expected = render(&ext.ci, &ctx.root)?;
    let path = ctx.root.join(consts::GITLAB_CATALOG_OUTPUT);
    if args.check {
        ensure!(
            fs::read_to_string(path)? == expected,
            "GitLab catalog drift; run just ci gitlab"
        );
    } else {
        fs::write(path, expected)?;
    }
    Ok(())
}

pub(crate) fn manual(ctx: &Ctx) -> Result<()> {
    let ext = KitharaExt::from_ctx(ctx)?;
    ext.ci.validate()?;
    let only = std::env::var("KITHARA_ONLY")?;
    let selected = manual_lanes(&ext.ci, super::select::Fleet::Gitlab, &only)?;
    let contracts = selected
        .iter()
        .map(|name| {
            let lane = &ext.ci.lanes[name];
            (name, super::plan::catalog::commands(lane, "platforms"))
        })
        .collect::<BTreeMap<_, _>>();
    let unavailable = ext
        .ci
        .lanes
        .iter()
        .filter_map(|(name, lane)| {
            lane.gitlab
                .unavailable
                .as_ref()
                .map(|reason| (name, reason))
        })
        .collect::<BTreeMap<_, _>>();
    let directory = ctx.root.join(".ci-artifacts");
    fs::create_dir_all(&directory)?;
    fs::write(
        directory.join("manual-selection.json"),
        serde_json::to_vec_pretty(
            &serde_json::json!({"scope": only, "contracts": contracts, "unavailable": unavailable}),
        )?,
    )?;
    Ok(())
}

#[derive(Clone, Copy)]
enum RuleMode {
    Protected,
    Automatic,
    Required,
    Manual,
}

fn rule(output: &mut String, condition: &str, mode: RuleMode) -> Result<()> {
    let interruptible = !matches!(&mode, RuleMode::Protected);
    write!(
        output,
        "    - {{if: '{}', interruptible: {interruptible}",
        condition.replace('\'', "''")
    )?;
    match mode {
        RuleMode::Manual => write!(output, ", when: manual, allow_failure: true")?,
        RuleMode::Required => write!(output, ", allow_failure: false")?,
        RuleMode::Automatic | RuleMode::Protected => {}
    }
    writeln!(output, "}}")?;
    Ok(())
}

/// A manual full request has exactly the dispatch `only=all` union, before
/// provider placement. Explicit names can reach a dedicated validation lane.
pub(crate) fn full_lane(lane: &CiLaneConfig) -> bool {
    if !lane.semantics.as_ref().is_some_and(|s| s.kind.validates()) {
        return false;
    }
    lane.kinds_github
        .iter()
        .chain(&lane.kinds_gitlab)
        .any(|kind| {
            matches!(
                kind.as_str(),
                "main" | "platforms" | "nightly" | "weekly" | "release"
            ) && lane
                .semantics
                .as_ref()
                .and_then(|s| s.automatic_kinds.as_ref())
                .is_none_or(|kinds| kinds.contains(kind))
        })
}

pub(crate) fn manual_lanes(
    config: &CiProjectConfig,
    provider: super::select::Fleet,
    only: &str,
) -> Result<BTreeSet<String>> {
    let names: BTreeSet<_> = only.split_ascii_whitespace().collect();
    ensure!(
        !names.is_empty(),
        "manual validation requires lane names or all"
    );
    ensure!(
        !names.contains("all") || names.len() == 1,
        "all cannot be combined with lane names"
    );
    ensure!(
        names
            .iter()
            .all(|name| *name == "all" || config.lanes.contains_key(*name)),
        "unknown manual lane"
    );
    let selected = config
        .lanes
        .iter()
        .filter(|(name, lane)| {
            (names.contains(name.as_str()) || (names.contains("all") && full_lane(lane)))
                && (provider != super::select::Fleet::Gitlab || lane.gitlab.unavailable.is_none())
                && lane.semantics.as_ref().is_some_and(|s| s.kind.validates())
        })
        .map(|(name, _)| name.clone())
        .collect::<BTreeSet<_>>();
    ensure!(
        !selected.is_empty(),
        "manual request has no eligible GitLab validation lanes"
    );
    ensure!(
        names.contains("all") || names.iter().all(|name| selected.contains(*name)),
        "manual request names unavailable or non-validation lanes"
    );
    let selected = dependency_closure(config, &selected)?;
    for name in &selected {
        let lane = &config.lanes[name];
        ensure!(
            lane.semantics.as_ref().is_some_and(|s| s.kind.validates())
                && (provider != super::select::Fleet::Gitlab || lane.gitlab.unavailable.is_none()),
            "manual dependency {name} is unavailable or requires separate authorization"
        );
    }
    Ok(selected)
}

fn dependency_closure(
    config: &CiProjectConfig,
    requested: &BTreeSet<String>,
) -> Result<BTreeSet<String>> {
    let mut selected = requested.clone();
    let mut pending = requested.iter().cloned().collect::<Vec<_>>();
    while let Some(name) = pending.pop() {
        let lane = config
            .lanes
            .get(&name)
            .with_context(|| format!("unknown manual dependency {name}"))?;
        for need in &lane.needs {
            if selected.insert(need.clone()) {
                pending.push(need.clone());
            }
        }
    }
    Ok(selected)
}

fn manual_requesters<'a>(
    config: &'a CiProjectConfig,
    dependency: &str,
) -> Result<BTreeSet<&'a str>> {
    let mut names = BTreeSet::new();
    for (name, lane) in &config.lanes {
        if lane.semantics.as_ref().is_some_and(|s| s.kind.validates())
            && dependency_closure(config, &BTreeSet::from([name.clone()]))?.contains(dependency)
        {
            names.insert(name.as_str());
        }
    }
    Ok(names)
}

pub(crate) fn render(config: &CiProjectConfig, root: &Path) -> Result<String> {
    let mut output =
        String::from("# Generated by just ci gitlab. Edit .config/xtask.toml instead.\n");
    let producers = native_producers(root)?;
    for (name, lane) in &config.lanes {
        render_lane(name, name, lane, config, false, &mut output)?;
        if declared_lane_builder(name, config, &producers) {
            render_lane(
                &format!("{name}-build"),
                name,
                lane,
                config,
                true,
                &mut output,
            )?;
        }
    }
    render_residuals(config, root, &mut output)?;
    schedule(config, root, &mut output)?;
    Ok(output)
}

/// GitLab jobs bound to one declared lane.
fn gitlab_jobs_for_lane<'a>(lane: &str, config: &'a CiProjectConfig) -> Vec<&'a str> {
    config
        .planning
        .bindings
        .iter()
        .filter(|(binding, targets)| {
            binding.starts_with(".gitlab/") && targets.iter().any(|target| target == lane)
        })
        .filter_map(|(binding, _)| binding.split_once("::").map(|(_, job)| job))
        .collect()
}

/// A declared lane whose GitLab consumer reads a builder job's artifacts.
fn declared_lane_builder(
    lane: &str,
    config: &CiProjectConfig,
    producers: &BTreeSet<String>,
) -> bool {
    let jobs = gitlab_jobs_for_lane(lane, config);
    jobs.len() > 1 && jobs.iter().any(|job| producers.contains(*job))
}

fn render_lane(
    catalog: &str,
    name: &str,
    lane: &CiLaneConfig,
    config: &CiProjectConfig,
    gitlab_artifact_producer: bool,
    output: &mut String,
) -> Result<()> {
    let producer = gitlab_artifact_producer
        || config
            .lanes
            .values()
            .any(|other| other.needs.iter().any(|need| need == name))
        || config
            .planning
            .residuals
            .values()
            .any(|other| other.needs.iter().any(|need| need == name));
    pool_admission(catalog, lane, output)?;
    scheduled_reference(name, config, output)?;
    if lane.semantics.as_ref().is_some_and(|s| s.kind.validates()) {
        frozen_admission(name, output)?;
    } else {
        writeln!(
            output,
            "    - {{if: '$KITHARA_PLAN_GENERATION || $KITHARA_PLAN_VERIFIED', when: never}}"
        )?;
    }
    // A producer GitLab creates on its own in quarantine must survive a repeat
    // that names its consumers. A producer it only offers for review is created
    // for no other job, so an unnamed repeat refuses it like any other.
    if !producer || !lane.kinds_gitlab.iter().any(|kind| kind == "quarantine") {
        writeln!(output, "    - !reference [.repeated-jobs, rules]")?;
    }
    manual_admission(name, lane, config, output)?;
    write_draft_reuse_skip(lane, producer, output)?;
    render_membership(name, lane, output)
}

/// Whether declared Draft and Ready steps permit reuse with job evidence.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum DraftReuseSkip {
    /// The steps differ, or a kept job needs the result.
    None,
    /// The native Draft steps match the Ready steps.
    Always,
    /// The GitHub Draft steps match the Ready steps.
    GitlabOnly,
}

fn draft_reuse_skip(lane: &CiLaneConfig, producer: bool) -> DraftReuseSkip {
    if producer {
        return DraftReuseSkip::None;
    }
    if lane.after_draft(false) == AfterDraft::Nothing {
        DraftReuseSkip::Always
    } else if lane.after_draft(true) == AfterDraft::Nothing {
        DraftReuseSkip::GitlabOnly
    } else {
        DraftReuseSkip::None
    }
}

fn write_draft_reuse_skip(lane: &CiLaneConfig, producer: bool, output: &mut String) -> Result<()> {
    match draft_reuse_skip(lane, producer) {
        DraftReuseSkip::None => Ok(()),
        DraftReuseSkip::Always | DraftReuseSkip::GitlabOnly => {
            writeln!(output, "    - !reference [.reused-from-draft, rules]")?;
            Ok(())
        }
    }
}

fn pool_admission(name: &str, lane: &CiLaneConfig, output: &mut String) -> Result<()> {
    let native = &lane.gitlab;
    writeln!(output, "\n.catalog-{name}:\n  rules:")?;
    if let Some(pool) = &native.pool {
        writeln!(output, "    - !reference [{pool}, rules]")?;
    }
    if let Some(condition) = &native.requires {
        writeln!(
            output,
            "    - {{if: '{}', when: never}}",
            condition.replace('\'', "''")
        )?;
    }
    if native.skip_draft {
        writeln!(
            output,
            "    - {{if: '$KITHARA_PIPELINE_KIND == \"branch\"', when: never}}"
        )?;
    }
    Ok(())
}

fn frozen_admission(name: &str, output: &mut String) -> Result<()> {
    let admission = super::plan::frontend::admission_variable(name);
    rule(
        output,
        &format!(
            "$KITHARA_PLAN_VERIFIED == \"1\" && $KITHARA_PLAN_GENERATION && ${admission} == \"1\""
        ),
        RuleMode::Required,
    )?;
    writeln!(
        output,
        "    - {{if: '$KITHARA_PLAN_GENERATION || $KITHARA_PLAN_VERIFIED', when: never}}"
    )?;
    Ok(())
}

fn manual_admission(
    name: &str,
    lane: &CiLaneConfig,
    config: &CiProjectConfig,
    output: &mut String,
) -> Result<()> {
    let native = &lane.gitlab;
    if native.unavailable.is_none() && lane.semantics.as_ref().is_some_and(|s| s.kind.validates()) {
        let requests = manual_requesters(config, name)?;
        let names = requests.iter().copied().collect::<Vec<_>>().join("|");
        let pattern = if requests.len() > 1 {
            format!("({names})")
        } else {
            names
        };
        let explicit = format!("$KITHARA_ONLY =~ /(^|[[:space:]]){pattern}([[:space:]]|$)/");
        let condition = if requests.iter().any(|name| full_lane(&config.lanes[*name])) {
            format!(
                "$KITHARA_ONLY =~ /^[[:space:]]*all([[:space:]]+all)*[[:space:]]*$/ || {explicit}"
            )
        } else {
            explicit
        };
        rule(output, &condition, RuleMode::Required)?;
    }
    writeln!(output, "    - {{if: '$KITHARA_ONLY', when: never}}")?;
    Ok(())
}

fn scheduled_reference(name: &str, config: &CiProjectConfig, output: &mut String) -> Result<()> {
    for entrypoint in &config.planning.scheduled_devices {
        if config
            .planning
            .bindings
            .get(entrypoint)
            .is_some_and(|targets| targets.contains(name))
        {
            let (_, job) = entrypoint
                .split_once("::")
                .ok_or_else(|| anyhow::anyhow!("device entrypoint must name a job"))?;
            writeln!(output, "    - !reference [.scheduled-{job}, rules]")?;
        }
    }
    Ok(())
}

fn render_membership(name: &str, lane: &CiLaneConfig, output: &mut String) -> Result<()> {
    let native = &lane.gitlab;
    let offer_before_platform = native.platform.is_some() && native.offer_review;
    let (changes, remaining) = lane.kinds_gitlab.iter().partition::<Vec<_>, _>(|kind| {
        offer_before_platform
            && !lane.path_globs.is_empty()
            && consts::REVIEW_KINDS.contains(&kind.as_str())
    });
    for kind in changes {
        render_kind(name, lane, kind, output)?;
    }
    if offer_before_platform {
        rule(
            output,
            "$KITHARA_PIPELINE_KIND =~ /^(branch|merge-request|quarantine)$/",
            RuleMode::Manual,
        )?;
    }
    if let Some(platform) = &native.platform {
        writeln!(output, "    - !reference [{platform}, rules]")?;
    }
    if let Some(condition) = &native.request_if {
        rule(output, condition, RuleMode::Automatic)?;
    }
    for kind in remaining {
        render_kind(name, lane, kind, output)?;
    }
    if lane.role == "release" {
        writeln!(output, "    - !reference [.release-verification, rules]")?;
    }
    for kind in lane.gitlab_only_kinds() {
        rule(
            output,
            &format!(
                "$KITHARA_CI_PROFILE == \"gitlab-only\" && $KITHARA_PIPELINE_KIND == \"{kind}\""
            ),
            RuleMode::Automatic,
        )?;
    }
    if !offer_before_platform && (native.offer_review || !lane.path_globs.is_empty()) {
        rule(
            output,
            "$KITHARA_PIPELINE_KIND =~ /^(branch|merge-request|quarantine)$/",
            RuleMode::Manual,
        )?;
    }
    Ok(())
}

fn render_kind(name: &str, lane: &CiLaneConfig, kind: &str, output: &mut String) -> Result<()> {
    let native = &lane.gitlab;
    let review = consts::REVIEW_KINDS.contains(&kind);
    let automatic = lane
        .semantics
        .as_ref()
        .and_then(|s| s.automatic_kinds.as_ref())
        .is_none_or(|kinds| kinds.contains(kind));
    if !automatic && !native.manual_only {
        if review && native.offer_review {
            rule(
                output,
                &format!("$KITHARA_PIPELINE_KIND == \"{kind}\""),
                RuleMode::Manual,
            )?;
        }
        return Ok(());
    }
    let condition = format!("$KITHARA_PIPELINE_KIND == \"{kind}\"");
    if review && !lane.path_globs.is_empty() {
        render_paths(lane, kind, output)?;
    } else if kind == "release" && name == consts::APPLE_TEST {
        rule(output, &condition, RuleMode::Required)?;
    } else if kind != "bench" || native.request_if.is_none() {
        rule(
            output,
            &condition,
            if native.manual_only {
                RuleMode::Manual
            } else if lane.semantics.as_ref().is_some_and(|s| {
                matches!(
                    s.kind,
                    CiCheckKind::Signing | CiCheckKind::Publication | CiCheckKind::Provisioning
                )
            }) {
                RuleMode::Protected
            } else {
                RuleMode::Automatic
            },
        )?;
    }
    Ok(())
}

fn render_paths(lane: &CiLaneConfig, kind: &str, output: &mut String) -> Result<()> {
    let condition = format!("$KITHARA_PIPELINE_KIND == \"{kind}\"");
    let base = if kind == "merge-request" {
        "$KITHARA_MERGE_REQUEST_BASE_SHA"
    } else {
        "$KITHARA_QUARANTINE_BASE_SHA"
    };
    if lane.gitlab.platform.is_some() {
        rule(
            output,
            &format!("{condition} && ({base} == null || {base} == \"\")"),
            RuleMode::Required,
        )?;
    }
    writeln!(
        output,
        "    - if: '{condition} && {base}'\n      interruptible: true"
    )?;
    writeln!(
        output,
        "      changes:\n        compare_to: {base}\n        paths:"
    )?;
    for path in &lane.path_globs {
        writeln!(output, "          - {}", serde_json::to_string(path)?)?;
    }
    Ok(())
}

fn native_producers(root: &Path) -> Result<BTreeSet<String>> {
    let mut producers = BTreeSet::new();
    for entry in fs::read_dir(root.join(".gitlab/ci"))? {
        let path = entry?.path();
        if path.extension().is_none_or(|ext| ext != "yml")
            || path.file_name().is_some_and(|name| name == "catalog.yml")
        {
            continue;
        }
        let document: serde_yaml_ng::Value = serde_yaml_ng::from_slice(&fs::read(&path)?)?;
        let Some(mapping) = document.as_mapping() else {
            continue;
        };
        for (key, value) in mapping {
            if key.as_str().is_none_or(|name| name.starts_with('.')) {
                continue;
            }
            let Some(needs) = value
                .get("needs")
                .and_then(serde_yaml_ng::Value::as_sequence)
            else {
                continue;
            };
            for need in needs {
                if need.get("optional").and_then(serde_yaml_ng::Value::as_bool) == Some(true) {
                    continue;
                }
                if let Some(job) = need
                    .as_str()
                    .or_else(|| need.get("job").and_then(serde_yaml_ng::Value::as_str))
                {
                    producers.insert(job.to_owned());
                }
            }
        }
    }
    Ok(producers)
}

fn render_residuals(config: &CiProjectConfig, root: &Path, output: &mut String) -> Result<()> {
    let producers = native_producers(root)?;
    for (binding, targets) in &config.planning.bindings {
        if !binding.starts_with(".gitlab/") {
            continue;
        }
        for name in targets {
            let Some(extra) = config
                .planning
                .residuals
                .get(name)
                .filter(|extra| extra.semantics.kind.validates())
            else {
                continue;
            };
            let (_, job) = binding
                .split_once("::")
                .ok_or_else(|| anyhow::anyhow!("native binding must name a job"))?;
            writeln!(output, "\n.catalog-native-{job}:\n  rules:")?;
            if config.planning.scheduled_devices.contains(binding) {
                writeln!(output, "    - !reference [.scheduled-{job}, rules]")?;
            }
            frozen_admission(name, output)?;
            if !producers.contains(job) {
                writeln!(output, "    - !reference [.repeated-jobs, rules]")?;
            }
            writeln!(output, "    - {{if: '$KITHARA_ONLY', when: never}}")?;
            for kind in &extra.kinds {
                rule(
                    output,
                    &format!("$KITHARA_PIPELINE_KIND == \"{kind}\""),
                    RuleMode::Automatic,
                )?;
            }
            if extra.semantics.kind == CiCheckKind::PackageValidation {
                writeln!(output, "    - !reference [.release-verification, rules]")?;
            }
        }
    }
    Ok(())
}

fn pipeline_stages(root: &Path) -> Result<BTreeMap<String, usize>> {
    let pipeline: serde_yaml_ng::Value =
        serde_yaml_ng::from_slice(&fs::read(root.join(".gitlab/ci/pipeline.yml"))?)?;
    let stages = pipeline["stages"]
        .as_sequence()
        .context(".gitlab/ci/pipeline.yml missing stages")?;
    let mut order = BTreeMap::new();
    for (index, stage) in stages.iter().enumerate() {
        let name = stage
            .as_str()
            .context(".gitlab/ci/pipeline.yml stage must be a string")?;
        order.insert(name.to_owned(), index);
    }
    Ok(order)
}

fn gitlab_definitions(root: &Path) -> Result<BTreeMap<String, serde_yaml_ng::Mapping>> {
    let mut definitions = BTreeMap::new();
    for entry in fs::read_dir(root.join(".gitlab/ci"))? {
        let path = entry?.path();
        if path.extension().is_none_or(|ext| ext != "yml")
            || path.file_name().is_some_and(|name| name == "catalog.yml")
        {
            continue;
        }
        let document: serde_yaml_ng::Value = serde_yaml_ng::from_slice(&fs::read(&path)?)?;
        let Some(mapping) = document.as_mapping() else {
            continue;
        };
        for (key, value) in mapping {
            if let (Some(name), Some(entry)) = (key.as_str(), value.as_mapping()) {
                definitions.insert(name.to_owned(), entry.clone());
            }
        }
    }
    Ok(definitions)
}

fn resolve_job_stage(
    definitions: &BTreeMap<String, serde_yaml_ng::Mapping>,
    name: &str,
    seen: &mut BTreeSet<String>,
) -> Option<String> {
    if !seen.insert(name.to_owned()) {
        return None;
    }
    let entry = definitions.get(name)?;
    let mut stage = None;
    if let Some(extends) = entry.get("extends") {
        let parents: Vec<&str> = match extends {
            serde_yaml_ng::Value::String(parent) => vec![parent.as_str()],
            serde_yaml_ng::Value::Sequence(list) => list
                .iter()
                .filter_map(serde_yaml_ng::Value::as_str)
                .collect(),
            _ => Vec::new(),
        };
        for parent in parents {
            if let Some(parent_stage) = resolve_job_stage(definitions, parent, seen) {
                stage = Some(parent_stage);
            }
        }
    }
    if let Some(own) = entry.get("stage").and_then(serde_yaml_ng::Value::as_str) {
        stage = Some(own.to_owned());
    }
    seen.remove(name);
    stage
}

fn schedule(config: &CiProjectConfig, root: &Path, output: &mut String) -> Result<()> {
    let stages = pipeline_stages(root)?;
    let definitions = gitlab_definitions(root)?;
    let shared = shared_weekly_jobs(config)?;
    let mut previous: Option<&str> = None;
    for entrypoint in &config.planning.scheduled_devices {
        ensure!(
            config.planning.bindings.contains_key(entrypoint),
            "unknown scheduled device entrypoint"
        );
        let (file, job) = entrypoint
            .split_once("::")
            .ok_or_else(|| anyhow::anyhow!("device entrypoint must name a job"))?;
        let document: serde_yaml_ng::Value =
            serde_yaml_ng::from_slice(&fs::read(root.join(file))?)?;
        let mut needs = document[job]["needs"]
            .as_sequence()
            .cloned()
            .unwrap_or_default();
        let mut existing = needs
            .iter()
            .filter_map(|need| need.as_str().or_else(|| need["job"].as_str()))
            .map(str::to_owned)
            .collect::<BTreeSet<_>>();
        for name in &shared {
            if existing.insert(name.to_owned()) {
                needs.push(serde_yaml_ng::to_value(
                    serde_json::json!({"job":name,"optional":true,"artifacts":false}),
                )?);
            }
        }
        if let Some(previous) = previous
            && existing.insert(previous.to_owned())
        {
            needs.push(serde_yaml_ng::to_value(
                serde_json::json!({"job":previous,"artifacts":false}),
            )?);
        }
        let job_stage = resolve_job_stage(&definitions, job, &mut BTreeSet::new())
            .with_context(|| format!("scheduled job `{job}` has no stage"))?;
        let job_stage_index = *stages
            .get(&job_stage)
            .with_context(|| format!("scheduled job `{job}` uses unknown stage `{job_stage}`"))?;
        for need in &needs {
            let dep = need
                .as_str()
                .or_else(|| need["job"].as_str())
                .with_context(|| format!("scheduled job `{job}` has malformed need"))?;
            let dep_stage = resolve_job_stage(&definitions, dep, &mut BTreeSet::new())
                .with_context(|| format!("needed job `{dep}` has no stage"))?;
            let dep_stage_index = *stages
                .get(&dep_stage)
                .with_context(|| format!("needed job `{dep}` uses unknown stage `{dep_stage}`"))?;
            ensure!(
                dep_stage_index <= job_stage_index,
                "scheduled job `{job}` (stage `{job_stage}`) cannot depend on `{dep}` in later stage `{dep_stage}`"
            );
        }
        let target = config.planning.bindings[entrypoint]
            .iter()
            .next()
            .ok_or_else(|| anyhow::anyhow!("scheduled device has no check"))?;
        let admission = super::plan::frontend::admission_variable(target);
        writeln!(
            output,
            "\n.scheduled-{job}:\n  rules:\n    - if: '$KITHARA_PIPELINE_KIND == \"weekly\" && (($KITHARA_PLAN_GENERATION == null || $KITHARA_PLAN_GENERATION == \"\") && ($KITHARA_PLAN_VERIFIED == null || $KITHARA_PLAN_VERIFIED == \"\") || ($KITHARA_PLAN_VERIFIED == \"1\" && $KITHARA_PLAN_GENERATION && ${admission} == \"1\"))'\n      interruptible: true\n      variables:\n        KITHARA_MACOS_TAG: kithara-macos-2\n      needs:"
        )?;
        for need in needs {
            let mut need = serde_json::to_value(need)?;
            need.sort_all_objects();
            writeln!(output, "        - {}", serde_json::to_string(&need)?)?;
        }
        previous = Some(job);
    }
    Ok(())
}

fn shared_weekly_jobs(config: &CiProjectConfig) -> Result<BTreeSet<String>> {
    let mut jobs = BTreeSet::new();
    for (binding, targets) in &config.planning.bindings {
        if !binding.starts_with(".gitlab/") || config.planning.scheduled_devices.contains(binding) {
            continue;
        }
        if targets
            .iter()
            .any(|target| shared_weekly_check(config, target))
        {
            let (_, name) = binding
                .split_once("::")
                .ok_or_else(|| anyhow::anyhow!("native binding must name a job"))?;
            jobs.insert(name.to_owned());
        }
    }
    Ok(jobs)
}

fn shared_weekly_check(config: &CiProjectConfig, name: &str) -> bool {
    if let Some(lane) = config.lanes.get(name) {
        return lane.os == ["macos"]
            && lane.kinds_gitlab.iter().any(|kind| kind == "weekly")
            && lane
                .semantics
                .as_ref()
                .is_some_and(|semantics| semantics.kind.validates());
    }
    config.planning.residuals.get(name).is_some_and(|check| {
        check.semantics.kind.validates()
            && check.platforms == BTreeSet::from(["macos".to_owned()])
            && check.kinds.contains("weekly")
    })
}

#[cfg(test)]
mod schedule_tests {
    use std::{collections::BTreeSet, fs};

    use serde_yaml_ng::Value;

    use super::{KitharaExt, gitlab_definitions, render};
    use crate::testing::workspace::root;

    fn workflow(file: &str) -> Value {
        serde_yaml_ng::from_slice(&fs::read(root().join(file)).unwrap()).unwrap()
    }

    fn rules(job: &Value) -> &[Value] {
        job["rules"].as_sequence().unwrap()
    }

    #[test]
    fn only_a_verified_plan_can_supply_the_dispatch_kind() {
        let parent = workflow(".gitlab-ci.yml");
        let guard = &rules(&parent["workflow"])[0];
        assert_eq!(
            guard["if"],
            r#"$KITHARA_PIPELINE_KIND != null && ($KITHARA_PLAN_GENERATION == null || $KITHARA_PLAN_GENERATION == "")"#
        );
        assert_eq!(guard["when"], "never");
        assert_eq!(parent[".dispatch"]["needs"][0]["job"], "verify:plan");
        assert!(
            rules(&parent["verify:plan"])[0]["if"]
                .as_str()
                .unwrap()
                .contains("$KITHARA_PLAN_GENERATION")
        );
        let release = workflow(".gitlab/ci/release.yml");
        let excluded = &rules(&release["release:publish"])[0];
        assert_eq!(excluded["when"], "never");
        assert!(
            excluded["if"]
                .as_str()
                .unwrap()
                .split(" || ")
                .any(|condition| condition == "$KITHARA_PLAN_GENERATION")
        );
    }

    #[test]
    fn nightly_selects_only_the_release_jobs_and_uses_the_shared_mac_pool() {
        let dispatch = workflow(".gitlab-ci.yml");
        let nightly = &dispatch["dispatch:nightly"];
        assert_eq!(nightly["variables"]["KITHARA_PIPELINE_KIND"], "nightly");
        assert!(nightly["variables"]["KITHARA_SHARED_MACOS_TAG"].is_null());
        let pipeline = workflow(".gitlab/ci/pipeline.yml");
        assert_eq!(pipeline["variables"]["KITHARA_MACOS_TAG"], "kithara-macos");
        let jobs = gitlab_definitions(&root()).unwrap();
        assert_eq!(jobs[".macos-job"]["tags"][0], "$KITHARA_MACOS_TAG");
        assert_eq!(jobs[".release-build"]["extends"][0], ".macos-job");
        for job in ["release:xcframework", "release:docs", "release:wasm"] {
            assert_eq!(jobs[job]["extends"], ".release-build");
        }

        let config = KitharaExt::load(&root()).unwrap();
        let catalog: Value =
            serde_yaml_ng::from_str(&render(&config.ci, &root()).unwrap()).unwrap();
        let selected: BTreeSet<_> = catalog
            .as_mapping()
            .unwrap()
            .iter()
            .filter(|(_, job)| {
                rules(job).iter().any(|rule| {
                    rule["if"]
                        .as_str()
                        .is_some_and(|expr| expr.contains("\"nightly\""))
                })
            })
            .map(|(key, _)| key.as_str().unwrap())
            .collect();
        assert_eq!(
            selected,
            BTreeSet::from([
                ".catalog-native-release:android",
                ".catalog-native-release:docs",
                ".catalog-native-release:wasm",
                ".catalog-native-release:xcframework",
                ".catalog-release-app",
            ])
        );
        for (name, job) in &jobs {
            if name != ".rules-release" && name != "release:publish" {
                assert!(
                    !job.get("rules")
                        .and_then(Value::as_sequence)
                        .is_some_and(|items| {
                            items.iter().any(|rule| {
                                rule["when"] != "never"
                                    && rule["if"]
                                        .as_str()
                                        .is_some_and(|expr| expr.contains("\"nightly\""))
                            })
                        }),
                    "{name}"
                );
            }
        }
    }

    #[test]
    fn both_channels_wait_for_every_release_build_to_succeed() {
        let jobs = gitlab_definitions(&root()).unwrap();
        assert!(!jobs.contains_key("release:publish-nightly"));
        for job in [".release-build", "release:app", "release:android"] {
            let needs = jobs[job]["needs"].as_sequence().unwrap();
            assert!(needs.iter().all(|need| need["optional"] == true), "{job}");
            for gate in ["apple:test", "deps:semver"] {
                assert!(needs.iter().any(|need| need["job"] == gate), "{job}");
            }
        }
        let publish = &jobs["release:publish"];
        assert_eq!(publish["allow_failure"], false);
        assert!(!publish.contains_key("when"));
        assert_eq!(
            publish["script"][0],
            r#"just ci run release-publish --channel "$KITHARA_PIPELINE_KIND""#
        );
        let builds = publish["needs"].as_sequence().unwrap();
        assert_eq!(builds.len(), 5);
        let mut names = BTreeSet::new();
        for build in builds {
            let name = build["job"].as_str().unwrap();
            assert_eq!(build["artifacts"], true);
            assert!(build["optional"].is_null());
            assert_ne!(jobs[name].get("allow_failure"), Some(&Value::Bool(true)));
            names.insert(name);
        }
        assert_eq!(
            names,
            BTreeSet::from([
                "release:android",
                "release:app",
                "release:docs",
                "release:wasm",
                "release:xcframework",
            ])
        );
        let admission = publish["rules"].as_sequence().unwrap();
        assert_eq!(admission.len(), 3);
        assert_eq!(admission[0]["when"], "never");
        let release = &admission[1];
        let nightly = &admission[2];
        assert_eq!(release["if"], r#"$KITHARA_PIPELINE_KIND == "release""#);
        assert_eq!(nightly["if"], r#"$KITHARA_PIPELINE_KIND == "nightly""#);
        assert!(release["when"].is_null() && nightly["when"].is_null());
        assert!(nightly["needs"].is_null());
        let needs = release["needs"].as_sequence().unwrap();
        assert!(needs.starts_with(builds));
        for gate in ["apple:lint", "apple:test", "apple:ios", "apple:ios-test"] {
            assert!(needs.iter().any(|need| {
                need["job"] == gate && need["optional"].is_null() && need["artifacts"] == false
            }));
        }
    }

    #[test]
    fn weekly_dispatch_includes_the_full_qualification_on_schedule_and_on_demand() {
        let parent = workflow(".gitlab-ci.yml");
        let weekly = &parent["dispatch:weekly"];
        assert_eq!(
            weekly["variables"]["KITHARA_SHARED_MACOS_TAG"],
            "kithara-macos-1"
        );
        assert_eq!(weekly["variables"]["KITHARA_PIPELINE_KIND"], "weekly");
        let manual = r#"($CI_PIPELINE_SOURCE == "web" || $CI_PIPELINE_SOURCE == "api") && $CI_COMMIT_BRANCH == $CI_DEFAULT_BRANCH && $KITHARA_SCHEDULE_KIND == "weekly""#;
        for job in [&parent["workflow"], weekly] {
            assert!(rules(job).iter().any(|rule| rule["if"] == manual));
        }
        assert!(rules(weekly).iter().any(|rule| {
            rule["if"]
                == r#"$CI_PIPELINE_SOURCE == "schedule" && $KITHARA_SCHEDULE_KIND == "weekly""#
        }));

        let ci = KitharaExt::load(&root()).unwrap().ci;
        for name in [
            "android-build",
            "android-test",
            "apple-ios",
            "apple-lint",
            "apple-msrv",
            "apple-net-units",
            "apple-safari",
            "apple-test",
            "apple-test-flash-off",
            "apple-xcframework",
            "deep-bench",
            "deep-perf",
            "deep-rtsan",
            "deps-deny",
            "deps-unused",
            "flash-census-linux",
            "linux-lint",
            "linux-tooling",
            "windows-arm64",
            "windows-x64-build",
        ] {
            let lane = &ci.lanes[name];
            assert!(
                lane.kinds_gitlab.iter().any(|kind| kind == "weekly"),
                "{name}"
            );
            assert!(!lane.kinds_refused.contains_key("weekly"), "{name}");
        }
        for name in ["deep-perf", "deep-bench", "deep-rtsan", "android-test"] {
            let semantics = ci.lanes[name].semantics.as_ref().unwrap();
            assert!(
                semantics
                    .automatic_kinds
                    .as_ref()
                    .unwrap()
                    .contains("weekly"),
                "{name}"
            );
        }
        for name in ["apple-ios-test", "apple-swift-test", "verdict"] {
            assert!(
                ci.planning.residuals[name].kinds.contains("weekly"),
                "{name}"
            );
        }
    }

    #[test]
    fn main_defers_apple_msrv_and_flash_off_to_weekly() {
        let config = KitharaExt::load(&root()).unwrap();
        let catalog: Value =
            serde_yaml_ng::from_str(&render(&config.ci, &root()).unwrap()).unwrap();
        for job in [
            ".catalog-apple-msrv",
            ".catalog-apple-test-flash-off",
            ".catalog-apple-test-flash-off-build",
        ] {
            let entries = rules(&catalog[job]);
            assert!(
                !entries.iter().any(|rule| {
                    rule["if"]
                        .as_str()
                        .is_some_and(|expr| expr.contains("\"main\""))
                }),
                "{job}"
            );
            for kind in ["platforms", "weekly"] {
                let expected = format!("$KITHARA_PIPELINE_KIND == \"{kind}\"");
                assert!(
                    entries
                        .iter()
                        .any(|rule| rule["if"].as_str() == Some(expected.as_str())),
                    "{job} missing {kind}"
                );
            }
            assert!(
                entries.iter().any(|rule| {
                    rule["if"]
                        .as_str()
                        .is_some_and(|expr| expr.contains("$KITHARA_ONLY =~"))
                }),
                "{job}"
            );
        }
        for job in [".catalog-apple-test", ".catalog-apple-test-build"] {
            assert!(
                rules(&catalog[job])
                    .iter()
                    .any(|rule| rule["if"].as_str() == Some(r#"$KITHARA_PIPELINE_KIND == "main""#)),
                "{job}"
            );
        }
    }

    #[test]
    fn github_dispatch_runs_weekly_qualification_and_monthly_stress() {
        let dispatch = workflow(".github/workflows/dispatch.yml");
        let triggers = &dispatch["on"];
        let schedules = triggers["schedule"].as_sequence().unwrap();
        let crons: BTreeSet<_> = schedules
            .iter()
            .map(|rule| rule["cron"].as_str().unwrap())
            .collect();
        assert_eq!(crons, BTreeSet::from(["17 8 * * 6", "17 3 1 * *"]));
        let inputs = &triggers["workflow_dispatch"]["inputs"];
        assert_eq!(inputs["kind"]["default"], "weekly");
        assert_eq!(inputs["only"]["type"], "string");
        let jobs = &dispatch["jobs"];
        let kind = jobs["verify-plan"]["outputs"]["kind"].as_str().unwrap();
        assert!(kind.contains("inputs.kind") && kind.contains("'weekly'"));
        assert!(kind.contains("'17 3 1 * *'") && kind.contains("'monthly'"));
        assert!(!kind.contains("'nightly'"));
        for role in ["gate", "platforms", "deep", "quality"] {
            let job = &jobs[role];
            assert!(
                job["with"]["kind"]
                    .as_str()
                    .unwrap()
                    .contains("needs.verify-plan.outputs.kind")
            );
            assert!(
                job["with"]["only"]
                    .as_str()
                    .unwrap()
                    .contains("inputs.only")
            );
        }
        for name in ["windows", "android", "ui"] {
            let condition = jobs[name]["if"].as_str().unwrap();
            assert!(
                condition.contains("needs.verify-plan.outputs.kind == 'weekly'"),
                "{name}"
            );
        }
        assert!(
            jobs["stress"]["with"]["tier"]
                .as_str()
                .unwrap()
                .contains("needs.verify-plan.outputs.kind")
        );
        let ci = KitharaExt::load(&root()).unwrap().ci;
        assert!(ci.planning.dedicated["windows"].kinds.contains("weekly"));
        for (name, lane) in ci.lanes {
            assert!(
                !lane.kinds_github.iter().any(|kind| kind == "nightly"),
                "{name}"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{config::CiLaneStep, testing::workspace::root};

    fn no_suite_lane() -> CiLaneConfig {
        CiLaneConfig {
            program: "just".to_owned(),
            steps: vec![CiLaneStep {
                args: vec!["lint".to_owned(), "static".to_owned()],
                label: "lint".to_owned(),
                ..CiLaneStep::default()
            }],
            ..CiLaneConfig::default()
        }
    }

    fn suite_lane() -> CiLaneConfig {
        CiLaneConfig {
            program: "just".to_owned(),
            steps: vec![CiLaneStep {
                args: vec!["test".to_owned(), "run".to_owned()],
                label: "suite".to_owned(),
                ..CiLaneStep::default()
            }],
            ..CiLaneConfig::default()
        }
    }

    #[test]
    fn draft_reuse_eligibility_preserves_producers_and_scope() {
        let mut split = no_suite_lane();
        split.kinds_gitlab = vec!["branch".to_owned(), "quarantine".to_owned()];
        split.kinds_github = vec!["main".to_owned()];
        assert_eq!(draft_reuse_skip(&split, false), DraftReuseSkip::Always);
        assert_eq!(draft_reuse_skip(&split, true), DraftReuseSkip::None);

        let mut github_draft = no_suite_lane();
        github_draft.kinds_gitlab = vec!["merge-request".to_owned()];
        github_draft.kinds_github = vec!["branch".to_owned(), "merge-request".to_owned()];
        assert_eq!(
            draft_reuse_skip(&github_draft, false),
            DraftReuseSkip::GitlabOnly
        );
        assert_eq!(draft_reuse_skip(&github_draft, true), DraftReuseSkip::None);

        let mut suite = suite_lane();
        suite.kinds_gitlab = vec!["merge-request".to_owned()];
        suite.kinds_github = vec!["branch".to_owned(), "merge-request".to_owned()];
        assert_eq!(draft_reuse_skip(&suite, false), DraftReuseSkip::None);

        github_draft.gitlab.skip_draft = true;
        assert_eq!(draft_reuse_skip(&github_draft, false), DraftReuseSkip::None);
    }

    #[test]
    fn android_changes_run_before_the_manual_offer_and_platform_filter() {
        let config = KitharaExt::load(&root()).unwrap();
        let mut rules = String::new();
        let name = "android-build";
        render_lane(
            name,
            name,
            &config.ci.lanes[name],
            &config.ci,
            false,
            &mut rules,
        )
        .unwrap();
        let (automatic, rest) = rules.split_once("when: manual").unwrap();
        assert!(rest.contains("!reference [.platform-android, rules]"));
        for kind in ["merge-request", "quarantine"] {
            assert!(automatic.contains(&format!("$KITHARA_PIPELINE_KIND == \"{kind}\"")));
        }
        for base in [
            "$KITHARA_MERGE_REQUEST_BASE_SHA",
            "$KITHARA_QUARANTINE_BASE_SHA",
        ] {
            assert!(automatic.contains(&format!("{base} == null || {base} == \"\"")));
            assert!(automatic.contains(&format!("compare_to: {base}")));
        }
        for path in ["android/**/*", "crates/kithara-ffi/**/*"] {
            assert_eq!(automatic.matches(path).count(), 2);
        }
    }

    #[test]
    fn safari_builder_and_consumer_share_review_admission() {
        let config = KitharaExt::load(&root()).unwrap();
        let lane = &config.ci.lanes["apple-safari"];
        let mut consumer = String::new();
        let mut producer = String::new();
        render_lane(
            "apple-safari",
            "apple-safari",
            lane,
            &config.ci,
            false,
            &mut consumer,
        )
        .unwrap();
        render_lane(
            "apple-safari-build",
            "apple-safari",
            lane,
            &config.ci,
            true,
            &mut producer,
        )
        .unwrap();
        assert!(consumer.starts_with("\n.catalog-apple-safari:\n  rules:\n"));
        assert!(producer.starts_with("\n.catalog-apple-safari-build:\n  rules:\n"));
        let repeat = "    - !reference [.repeated-jobs, rules]";
        let consumer_rules: Vec<_> = consumer
            .lines()
            .skip(3)
            .filter(|line| *line != repeat)
            .collect();
        let producer_rules: Vec<_> = producer.lines().skip(3).collect();
        assert_eq!(consumer_rules, producer_rules);
        assert!(!producer.contains(repeat));
        assert_eq!(consumer.matches(repeat).count(), 1);
        assert_eq!(producer.matches("compare_to:").count(), 2);
        assert!(producer.contains("$KITHARA_ADMIT_APPLE_SAFARI == \"1\""));
        assert!(
            producer.contains(
                "    - {if: '$KITHARA_PIPELINE_KIND == \"weekly\"', interruptible: true}"
            )
        );
        assert_eq!(
            producer.lines().last(),
            Some(
                "    - {if: '$KITHARA_PIPELINE_KIND =~ /^(branch|merge-request|quarantine)$/', interruptible: true, when: manual, allow_failure: true}"
            )
        );
        let jobs = gitlab_definitions(&root()).unwrap();
        let needs = jobs["apple:safari"]["needs"].as_sequence().unwrap();
        assert!(needs.iter().any(|need| {
            need["job"] == "apple:safari-build"
                && need["artifacts"] == true
                && need["optional"].is_null()
        }));
    }

    #[test]
    fn committed_rules_match_the_catalog() {
        let config = KitharaExt::load(&root()).unwrap();
        assert_eq!(
            fs::read_to_string(root().join(consts::GITLAB_CATALOG_OUTPUT)).unwrap(),
            render(&config.ci, &root()).unwrap()
        );
    }

    fn validation_lane(
        kinds_gitlab: &[&str],
        kinds_github: &[&str],
        needs: &[&str],
        unavailable: Option<&str>,
    ) -> CiLaneConfig {
        let mut lane = CiLaneConfig {
            kinds_gitlab: kinds_gitlab.iter().map(|kind| (*kind).to_owned()).collect(),
            kinds_github: kinds_github.iter().map(|kind| (*kind).to_owned()).collect(),
            needs: needs.iter().map(|need| (*need).to_owned()).collect(),
            semantics: Some(crate::config::CiCheckSemantics {
                kind: CiCheckKind::Validation,
                acceptance: "native-exit".to_owned(),
                automatic_kinds: None,
                capabilities: BTreeSet::new(),
                reports: BTreeSet::new(),
                path_globs: Vec::new(),
            }),
            ..CiLaneConfig::default()
        };
        lane.gitlab.unavailable = unavailable.map(str::to_owned);
        lane
    }

    #[test]
    fn manual_scope_is_checked_and_excludes_declared_unavailable_lanes() {
        let mut manual_only = validation_lane(&["nightly"], &["nightly"], &[], None);
        manual_only.semantics.as_mut().unwrap().automatic_kinds = Some(BTreeSet::new());
        let mut non_validation = validation_lane(&["main"], &["main"], &[], None);
        non_validation.semantics.as_mut().unwrap().kind = CiCheckKind::Publication;
        let mut config = CiProjectConfig::default();
        config.lanes = BTreeMap::from([
            (
                "lint".to_owned(),
                validation_lane(&["main"], &["main"], &[], None),
            ),
            (
                "apple-lint".to_owned(),
                validation_lane(&["main"], &["main"], &[], None),
            ),
            (
                "producer".to_owned(),
                validation_lane(&["main"], &["main"], &[], None),
            ),
            (
                "consumer".to_owned(),
                validation_lane(&["main"], &["main"], &["producer"], None),
            ),
            (
                "unavailable-win".to_owned(),
                validation_lane(&[], &["main"], &[], Some("no windows runner")),
            ),
            ("manual-only".to_owned(), manual_only),
            ("non-validation".to_owned(), non_validation),
        ]);
        let expected_gitlab = BTreeSet::from([
            "apple-lint".to_owned(),
            "consumer".to_owned(),
            "lint".to_owned(),
            "producer".to_owned(),
        ]);
        let all = manual_lanes(&config, super::super::select::Fleet::Gitlab, "all").unwrap();
        assert_eq!(all, expected_gitlab);
        for raw in [" all ", "\tall\n", "all all"] {
            assert_eq!(
                manual_lanes(&config, super::super::select::Fleet::Gitlab, raw).unwrap(),
                expected_gitlab
            );
        }
        let github_all = manual_lanes(&config, super::super::select::Fleet::Github, "all").unwrap();
        assert_eq!(
            github_all,
            BTreeSet::from([
                "apple-lint".to_owned(),
                "consumer".to_owned(),
                "lint".to_owned(),
                "producer".to_owned(),
                "unavailable-win".to_owned(),
            ])
        );
        assert_eq!(
            manual_lanes(&config, super::super::select::Fleet::Gitlab, "consumer").unwrap(),
            BTreeSet::from(["consumer".to_owned(), "producer".to_owned()])
        );
        assert_eq!(
            manual_lanes(&config, super::super::select::Fleet::Gitlab, "manual-only").unwrap(),
            BTreeSet::from(["manual-only".to_owned()])
        );
        assert_eq!(
            manual_lanes(
                &config,
                super::super::select::Fleet::Gitlab,
                "lint apple-lint"
            )
            .unwrap(),
            BTreeSet::from(["apple-lint".to_owned(), "lint".to_owned()])
        );
        for invalid in ["", "all lint", "typo", "unavailable-win", "non-validation"] {
            assert!(
                manual_lanes(&config, super::super::select::Fleet::Gitlab, invalid).is_err(),
                "{invalid}"
            );
        }
    }
}
