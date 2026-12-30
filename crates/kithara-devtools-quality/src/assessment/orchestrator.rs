use std::{
    fs,
    fs::File,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::SystemTime,
};

use anyhow::{Context, Result};
use glob::Pattern;
use kithara_devtools_context::{
    Ctx,
    common::project::QualityAssessmentStageConfig,
    io::relative_display_path as relative,
    stages::{SharedStage, StageCommand},
};
use kithara_devtools_ratchet::source_identity::{SourceDrift, SourceStamp};

use super::{
    AssessArgs, AssessmentDepth, AssessmentProfile,
    model::{StageEvidence, StageStatus},
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum DepthScope {
    All,
    DeepOnly,
}

impl DepthScope {
    pub(super) const fn applies(self, depth: AssessmentDepth) -> bool {
        match self {
            Self::All => true,
            Self::DeepOnly => matches!(depth, AssessmentDepth::Deep),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum ProfileScope {
    All,
    CompleteOnly,
}

impl ProfileScope {
    pub(super) const fn applies(self, profile: AssessmentProfile) -> bool {
        match self {
            Self::All => true,
            Self::CompleteOnly => matches!(profile, AssessmentProfile::Complete),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct ToolExpectation {
    pub(super) depth: DepthScope,
    pub(super) owner: Option<String>,
    pub(super) product_exclusion_note: Option<String>,
    pub(super) profile: ProfileScope,
    pub(super) tool: String,
    pub(super) aliases: Vec<String>,
}

#[derive(Clone, Debug)]
struct StagePlan {
    name: String,
    command: Vec<String>,
    expectations: Vec<ToolExpectation>,
    expected_artifacts: Vec<PathBuf>,
    tools: Vec<String>,
    hard_invariant: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct ArtifactStamp {
    modified: Option<SystemTime>,
    len: u64,
}

pub(super) fn refresh(
    args: &AssessArgs,
    ctx: &Ctx,
    source: &SourceStamp,
    output: &Path,
) -> Result<Vec<StageEvidence>> {
    let logs = output.join("logs");
    let stages = output.join("stages");
    fs::create_dir_all(&logs)
        .with_context(|| format!("create assessment logs: {}", logs.display()))?;
    fs::create_dir_all(&stages)
        .with_context(|| format!("create assessment stages: {}", stages.display()))?;
    let plans = plan(args, ctx, source)?;
    let mut evidence = Vec::with_capacity(plans.len());
    for stage in plans {
        let result = execute(&stage, &ctx.root, &logs)?;
        write_stage(&stages, &result)?;
        evidence.push(result);
    }
    Ok(evidence)
}

pub(super) fn reuse(output: &Path) -> Result<Vec<StageEvidence>> {
    let directory = output.join("stages");
    if !directory.is_dir() {
        return Ok(Vec::new());
    }

    let mut paths = fs::read_dir(&directory)
        .with_context(|| format!("read assessment stages: {}", directory.display()))?
        .map(|entry| {
            entry
                .map(|entry| entry.path())
                .with_context(|| format!("read assessment stage entry: {}", directory.display()))
        })
        .collect::<Result<Vec<_>>>()?;
    paths.retain(|path| {
        path.extension()
            .is_some_and(|extension| extension == "json")
    });
    paths.sort();

    paths
        .into_iter()
        .map(|path| {
            let json = fs::read(&path)
                .with_context(|| format!("read assessment stage: {}", path.display()))?;
            serde_json::from_slice(&json)
                .with_context(|| format!("parse assessment stage: {}", path.display()))
        })
        .collect()
}

pub(super) fn record_revision_drift(
    root: &Path,
    output: &Path,
    drift: &SourceDrift,
) -> Result<StageEvidence> {
    fs::create_dir_all(output.join("logs"))
        .with_context(|| format!("create assessment logs: {}", output.display()))?;
    fs::create_dir_all(output.join("stages"))
        .with_context(|| format!("create assessment stages: {}", output.display()))?;
    let log_path = output.join("logs/working-tree-stability.log");
    fs::write(
        &log_path,
        format!(
            "working tree changed during assessment\nbefore: {}\nafter: {}\n",
            drift.before().directory(),
            drift.after().directory()
        ),
    )
    .with_context(|| format!("write assessment integrity log: {}", log_path.display()))?;
    let evidence = StageEvidence {
        name: "working-tree-stability".to_owned(),
        command: vec!["internal:working-tree-stability".to_owned()],
        tools: vec!["assessment-integrity".to_owned()],
        hard_invariant: false,
        status: StageStatus::Broken,
        exit_code: None,
        log: relative(root, &log_path),
        evidence_artifacts: Vec::new(),
        note: "the assessed content changed while analyzers were running".to_owned(),
    };
    write_stage(&output.join("stages"), &evidence)?;
    Ok(evidence)
}

fn plan(args: &AssessArgs, ctx: &Ctx, source: &SourceStamp) -> Result<Vec<StagePlan>> {
    let head = source.directory();
    let full_revision = source.git_head().unwrap_or(head);
    let mut stages = if args.depth == AssessmentDepth::Deep {
        let mut stages = vec![health_plan(ctx)];
        stages.extend(supplemental_plans(ctx, false));
        stages
    } else {
        standard_plans(ctx)
    };
    stages.push(similarity_plan(args, ctx, head)?);
    stages.push(architecture_plan(args, ctx, head)?);
    if args.depth == AssessmentDepth::Deep {
        for configured in &ctx.config.quality.assessment.deep_stages {
            if configured.complete_only && args.profile != AssessmentProfile::Complete
                || !platform_matches(&configured.platforms)
            {
                continue;
            }
            stages.push(configured_plan(configured, &ctx.root, full_revision, head));
        }
    }
    Ok(stages)
}

pub(super) fn tool_expectations(ctx: &Ctx) -> Vec<ToolExpectation> {
    let mut expectations = Vec::new();
    let mut push_unique = |candidate: ToolExpectation| {
        if !expectations
            .iter()
            .any(|existing: &ToolExpectation| existing.tool == candidate.tool)
        {
            expectations.push(candidate);
        }
    };
    for stage in standard_plans(ctx) {
        for expectation in stage.expectations {
            push_unique(expectation);
        }
    }
    for expectation in health_plan(ctx).expectations {
        push_unique(expectation);
    }
    for expectation in architecture_expectations() {
        push_unique(expectation);
    }
    for expectation in similarity_expectations() {
        push_unique(expectation);
    }
    for configured in &ctx.config.quality.assessment.deep_stages {
        for expectation in configured_expectations(configured) {
            push_unique(expectation);
        }
    }
    for expectation in evidence_only_expectations() {
        push_unique(expectation);
    }
    expectations
}

fn health_plan(ctx: &Ctx) -> StagePlan {
    const STANDARD_TOOLS: &[&str] = &[
        "rustfmt",
        "cargo-sort",
        "taplo",
        "tidy-json",
        "md-formatter",
        "cargo-check",
        "clippy",
        "rustdoc",
        "ast-grep",
        "typos",
        "arch-lint",
        "style-lint",
        "idioms-lint",
        "cargo-modules-orphans",
        "quality-report",
        "workspace-tests",
        "cargo-nextest",
        "doc-tests",
    ];
    const DEEP_TOOLS: &[&str] = &[
        "cargo-deny",
        "cargo-machete",
        "cargo-hack",
        "cargo-semver-checks",
        "cargo-geiger",
        "lockbud",
    ];
    let mut expectations =
        stage_expectations("health", DepthScope::All, ProfileScope::All, STANDARD_TOOLS);
    expectations.extend(stage_expectations(
        "health",
        DepthScope::DeepOnly,
        ProfileScope::All,
        DEEP_TOOLS,
    ));
    let tools = STANDARD_TOOLS
        .iter()
        .chain(DEEP_TOOLS)
        .map(|tool| (*tool).to_owned())
        .collect();
    StagePlan {
        expectations,
        tools,
        name: "health".to_owned(),
        command: vec!["cargo".to_owned(), "xtask".to_owned(), "health".to_owned()],
        expected_artifacts: vec![
            ctx.root.join(&ctx.config.health.report_path),
            ctx.root.join("target/quality-report.md"),
        ],
        hard_invariant: true,
    }
}

fn standard_plans(ctx: &Ctx) -> Vec<StagePlan> {
    let mut stages = vec![
        shared_plan(
            "format-check",
            SharedStage::FmtCheck,
            &[
                "rustfmt",
                "cargo-sort",
                "taplo",
                "tidy-json",
                "md-formatter",
            ],
        ),
        shared_plan("clippy", SharedStage::Clippy, &["cargo-check", "clippy"]),
        shared_plan("ast-grep", SharedStage::AstGrep, &["ast-grep"]),
        shared_plan(
            "xtask-lint",
            SharedStage::Lint,
            &["arch-lint", "style-lint", "idioms-lint"],
        ),
        shared_plan("typos", SharedStage::Typos, &["typos"]),
        shared_plan("orphans", SharedStage::Orphans, &["cargo-modules-orphans"]),
    ];
    stages.extend(supplemental_plans(ctx, true));
    stages.extend([
        direct_plan(
            "workspace-tests",
            &["cargo", "xtask", "test", "--lane=workspace"],
            &["workspace-tests", "cargo-nextest"],
            &[],
            true,
        ),
        direct_plan(
            "doc-tests",
            &["cargo", "xtask", "test", "--lane=doc"],
            &["doc-tests", "rustdoc"],
            &[],
            true,
        ),
    ]);
    stages
}

fn supplemental_plans(ctx: &Ctx, include_report: bool) -> Vec<StagePlan> {
    let mut stages = vec![
        direct_plan(
            "manifest-hygiene",
            &["cargo", "xtask", "manifest", "dependency-order"],
            &["manifest-hygiene"],
            &[],
            true,
        ),
        direct_plan(
            "rstest-audit",
            &["cargo", "xtask", "quality", "rstest-audit"],
            &["rstest-audit"],
            &[],
            true,
        ),
        direct_plan(
            "unimock-check",
            &["cargo", "xtask", "quality", "unimock-check"],
            &["unimock-check"],
            &[],
            true,
        ),
        direct_plan(
            "trait-mock-audit",
            &["cargo", "xtask", "quality", "trait-mock-audit"],
            &["trait-mock-audit"],
            &[],
            true,
        ),
        direct_plan(
            "trait-mock-exceptions",
            &["cargo", "xtask", "quality", "trait-mock-exceptions"],
            &["trait-mock-exceptions"],
            &[],
            false,
        ),
    ];
    if include_report {
        stages.push(direct_plan(
            "quality-report",
            &["cargo", "xtask", "quality", "report"],
            &["quality-report"],
            &[ctx.root.join("target/quality-report.md")],
            true,
        ));
    }
    stages
}

fn shared_plan(name: &str, stage: SharedStage, tools: &[&str]) -> StagePlan {
    let StageCommand { program, args } = stage.health_command();
    let command = std::iter::once(program.to_owned()).chain(args).collect();
    let expectations = stage_expectations(name, DepthScope::All, ProfileScope::All, tools);
    StagePlan {
        command,
        expectations,
        name: name.to_owned(),
        expected_artifacts: Vec::new(),
        tools: tools.iter().map(|tool| (*tool).to_owned()).collect(),
        hard_invariant: true,
    }
}

fn direct_plan(
    name: &str,
    command: &[&str],
    tools: &[&str],
    expected_artifacts: &[PathBuf],
    hard_invariant: bool,
) -> StagePlan {
    let expectations = stage_expectations(name, DepthScope::All, ProfileScope::All, tools);
    StagePlan {
        expectations,
        hard_invariant,
        name: name.to_owned(),
        command: command.iter().map(|part| (*part).to_owned()).collect(),
        expected_artifacts: expected_artifacts.to_vec(),
        tools: tools.iter().map(|tool| (*tool).to_owned()).collect(),
    }
}

fn architecture_plan(args: &AssessArgs, ctx: &Ctx, revision: &str) -> Result<StagePlan> {
    let mut command = vec!["cargo".to_owned(), "xtask".to_owned(), "viz".to_owned()];
    if args.depth == AssessmentDepth::Standard {
        command.extend(["--semantic", "off", "--runtime", "off"].map(str::to_owned));
    }
    push_viz_scope(args, &mut command)?;
    Ok(assessment_stage_plan(
        ctx,
        revision,
        StageSpec {
            command,
            tools: &["architecture", "cargo-metadata"],
            name: "architecture",
            target_directory: "target/architecture",
            expectations: architecture_expectations(),
        },
    ))
}

fn similarity_plan(args: &AssessArgs, ctx: &Ctx, revision: &str) -> Result<StagePlan> {
    let mut command = vec![
        "cargo".to_owned(),
        "xtask".to_owned(),
        "similarity".to_owned(),
        "--profile".to_owned(),
        similarity_profile(args).to_owned(),
    ];
    push_default_excluded(args, &mut command);
    command.extend(similarity_roots(args, ctx)?);
    Ok(assessment_stage_plan(
        ctx,
        revision,
        StageSpec {
            command,
            tools: &["similarity-native", "similarity-rs"],
            name: "similarity",
            target_directory: "target/similarity",
            expectations: similarity_expectations(),
        },
    ))
}

fn stage_expectations(
    owner: &str,
    depth: DepthScope,
    profile: ProfileScope,
    tools: &[&str],
) -> Vec<ToolExpectation> {
    tools
        .iter()
        .map(|tool| ToolExpectation {
            depth,
            profile,
            owner: Some(owner.to_owned()),
            product_exclusion_note: None,
            tool: (*tool).to_owned(),
            aliases: Vec::new(),
        })
        .collect()
}

fn architecture_expectations() -> Vec<ToolExpectation> {
    vec![
        ToolExpectation {
            depth: DepthScope::All,
            owner: Some("architecture".to_owned()),
            product_exclusion_note: None,
            profile: ProfileScope::All,
            tool: "architecture".to_owned(),
            aliases: vec![
                "cargo-depgraph".to_owned(),
                "cargo-modules-structure".to_owned(),
            ],
        },
        ToolExpectation {
            depth: DepthScope::All,
            owner: Some("architecture".to_owned()),
            product_exclusion_note: None,
            profile: ProfileScope::All,
            tool: "cargo-metadata".to_owned(),
            aliases: Vec::new(),
        },
        ToolExpectation {
            depth: DepthScope::All,
            owner: Some("architecture".to_owned()),
            product_exclusion_note: Some("excluded by the product profile".to_owned()),
            profile: ProfileScope::CompleteOnly,
            tool: "integration-test-surfaces".to_owned(),
            aliases: Vec::new(),
        },
        ToolExpectation {
            depth: DepthScope::All,
            owner: Some("architecture".to_owned()),
            product_exclusion_note: Some(
                "xtask, devtools, and test utilities are excluded by the product profile"
                    .to_owned(),
            ),
            profile: ProfileScope::CompleteOnly,
            tool: "tooling-surfaces".to_owned(),
            aliases: Vec::new(),
        },
    ]
}

fn similarity_expectations() -> Vec<ToolExpectation> {
    vec![ToolExpectation {
        depth: DepthScope::All,
        owner: Some("similarity".to_owned()),
        product_exclusion_note: None,
        profile: ProfileScope::All,
        tool: "similarity-native".to_owned(),
        aliases: vec!["similarity-rs".to_owned()],
    }]
}

fn configured_expectations(config: &QualityAssessmentStageConfig) -> Vec<ToolExpectation> {
    let profile = if config.complete_only {
        ProfileScope::CompleteOnly
    } else {
        ProfileScope::All
    };
    config
        .tools
        .iter()
        .map(|tool| ToolExpectation {
            profile,
            depth: DepthScope::DeepOnly,
            owner: Some(config.name.clone()),
            product_exclusion_note: None,
            tool: tool.clone(),
            aliases: Vec::new(),
        })
        .collect()
}

fn evidence_only_expectations() -> Vec<ToolExpectation> {
    const TOOLS: &[(&str, ProfileScope)] = &[
        ("extended-clippy", ProfileScope::All),
        ("cargo-shear", ProfileScope::All),
        ("cha", ProfileScope::All),
        ("rustqual", ProfileScope::All),
        ("pmat", ProfileScope::All),
        ("cargo-dupes", ProfileScope::All),
        ("cargo-public-api", ProfileScope::All),
        ("cargo-bloat", ProfileScope::All),
        ("selenium-tests", ProfileScope::CompleteOnly),
        ("feature-gate", ProfileScope::CompleteOnly),
        ("cargo-llvm-cov", ProfileScope::All),
        ("cargo-crap", ProfileScope::All),
        ("cargo-mutants", ProfileScope::All),
        ("loom", ProfileScope::All),
        ("rtsan", ProfileScope::All),
        ("perf-suite", ProfileScope::All),
        ("perf-compare", ProfileScope::All),
        ("benchmarks", ProfileScope::All),
        ("memory", ProfileScope::All),
        ("wasm-check", ProfileScope::All),
        ("wasm-build", ProfileScope::All),
        ("wasm-tests", ProfileScope::All),
        ("wasm-size", ProfileScope::All),
        ("wasm-slim", ProfileScope::All),
        ("apple-build", ProfileScope::All),
        ("apple-xcframework", ProfileScope::All),
        ("apple-docs", ProfileScope::All),
        ("android-build", ProfileScope::All),
        ("android-aar", ProfileScope::All),
    ];
    TOOLS
        .iter()
        .map(|&(tool, profile)| ToolExpectation {
            depth: DepthScope::DeepOnly,
            owner: None,
            product_exclusion_note: None,
            profile,
            tool: tool.to_owned(),
            aliases: Vec::new(),
        })
        .collect()
}

pub(super) fn similarity_roots(args: &AssessArgs, ctx: &Ctx) -> Result<Vec<String>> {
    if let Some(krate) = args.krate.as_deref() {
        return Ok(vec![package_scan_root(
            ctx,
            krate,
            args.profile == AssessmentProfile::Complete,
        )?]);
    }
    if let Some(module) = args.module.as_deref() {
        let (krate, module) = module
            .split_once("::")
            .ok_or_else(|| anyhow::anyhow!("module scope must be `package::module`"))?;
        let source = package_source(ctx, krate)?;
        let relative = format!("{source}/{}", module.replace("::", "/"));
        let file = format!("{relative}.rs");
        return Ok(vec![if ctx.root.join(&file).is_file() {
            file
        } else {
            relative
        }]);
    }
    let complete = args.profile == AssessmentProfile::Complete;
    let patterns = if complete {
        Vec::new()
    } else {
        ctx.config
            .architecture
            .filters
            .exclude_crates
            .iter()
            .map(|pattern| {
                Pattern::new(pattern)
                    .with_context(|| format!("invalid architecture exclusion glob `{pattern}`"))
            })
            .collect::<Result<Vec<_>>>()?
    };
    let mut roots = ctx
        .metadata()?
        .workspace_packages()
        .into_iter()
        .filter(|package| {
            !patterns
                .iter()
                .any(|pattern| pattern.matches(package.name.as_str()))
        })
        .map(|package| package_scan_root(ctx, package.name.as_str(), complete))
        .collect::<Result<Vec<_>>>()?;
    roots.retain(|root| ctx.root.join(root).is_dir());
    roots.sort();
    roots.dedup();
    Ok(roots)
}

fn package_source(ctx: &Ctx, package_name: &str) -> Result<String> {
    package_scan_root(ctx, package_name, false)
}

fn package_scan_root(ctx: &Ctx, package_name: &str, include_tests: bool) -> Result<String> {
    let package = ctx
        .metadata()?
        .workspace_packages()
        .into_iter()
        .find(|package| package.name == package_name)
        .ok_or_else(|| anyhow::anyhow!("workspace package not found: {package_name}"))?;
    let root = package
        .manifest_path
        .parent()
        .context("package manifest has no parent")?
        .as_std_path();
    let scan_root = if include_tests {
        root.to_path_buf()
    } else {
        root.join("src")
    };
    Ok(scan_root
        .strip_prefix(&ctx.root)
        .unwrap_or(&scan_root)
        .to_string_lossy()
        .replace('\\', "/"))
}

fn configured_plan(
    config: &QualityAssessmentStageConfig,
    root: &Path,
    revision: &str,
    short_revision: &str,
) -> StagePlan {
    StagePlan {
        name: config.name.clone(),
        command: config
            .command
            .iter()
            .map(|part| expand(part, revision, short_revision))
            .collect(),
        expectations: configured_expectations(config),
        expected_artifacts: config
            .expected_artifacts
            .iter()
            .map(|artifact| root.join(expand(artifact, revision, short_revision)))
            .collect(),
        tools: config.tools.clone(),
        hard_invariant: config.hard_invariant,
    }
}

fn expand(value: &str, revision: &str, short_revision: &str) -> String {
    value
        .replace("{revision}", revision)
        .replace("{short_revision}", short_revision)
}

fn execute(plan: &StagePlan, root: &Path, logs: &Path) -> Result<StageEvidence> {
    let log_path = logs.join(format!("{}.log", plan.name));
    let before = plan
        .expected_artifacts
        .iter()
        .map(|artifact| artifact_stamp(artifact))
        .collect::<Vec<_>>();
    let stdout = File::create(&log_path)
        .with_context(|| format!("create assessment log: {}", log_path.display()))?;
    let stderr = stdout
        .try_clone()
        .with_context(|| format!("clone assessment log: {}", log_path.display()))?;
    let program = plan
        .command
        .first()
        .context("assessment stage command is empty")?;
    let status = Command::new(program)
        .args(&plan.command[1..])
        .current_dir(root)
        .stdout(Stdio::from(stdout))
        .stderr(Stdio::from(stderr))
        .status();
    let evidence_artifacts = plan
        .expected_artifacts
        .iter()
        .zip(&before)
        .filter(|(artifact, stamp)| artifact_is_fresh(artifact, **stamp))
        .map(|(artifact, _)| relative(root, artifact))
        .collect::<Vec<_>>();
    let expected_complete = plan.expected_artifacts.is_empty()
        || evidence_artifacts.len() == plan.expected_artifacts.len();
    let incomplete_manifest = plan
        .expected_artifacts
        .iter()
        .filter(|path| {
            path.file_name().is_some_and(|name| name == "manifest.json") && path.is_file()
        })
        .try_fold(false, |incomplete, path| -> Result<bool> {
            let bytes = fs::read(path)
                .with_context(|| format!("read child manifest: {}", path.display()))?;
            let manifest: serde_json::Value = serde_json::from_slice(&bytes)
                .with_context(|| format!("parse child manifest: {}", path.display()))?;
            Ok(incomplete || manifest["status"].as_str() == Some("incomplete"))
        })?;
    let environment_failure = fs::read_to_string(&log_path).ok().is_some_and(|log| {
        [
            "no such command:",
            "command not found",
            "is not installed",
            "not found in registry",
        ]
        .iter()
        .any(|marker| log.to_ascii_lowercase().contains(marker))
    });
    let (stage_status, exit_code, note) = match status {
        Ok(status) if incomplete_manifest => (
            StageStatus::Broken,
            status.code(),
            "stage produced an incomplete manifest".to_owned(),
        ),
        Ok(status) if status.success() && expected_complete => (
            StageStatus::Clean,
            status.code(),
            "stage completed".to_owned(),
        ),
        Ok(status) if environment_failure => (
            StageStatus::Broken,
            status.code(),
            "required analyzer is unavailable".to_owned(),
        ),
        Ok(status) if expected_complete => (
            StageStatus::Findings,
            status.code(),
            format!(
                "stage exited with {:?}; evidence was preserved",
                status.code()
            ),
        ),
        Ok(status) => (
            StageStatus::Broken,
            status.code(),
            "stage did not produce every required artifact".to_owned(),
        ),
        Err(error) => (
            StageStatus::Broken,
            None,
            format!("stage could not start: {error}"),
        ),
    };
    Ok(StageEvidence {
        exit_code,
        evidence_artifacts,
        note,
        name: plan.name.clone(),
        command: plan.command.clone(),
        tools: plan.tools.clone(),
        hard_invariant: plan.hard_invariant,
        status: stage_status,
        log: relative(root, &log_path),
    })
}

fn artifact_stamp(path: &Path) -> Option<ArtifactStamp> {
    let metadata = path.metadata().ok()?;
    Some(ArtifactStamp {
        modified: metadata.modified().ok(),
        len: metadata.len(),
    })
}

fn artifact_is_fresh(path: &Path, before: Option<ArtifactStamp>) -> bool {
    let Some(after) = artifact_stamp(path) else {
        return false;
    };
    before.is_none_or(|before| before != after)
}

fn write_stage(directory: &Path, stage: &StageEvidence) -> Result<()> {
    let path = directory.join(format!("{}.json", stage.name));
    let json = serde_json::to_string_pretty(stage).context("serialize assessment stage")?;
    fs::write(&path, format!("{json}\n"))
        .with_context(|| format!("write assessment stage: {}", path.display()))
}

fn platform_matches(platforms: &[String]) -> bool {
    platforms.is_empty()
        || platforms
            .iter()
            .any(|platform| platform == std::env::consts::OS)
}

struct StageSpec<'a> {
    tools: &'a [&'a str],
    name: &'a str,
    target_directory: &'a str,
    command: Vec<String>,
    expectations: Vec<ToolExpectation>,
}

fn assessment_stage_plan(ctx: &Ctx, revision: &str, spec: StageSpec<'_>) -> StagePlan {
    let StageSpec {
        tools,
        name,
        target_directory,
        command,
        expectations,
    } = spec;
    StagePlan {
        command,
        expectations,
        name: name.to_owned(),
        expected_artifacts: vec![
            ctx.root
                .join(target_directory)
                .join(revision)
                .join("manifest.json"),
        ],
        tools: tools.iter().map(|tool| (*tool).to_owned()).collect(),
        hard_invariant: false,
    }
}

fn push_default_excluded(args: &AssessArgs, command: &mut Vec<String>) {
    if include_default_excluded(args) {
        command.push("--include-default-excluded".to_owned());
    }
}

fn push_viz_scope(args: &AssessArgs, command: &mut Vec<String>) -> Result<()> {
    push_default_excluded(args, command);
    if let Some(krate) = args.krate.as_deref() {
        command.extend(["--crate".to_owned(), krate.to_owned()]);
    }
    if let Some(module) = args.module.as_deref() {
        let (krate, module) = module
            .split_once("::")
            .ok_or_else(|| anyhow::anyhow!("module scope must be `package::module`"))?;
        command.extend([
            "--crate".to_owned(),
            krate.to_owned(),
            "--module".to_owned(),
            module.to_owned(),
        ]);
    }
    Ok(())
}

pub(super) fn include_default_excluded(args: &AssessArgs) -> bool {
    args.profile == AssessmentProfile::Complete || args.krate.is_some() || args.module.is_some()
}

fn similarity_profile(args: &AssessArgs) -> &'static str {
    if args.profile == AssessmentProfile::Complete {
        "strict"
    } else {
        "advisory"
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use kithara_devtools_ratchet::source_identity::ClosingCheck;
    use tempfile::tempdir;

    use super::*;

    #[test]
    fn revision_drift_creates_directories_without_saved_stages() {
        let (temp, ctx) = context("");
        let before = super::super::collect::capture_source(&ctx).expect("starting source");
        fs::write(temp.path().join("demo/src/lib.rs"), "pub struct Changed;\n")
            .expect("source change");
        let ClosingCheck::Drifted(drift) =
            super::super::collect::verify_closing_source(&ctx, &before).expect("closing source")
        else {
            panic!("expected drift");
        };
        let output = temp.path().join("target/quality-assessment/new");
        assert!(!output.exists());
        let evidence = record_revision_drift(temp.path(), &output, &drift).expect("drift evidence");
        assert_eq!(evidence.status, StageStatus::Broken);
        assert!(output.join("logs/working-tree-stability.log").is_file());
        assert!(output.join("stages/working-tree-stability.json").is_file());
        let saved = reuse(&output).expect("saved drift stage");
        assert_eq!(saved.len(), 1);
        assert_eq!(saved[0].status, StageStatus::Broken);
    }

    fn context(config: &str) -> (tempfile::TempDir, Ctx) {
        let temp = tempdir().expect("tempdir");
        fs::write(
            temp.path().join("Cargo.toml"),
            "[workspace]\nmembers = [\"demo\"]\nresolver = \"3\"\n",
        )
        .expect("workspace manifest");
        fs::create_dir_all(temp.path().join("demo/src")).expect("source directory");
        fs::write(
            temp.path().join("demo/Cargo.toml"),
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        )
        .expect("package manifest");
        fs::write(temp.path().join("demo/src/lib.rs"), "pub struct Demo;\n").expect("source");
        fs::create_dir_all(temp.path().join(".config")).expect("config directory");
        fs::write(temp.path().join(".config/xtask.toml"), config).expect("xtask config");
        let ctx = Ctx::load_from_manifest(&temp.path().join("Cargo.toml")).expect("context");
        (temp, ctx)
    }

    #[test]
    fn deep_complete_plan_adds_configured_stages_without_operational_commands() {
        let (_temp, ctx) = context(
            r#"
[[quality.assessment.deep_stages]]
name = "mutation"
command = ["just", "test", "mutants", "ci", "target/mutants"]
tools = ["cargo-mutants"]
complete_only = true
"#,
        );
        let args = AssessArgs {
            profile: AssessmentProfile::Complete,
            depth: AssessmentDepth::Deep,
            krate: None,
            module: None,
            baseline: None,
            reuse_existing: false,
        };

        let source = super::super::collect::capture_source(&ctx).expect("source");
        let plan = plan(&args, &ctx, &source).expect("assessment plan");
        let names = plan
            .iter()
            .map(|stage| stage.name.as_str())
            .collect::<Vec<_>>();
        let commands = plan
            .iter()
            .flat_map(|stage| stage.command.iter())
            .map(String::as_str)
            .collect::<Vec<_>>();

        assert!(names.contains(&"health"));
        assert!(names.contains(&"architecture"));
        assert!(names.contains(&"manifest-hygiene"));
        assert!(names.contains(&"rstest-audit"));
        assert!(names.contains(&"mutation"));
        assert!(names.contains(&"similarity"));
        assert!(!names.contains(&"workspace-tests"));
        let similarity = plan
            .iter()
            .find(|stage| stage.name == "similarity")
            .expect("similarity stage");
        assert!(similarity.command.iter().any(|part| part == "demo"));
        assert!(
            !commands.iter().any(|argument| {
                matches!(*argument, "install" | "release" | "publish" | "open")
            })
        );
    }

    #[test]
    fn product_plan_runs_a_profile_specific_similarity_scan() {
        let (_temp, ctx) = context("");
        let args = AssessArgs {
            profile: AssessmentProfile::Product,
            depth: AssessmentDepth::Standard,
            krate: None,
            module: None,
            baseline: None,
            reuse_existing: false,
        };

        let source = super::super::collect::capture_source(&ctx).expect("source");
        let plan = plan(&args, &ctx, &source).expect("assessment plan");
        let names = plan
            .iter()
            .map(|stage| stage.name.as_str())
            .collect::<Vec<_>>();
        let similarity = plan
            .iter()
            .find(|stage| stage.name == "similarity")
            .expect("similarity stage");

        assert!(!names.contains(&"health"));
        assert!(names.contains(&"format-check"));
        assert!(names.contains(&"workspace-tests"));
        assert!(names.contains(&"quality-report"));
        assert!(
            similarity
                .command
                .windows(2)
                .any(|pair| pair == ["--profile", "advisory"])
        );
        assert!(similarity.command.iter().any(|part| part == "demo/src"));
        assert!(!similarity.hard_invariant);
    }

    #[test]
    fn assessment_omits_dependency_scanners_without_a_workspace_verdict() {
        let (_temp, ctx) = context("");
        let standard = standard_plans(&ctx);
        let health = health_plan(&ctx);

        assert!(
            !standard
                .iter()
                .any(|stage| stage.name == "workspace-unused-pub")
        );
        assert!(
            !health
                .tools
                .iter()
                .any(|tool| matches!(tool.as_str(), "cargo-shear" | "cargo-workspace-unused-pub"))
        );
    }

    #[test]
    fn a_new_expected_artifact_is_fresh() {
        let temp = tempdir().expect("tempdir");
        let artifact = temp.path().join("report.json");

        assert!(!artifact_is_fresh(&artifact, artifact_stamp(&artifact)));
        fs::write(&artifact, "{}").expect("artifact");
        assert!(artifact_is_fresh(&artifact, None));
    }

    #[test]
    fn reuse_reads_saved_stages_in_stable_order() {
        let temp = tempdir().expect("tempdir");
        let directory = temp.path().join("stages");
        fs::create_dir_all(&directory).expect("stages directory");
        for name in ["zeta", "alpha"] {
            write_stage(
                &directory,
                &StageEvidence {
                    name: name.to_owned(),
                    command: vec!["just".to_owned(), name.to_owned()],
                    tools: vec![name.to_owned()],
                    hard_invariant: false,
                    status: StageStatus::Findings,
                    exit_code: Some(1),
                    log: format!("logs/{name}.log"),
                    evidence_artifacts: vec![format!("target/{name}.json")],
                    note: "saved evidence".to_owned(),
                },
            )
            .expect("write stage");
        }

        let stages = reuse(temp.path()).expect("reuse stages");
        let names = stages
            .iter()
            .map(|stage| stage.name.as_str())
            .collect::<Vec<_>>();

        assert_eq!(names, ["alpha", "zeta"]);
        assert_eq!(stages[0].status, StageStatus::Findings);
        assert_eq!(stages[0].evidence_artifacts, ["target/alpha.json"]);
    }

    #[test]
    fn reuse_rejects_malformed_stage_evidence() {
        let temp = tempdir().expect("tempdir");
        let directory = temp.path().join("stages");
        fs::create_dir_all(&directory).expect("stages directory");
        fs::write(directory.join("broken.json"), "{").expect("broken stage");

        let error = reuse(temp.path()).expect_err("malformed stage must fail");

        assert!(error.to_string().contains("parse assessment stage"));
        assert!(error.to_string().contains("broken.json"));
    }

    #[test]
    fn expectations_include_unavailable_platform_and_preserve_plan_filter() {
        let (_temp, ctx) = context(
            r#"
[[quality.assessment.deep_stages]]
name = "unavailable-platform"
command = ["just", "platform", "unavailable"]
tools = ["host-specific-tool"]
platforms = ["unavailable-os"]
"#,
        );
        let args = AssessArgs {
            depth: AssessmentDepth::Deep,
            profile: AssessmentProfile::Complete,
            baseline: None,
            krate: None,
            module: None,
            reuse_existing: false,
        };
        let source = super::super::collect::capture_source(&ctx).expect("source");
        let stages = plan(&args, &ctx, &source).expect("plan");
        assert!(
            !stages
                .iter()
                .any(|stage| stage.name == "unavailable-platform")
        );

        let expectations = tool_expectations(&ctx);
        let expected = expectations
            .iter()
            .find(|item| item.tool == "host-specific-tool")
            .expect("unavailable-platform expectation");
        assert_eq!(expected.depth, DepthScope::DeepOnly);
        assert_eq!(expected.profile, ProfileScope::All);
        assert_eq!(expected.owner.as_deref(), Some("unavailable-platform"));
    }

    #[test]
    fn built_in_stage_plans_attach_typed_expectations_and_aliases() {
        let (_temp, ctx) = context("");
        let args = AssessArgs {
            depth: AssessmentDepth::Deep,
            profile: AssessmentProfile::Complete,
            baseline: None,
            krate: None,
            module: None,
            reuse_existing: false,
        };
        let source = super::super::collect::capture_source(&ctx).expect("source");
        let stages = plan(&args, &ctx, &source).expect("plan");

        let architecture = stages
            .iter()
            .find(|stage| stage.name == "architecture")
            .expect("architecture stage");
        let arch_tool = architecture
            .expectations
            .iter()
            .find(|item| item.tool == "architecture")
            .expect("architecture expectation");
        assert_eq!(
            arch_tool.aliases,
            ["cargo-depgraph", "cargo-modules-structure"]
        );
        let integration = architecture
            .expectations
            .iter()
            .find(|item| item.tool == "integration-test-surfaces")
            .expect("integration surface expectation");
        assert_eq!(integration.profile, ProfileScope::CompleteOnly);

        let similarity = stages
            .iter()
            .find(|stage| stage.name == "similarity")
            .expect("similarity stage");
        let sim_tool = similarity
            .expectations
            .iter()
            .find(|item| item.tool == "similarity-native")
            .expect("similarity expectation");
        assert_eq!(sim_tool.aliases, ["similarity-rs"]);

        let health = health_plan(&ctx);
        let clippy = health
            .expectations
            .iter()
            .find(|item| item.tool == "clippy")
            .expect("clippy expectation");
        let deny = health
            .expectations
            .iter()
            .find(|item| item.tool == "cargo-deny")
            .expect("cargo-deny expectation");
        assert_eq!(clippy.depth, DepthScope::All);
        assert_eq!(deny.depth, DepthScope::DeepOnly);
    }

    #[test]
    fn empty_or_partial_deep_stages_keeps_mandatory_deep_expectations() {
        let (_empty_temp, empty_ctx) = context("");
        assert!(empty_ctx.config.quality.assessment.deep_stages.is_empty());
        let (_partial_temp, partial_ctx) = context(
            r#"
[[quality.assessment.deep_stages]]
name = "custom-loom"
command = ["just", "test", "loom"]
tools = ["loom"]
"#,
        );
        for (label, ctx) in [("empty", &empty_ctx), ("partial", &partial_ctx)] {
            let expectations = tool_expectations(ctx);
            for required in [
                "extended-clippy",
                "apple-build",
                "loom",
                "rtsan",
                "cargo-crap",
                "cargo-mutants",
            ] {
                let entry = expectations
                    .iter()
                    .find(|item| item.tool == required)
                    .unwrap_or_else(|| {
                        panic!("{label}: missing mandatory deep expectation {required}")
                    });
                assert_eq!(entry.depth, DepthScope::DeepOnly);
                assert_eq!(entry.profile, ProfileScope::All);
            }
            let selenium = expectations
                .iter()
                .find(|item| item.tool == "selenium-tests")
                .expect("selenium-tests expectation");
            assert_eq!(selenium.profile, ProfileScope::CompleteOnly);
        }
        let partial_loom = tool_expectations(&partial_ctx)
            .into_iter()
            .find(|item| item.tool == "loom")
            .expect("configured loom expectation");
        assert_eq!(partial_loom.owner.as_deref(), Some("custom-loom"));
    }

    #[cfg(unix)]
    mod native {
        use super::*;

        #[test]
        fn incomplete_child_manifest_breaks_successful_and_failed_stages() {
            let temp = tempdir().expect("tempdir");
            let logs = temp.path().join("logs");
            fs::create_dir_all(&logs).expect("logs");
            for exit in [0, 1] {
                let root = temp.path().join(format!("child-{exit}"));
                fs::create_dir_all(&root).expect("child directory");
                let plan = StagePlan {
                    name: format!("child-{exit}"),
                    command: vec![
                        "sh".to_owned(),
                        "-c".to_owned(),
                        format!(
                            "printf '%s' '{{\"status\":\"incomplete\"}}' > manifest.json; exit {exit}"
                        ),
                    ],
                    expectations: Vec::new(),
                    expected_artifacts: vec![root.join("manifest.json")],
                    tools: vec!["architecture".to_owned()],
                    hard_invariant: false,
                };
                let evidence = execute(&plan, &root, &logs).expect("stage evidence");
                assert_eq!(evidence.status, StageStatus::Broken, "exit {exit}");
                assert_eq!(evidence.exit_code, Some(exit));
                assert_eq!(evidence.evidence_artifacts, ["manifest.json"]);
                assert_eq!(evidence.note, "stage produced an incomplete manifest");
            }
        }
    }
}
