use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result};
use cargo_metadata::{Metadata, Package};
use glob::Pattern;
use kithara_devtools_context::{
    Ctx,
    common::{project::QualityAssessmentToolPolicyConfig, scope::Scope as RatchetScope},
    io::relative_display_path as relative,
};
use kithara_devtools_ratchet::{
    baseline::Baseline,
    source_identity::{self, CaptureRequest, ClosingCheck, SourceStamp},
    walker::walk_rs_files,
};

use super::{
    AssessArgs, AssessmentDepth, AssessmentProfile,
    adapters::{self, CoverageEvidence},
    model::{
        AnalysisStatus, Assessment, BaselineComparison, CoverageStatus, Finding, Scope,
        StageEvidence, StageStatus, Summary, ToolCoverage, Verdict,
    },
    orchestrator::{self, DepthScope, ToolExpectation},
};
use crate::consts;

struct ScopeSelection {
    kind: &'static str,
    package_root: Option<PathBuf>,
    name: String,
    module_paths: Vec<PathBuf>,
}

pub(super) fn capture_source(ctx: &Ctx) -> Result<SourceStamp> {
    let excluded = source_identity::default_excluded_outputs(ctx);
    let scope = RatchetScope::default();
    source_identity::capture(&CaptureRequest::new(&ctx.root, &scope, &excluded))
}

pub(super) fn verify_closing_source(ctx: &Ctx, before: &SourceStamp) -> Result<ClosingCheck> {
    let excluded = source_identity::default_excluded_outputs(ctx);
    let scope = RatchetScope::default();
    source_identity::verify_closing(&CaptureRequest::new(&ctx.root, &scope, &excluded), before)
}

pub(super) fn collect(
    args: &AssessArgs,
    ctx: &Ctx,
    source: &SourceStamp,
    stages: &[StageEvidence],
) -> Result<Assessment> {
    let metadata = ctx.metadata()?;
    let selection = select_scope(args, metadata, &ctx.root)?;
    let (loc, workspace_loc) = scope_loc(args.profile, &selection, ctx, metadata)?;
    let debt_threshold = scaled_threshold(loc, workspace_loc, selection.kind);
    let mut findings = baseline_findings(args.profile, &selection, ctx)?;
    let baseline_entries = findings.len();
    findings.extend(stage_findings(stages, &selection.name));
    let adapted = adapters::collect(ctx, source, &selection.name, args, stages)?;
    findings.extend(adapted.findings);
    let debt_units = findings.iter().map(|finding| finding.debt_units).sum();
    let mut tool_coverage = tool_coverage(args, ctx, stages, &adapted.coverage);
    tool_coverage.push(ToolCoverage {
        tool: "lcom4".to_owned(),
        status: CoverageStatus::Executed,
        owner: Some("cohesion".to_owned()),
        note: "Native source-level diagnostic; limitations and unresolved ownership are recorded in lcom4.notes.".to_owned(),
        evidence_artifacts: vec!["assessment.json".to_owned()],
    });
    let evidence_gaps = tool_coverage
        .iter()
        .filter(|coverage| coverage.status == CoverageStatus::EvidenceGap)
        .count();
    let gap_findings = coverage_gap_findings(&tool_coverage, &selection.name, &findings);
    findings.extend(gap_findings);
    findings.sort_by(|left, right| left.id.cmp(&right.id));
    let comparison = args
        .baseline
        .as_deref()
        .map(|path| compare_baseline(path, debt_units, findings.len()))
        .transpose()?;
    let debt_regressed = comparison
        .as_ref()
        .is_some_and(|comparison| comparison.debt_delta > 0);
    let stage_findings = stages
        .iter()
        .filter(|stage| stage.status == StageStatus::Findings)
        .count();
    let hard_invariant = findings
        .iter()
        .any(|finding| finding.category == "hard-invariant");
    let corroborated = has_corroborated_location(&findings);
    let diagnostic_findings = findings
        .iter()
        .filter(|finding| finding.debt_units == 0 && finding.category != "evidence-gap")
        .count();
    let verdict = verdict(
        debt_units,
        debt_threshold,
        debt_regressed,
        hard_invariant,
        corroborated,
        stage_findings + diagnostic_findings,
        evidence_gaps,
    );
    let output_directory =
        output_directory(&ctx.root, source.directory(), args.profile, args.depth);
    let selected_module = args
        .module
        .as_deref()
        .and_then(|module| module.split_once("::"));
    let lcom4 = crate::cohesion::collect(
        ctx,
        args.profile == AssessmentProfile::Complete,
        args.krate
            .as_deref()
            .or_else(|| selected_module.map(|(package, _)| package)),
        selected_module.map(|(_, module)| module),
    )?;
    Ok(Assessment {
        lcom4,
        schema_version: consts::COLLECT_SCHEMA_VERSION,
        revision: source.directory().to_owned(),
        content_digest: source.content_digest().map(str::to_owned),
        source_identity: Some(source.clone()),
        profile: args.profile,
        depth: args.depth,
        scope: Scope {
            loc,
            workspace_loc,
            kind: selection.kind.to_owned(),
            name: selection.name,
        },
        status: if stages
            .iter()
            .any(|stage| stage.status == StageStatus::Broken)
        {
            AnalysisStatus::Partial
        } else {
            AnalysisStatus::Complete
        },
        verdict,
        summary: Summary {
            debt_units,
            debt_threshold,
            baseline_entries,
            evidence_gaps,
            findings: findings.len(),
            signals: adapted.signals.len(),
        },
        findings,
        signals: adapted.signals,
        tool_coverage,
        stages: stages.to_vec(),
        comparison,
        output_directory,
    })
}

fn coverage_gap_findings(
    coverage: &[ToolCoverage],
    scope: &str,
    existing_findings: &[Finding],
) -> Vec<Finding> {
    coverage
        .iter()
        .filter(|entry| entry.status == CoverageStatus::EvidenceGap)
        .filter(|entry| {
            !existing_findings
                .iter()
                .any(|finding| finding.tool == entry.tool && finding.category == "evidence-gap")
        })
        .map(|entry| Finding {
            id: format!("coverage:{}:evidence-gap", entry.tool),
            tool: entry.tool.clone(),
            scope: scope.to_owned(),
            category: "evidence-gap".to_owned(),
            severity: "warning".to_owned(),
            confidence: 1.0,
            debt_units: 0,
            locations: Vec::new(),
            evidence_artifacts: entry.evidence_artifacts.clone(),
            baseline_state: "unbaselined".to_owned(),
            recommended_action: format!(
                "Run or supply `{}` evidence before making a complete health claim.",
                entry.tool
            ),
        })
        .collect()
}

fn select_scope(args: &AssessArgs, metadata: &Metadata, root: &Path) -> Result<ScopeSelection> {
    if let Some(module) = args.module.as_deref() {
        let (package_name, module_name) = module
            .split_once("::")
            .ok_or_else(|| anyhow::anyhow!("module scope must be `package::module`"))?;
        let package = package(metadata, package_name)?;
        let package_root = package_root(package)?;
        let relative = package_root
            .strip_prefix(root)
            .unwrap_or(&package_root)
            .to_path_buf();
        let module_path = module_name.replace("::", "/");
        return Ok(ScopeSelection {
            kind: "module",
            name: module.to_owned(),
            package_root: Some(relative.clone()),
            module_paths: vec![
                relative.join("src").join(format!("{module_path}.rs")),
                relative.join("src").join(module_path),
            ],
        });
    }
    if let Some(package_name) = args.krate.as_deref() {
        let package = package(metadata, package_name)?;
        let package_root = package_root(package)?;
        return Ok(ScopeSelection {
            kind: "crate",
            name: package_name.to_owned(),
            package_root: Some(
                package_root
                    .strip_prefix(root)
                    .unwrap_or(&package_root)
                    .to_path_buf(),
            ),
            module_paths: Vec::new(),
        });
    }
    Ok(ScopeSelection {
        kind: "workspace",
        name: "workspace".to_owned(),
        package_root: None,
        module_paths: Vec::new(),
    })
}

fn package<'a>(metadata: &'a Metadata, name: &str) -> Result<&'a Package> {
    metadata
        .workspace_packages()
        .into_iter()
        .find(|package| package.name == name)
        .ok_or_else(|| anyhow::anyhow!("workspace package not found: {name}"))
}

fn package_root(package: &Package) -> Result<PathBuf> {
    package
        .manifest_path
        .parent()
        .map(|path| path.as_std_path().to_path_buf())
        .context("package manifest has no parent directory")
}

fn baseline_findings(
    profile: AssessmentProfile,
    selection: &ScopeSelection,
    ctx: &Ctx,
) -> Result<Vec<Finding>> {
    let excluded_packages = excluded_package_roots(ctx)?;
    let mut findings = Vec::new();
    for namespace in ["arch", "style", "idioms"] {
        let directory = ctx.root.join(".config").join(namespace);
        let baseline = Baseline::load(&directory)?;
        let artifact = relative(&ctx.root, &directory.join("baseline.toml"));
        for (check, entries) in baseline.checks {
            for (key, count) in entries {
                if !key_in_scope(&key, selection)
                    || profile == AssessmentProfile::Product
                        && selection.kind == "workspace"
                        && !is_product_key(&key, &excluded_packages)
                {
                    continue;
                }
                findings.push(Finding {
                    id: format!("baseline:{namespace}:{check}:{key}"),
                    tool: format!("{namespace}-lint"),
                    scope: selection.name.clone(),
                    category: "lint-debt".to_owned(),
                    severity: "warning".to_owned(),
                    confidence: 1.0,
                    debt_units: count,
                    locations: vec![key.clone()],
                    evidence_artifacts: vec![artifact.clone()],
                    baseline_state: "existing".to_owned(),
                    recommended_action: format!(
                        "Remove the `{check}` violation and ratchet the {namespace} baseline down."
                    ),
                });
            }
        }
    }
    Ok(findings)
}

fn key_in_scope(key: &str, selection: &ScopeSelection) -> bool {
    if selection.kind == "workspace" {
        return true;
    }
    let path = key.split("::").next().unwrap_or(key);
    if selection.kind == "crate" {
        return selection.package_root.as_ref().is_some_and(|root| {
            let root = normalize(root);
            path == root || path.starts_with(&format!("{root}/"))
        });
    }
    selection.module_paths.iter().any(|module| {
        let module = normalize(module);
        path == module || path.starts_with(&format!("{module}/"))
    })
}

fn is_product_key(key: &str, excluded_packages: &[String]) -> bool {
    let normalized = key.replace('\\', "/");
    if normalized.contains("/tests/")
        || normalized.contains("/benches/")
        || normalized.contains("::tests::")
        || normalized.contains("::test::")
    {
        return false;
    }
    !excluded_packages.iter().any(|root| {
        normalized == *root
            || normalized.starts_with(&format!("{root}/"))
            || normalized.starts_with(&format!("{root}::"))
    })
}

fn scope_loc(
    profile: AssessmentProfile,
    selection: &ScopeSelection,
    ctx: &Ctx,
    metadata: &Metadata,
) -> Result<(u64, u64)> {
    let excluded = excluded_package_patterns(ctx);
    let selected_package = match selection.kind {
        "crate" => Some(selection.name.as_str()),
        "module" => selection.name.split_once("::").map(|(package, _)| package),
        _ => None,
    };
    let mut package_files: BTreeMap<String, Vec<PathBuf>> = BTreeMap::new();
    for package in metadata.workspace_packages() {
        let name = package.name.to_string();
        let explicitly_selected = selected_package == Some(name.as_str());
        if profile == AssessmentProfile::Product
            && !explicitly_selected
            && excluded.iter().any(|pattern| pattern.matches(&name))
        {
            continue;
        }
        let root = package_root(package)?;
        let scan_root = if profile == AssessmentProfile::Product {
            root.join("src")
        } else {
            root
        };
        let files = walk_rs_files(&scan_root)?
            .into_iter()
            .filter(|path| {
                !path.components().any(|component| {
                    let name = component.as_os_str();
                    name == "target" || name == ".git"
                }) && (profile == AssessmentProfile::Complete || !is_test_file(path))
            })
            .collect();
        package_files.insert(name, files);
    }
    let workspace_loc = loc_for_files(package_files.values().flatten())?;
    let scope_files = package_files
        .iter()
        .flat_map(|(name, files)| {
            files
                .iter()
                .filter(move |path| file_in_scope(name, path, selection, &ctx.root))
        })
        .collect::<Vec<_>>();
    let loc = if selection.kind == "workspace" {
        workspace_loc
    } else {
        loc_for_files(scope_files)?
    };
    Ok((loc, workspace_loc))
}

fn file_in_scope(name: &str, path: &Path, selection: &ScopeSelection, root: &Path) -> bool {
    if selection.kind == "workspace" {
        return true;
    }
    if selection.kind == "crate" {
        return selection.name == name;
    }
    let relative = path.strip_prefix(root).unwrap_or(path);
    selection
        .module_paths
        .iter()
        .any(|module| relative == module || relative.starts_with(module))
}

fn loc_for_files<'a>(files: impl IntoIterator<Item = &'a PathBuf>) -> Result<u64> {
    let mut total = 0u64;
    for file in files {
        total += fs::read_to_string(file)
            .with_context(|| format!("read Rust source for LOC: {}", file.display()))?
            .lines()
            .count() as u64;
    }
    Ok(total)
}

fn is_test_file(path: &Path) -> bool {
    path.components().any(|component| {
        matches!(
            component.as_os_str().to_str(),
            Some("tests" | "benches" | "examples")
        )
    }) || matches!(
        path.file_name().and_then(|name| name.to_str()),
        Some("test.rs" | "tests.rs" | "bench.rs" | "benches.rs")
    )
}

fn scaled_threshold(loc: u64, workspace_loc: u64, kind: &str) -> u64 {
    const WORKSPACE_DEBT_THRESHOLD: u64 = 100;

    if kind == "workspace" || workspace_loc == 0 {
        return WORKSPACE_DEBT_THRESHOLD;
    }
    WORKSPACE_DEBT_THRESHOLD
        .saturating_mul(loc)
        .div_ceil(workspace_loc)
        .max(1)
}

const fn verdict(
    debt_units: u64,
    debt_threshold: u64,
    debt_regressed: bool,
    hard_invariant: bool,
    corroborated: bool,
    diagnostic_findings: usize,
    evidence_gaps: usize,
) -> Verdict {
    if hard_invariant || corroborated || debt_regressed || debt_units >= debt_threshold {
        Verdict::Refactor
    } else if diagnostic_findings > 0 {
        Verdict::Investigate
    } else if debt_units > 0 {
        Verdict::StableWithDebt
    } else if evidence_gaps > 0 {
        Verdict::EvidenceGap
    } else {
        Verdict::Healthy
    }
}

fn compare_baseline(path: &Path, debt_units: u64, findings: usize) -> Result<BaselineComparison> {
    let assessment_path = if path.is_dir() {
        path.join("assessment.json")
    } else {
        path.to_path_buf()
    };
    let text = fs::read_to_string(&assessment_path)
        .with_context(|| format!("read assessment baseline: {}", assessment_path.display()))?;
    let value: serde_json::Value = serde_json::from_str(&text)
        .with_context(|| format!("parse assessment baseline: {}", assessment_path.display()))?;
    let prior_debt = value["summary"]["debt_units"]
        .as_u64()
        .context("assessment baseline is missing summary.debt_units")?;
    let prior_findings = value["summary"]["findings"]
        .as_u64()
        .context("assessment baseline is missing summary.findings")?;
    let debt_delta = debt_units as i64 - prior_debt as i64;
    let finding_delta = findings as i64 - prior_findings as i64;
    Ok(BaselineComparison {
        source: assessment_path.display().to_string(),
        debt_delta,
        finding_delta,
        state: if debt_delta > 0 {
            "regressed"
        } else if debt_delta < 0 {
            "improved"
        } else {
            "unchanged"
        }
        .to_owned(),
    })
}

fn tool_coverage(
    args: &AssessArgs,
    ctx: &Ctx,
    stages: &[StageEvidence],
    adapted: &[CoverageEvidence],
) -> Vec<ToolCoverage> {
    let mut coverage = base_coverage(ctx);
    let expectations = orchestrator::tool_expectations(ctx);
    append_expected_coverage(&mut coverage, args, &expectations);
    apply_tool_policy(
        &mut coverage,
        &ctx.config.quality.assessment.not_applicable_tools,
    );
    apply_stage_coverage(&mut coverage, stages);
    apply_adapter_coverage(&mut coverage, adapted);
    coverage.sort_by(|left, right| left.tool.cmp(&right.tool));
    coverage
}

fn base_coverage(ctx: &Ctx) -> Vec<ToolCoverage> {
    let mut coverage = Vec::new();
    for namespace in ["arch", "style", "idioms"] {
        let artifact = ctx
            .root
            .join(".config")
            .join(namespace)
            .join("baseline.toml");
        coverage.push(tool(
            &format!("{namespace}-lint"),
            if artifact.is_file() {
                CoverageStatus::Reused
            } else {
                CoverageStatus::EvidenceGap
            },
            None,
            "ratcheted lint baseline is counted as technical debt",
            existing(&ctx.root, &[artifact]),
        ));
    }
    coverage.push(tool(
        "cargo-metadata",
        CoverageStatus::Executed,
        None,
        "workspace topology and package ownership resolved by the assessment",
        Vec::new(),
    ));
    coverage
}

fn append_expected_coverage(
    coverage: &mut Vec<ToolCoverage>,
    args: &AssessArgs,
    expectations: &[ToolExpectation],
) {
    for expectation in expectations {
        let (status, note) = expectation_initial_state(expectation, args);
        let owner = expectation.owner.as_deref();
        for tool_name in std::iter::once(expectation.tool.as_str())
            .chain(expectation.aliases.iter().map(String::as_str))
        {
            insert_missing_coverage(coverage, tool(tool_name, status, owner, note, Vec::new()));
        }
    }
}

fn expectation_initial_state<'a>(
    expectation: &'a ToolExpectation,
    args: &AssessArgs,
) -> (CoverageStatus, &'a str) {
    if !expectation.profile.applies(args.profile) {
        let note = expectation
            .product_exclusion_note
            .as_deref()
            .unwrap_or("excluded by the product profile");
        return (CoverageStatus::NotApplicable, note);
    }
    if !expectation.depth.applies(args.depth) {
        return (CoverageStatus::NotApplicable, "deep profile only");
    }
    let note = match expectation.depth {
        DepthScope::All => "the current assessment has not produced this standard-stage evidence",
        DepthScope::DeepOnly => "deep evidence must be executed or supplied",
    };
    (CoverageStatus::EvidenceGap, note)
}

fn insert_missing_coverage(coverage: &mut Vec<ToolCoverage>, entry: ToolCoverage) {
    if !coverage.iter().any(|existing| existing.tool == entry.tool) {
        coverage.push(entry);
    }
}

fn apply_tool_policy(
    coverage: &mut Vec<ToolCoverage>,
    policies: &[QualityAssessmentToolPolicyConfig],
) {
    for policy in policies {
        upsert_coverage(
            coverage,
            tool(
                &policy.tool,
                CoverageStatus::NotApplicable,
                Some("project-policy"),
                &policy.reason,
                Vec::new(),
            ),
        );
    }
}

fn apply_stage_coverage(coverage: &mut Vec<ToolCoverage>, stages: &[StageEvidence]) {
    for stage in stages {
        for owned_tool in &stage.tools {
            let status = match stage.status {
                StageStatus::Clean | StageStatus::Findings => CoverageStatus::Executed,
                StageStatus::Broken => CoverageStatus::EvidenceGap,
            };
            let evidence = std::iter::once(stage.log.clone())
                .chain(stage.evidence_artifacts.iter().cloned())
                .collect();
            upsert_coverage(
                coverage,
                tool(owned_tool, status, Some(&stage.name), &stage.note, evidence),
            );
        }
    }
}

fn apply_adapter_coverage(coverage: &mut Vec<ToolCoverage>, adapted: &[CoverageEvidence]) {
    for evidence in adapted {
        upsert_coverage(
            coverage,
            tool(
                &evidence.tool,
                evidence.status,
                Some(&evidence.owner),
                &evidence.note,
                evidence.artifacts.clone(),
            ),
        );
    }
}

fn upsert_coverage(coverage: &mut Vec<ToolCoverage>, replacement: ToolCoverage) {
    if let Some(existing) = coverage
        .iter_mut()
        .find(|entry| entry.tool == replacement.tool)
    {
        *existing = replacement;
    } else {
        coverage.push(replacement);
    }
}

fn has_corroborated_location(findings: &[Finding]) -> bool {
    let mut seen: BTreeMap<String, BTreeSet<&str>> = BTreeMap::new();
    for finding in findings {
        for location in &finding.locations {
            let path = canonical_location(location);
            if !path.is_empty() {
                seen.entry(path).or_default().insert(&finding.tool);
            }
        }
    }
    seen.values().any(|tools| tools.len() >= 2)
}

fn canonical_location(location: &str) -> String {
    let symbolic = location.split("::").next().unwrap_or(location);
    let mut parts = symbolic.split(':');
    parts.next().unwrap_or("").to_owned()
}

fn stage_findings(stages: &[StageEvidence], scope: &str) -> Vec<Finding> {
    stages
        .iter()
        .filter(|stage| stage.status != StageStatus::Clean)
        .map(|stage| Finding {
            id: format!("stage:{}", stage.name),
            tool: stage.tools.join(","),
            scope: scope.to_owned(),
            category: if stage.status == StageStatus::Broken {
                "evidence-gap"
            } else if stage.hard_invariant {
                "hard-invariant"
            } else {
                "tool-finding"
            }
            .to_owned(),
            severity: if stage.status == StageStatus::Broken {
                "error"
            } else {
                "warning"
            }
            .to_owned(),
            confidence: 1.0,
            debt_units: 0,
            locations: Vec::new(),
            evidence_artifacts: std::iter::once(stage.log.clone())
                .chain(stage.evidence_artifacts.iter().cloned())
                .collect(),
            baseline_state: "unbaselined".to_owned(),
            recommended_action: if stage.status == StageStatus::Broken {
                format!(
                    "Restore the `{}` analysis stage before making a health claim.",
                    stage.name
                )
            } else if stage.hard_invariant {
                format!(
                    "Restore the `{}` invariant before making a health claim.",
                    stage.name
                )
            } else {
                format!(
                    "Inspect the `{}` evidence and corroborate it before refactoring.",
                    stage.name
                )
            },
        })
        .collect()
}

fn tool(
    name: &str,
    status: CoverageStatus,
    owner: Option<&str>,
    note: &str,
    evidence_artifacts: Vec<String>,
) -> ToolCoverage {
    ToolCoverage {
        status,
        evidence_artifacts,
        tool: name.to_owned(),
        owner: owner.map(str::to_owned),
        note: note.to_owned(),
    }
}

fn existing<P: AsRef<Path>>(root: &Path, paths: &[P]) -> Vec<String> {
    paths
        .iter()
        .map(AsRef::as_ref)
        .filter(|path| path.exists())
        .map(|path| relative(root, path))
        .collect()
}

fn excluded_package_patterns(ctx: &Ctx) -> Vec<Pattern> {
    ctx.config
        .architecture
        .filters
        .exclude_crates
        .iter()
        .filter_map(|pattern| Pattern::new(pattern).ok())
        .collect()
}

fn excluded_package_roots(ctx: &Ctx) -> Result<Vec<String>> {
    let patterns = excluded_package_patterns(ctx);
    let mut roots = Vec::new();
    for package in ctx.metadata()?.workspace_packages() {
        if !patterns
            .iter()
            .any(|pattern| pattern.matches(package.name.as_str()))
        {
            continue;
        }
        let root = package_root(package)?;
        roots.push(relative(&ctx.root, &root));
    }
    roots.sort();
    Ok(roots)
}

pub(super) fn output_directory(
    root: &Path,
    revision: &str,
    profile: AssessmentProfile,
    depth: AssessmentDepth,
) -> PathBuf {
    root.join("target/quality-assessment")
        .join(revision)
        .join(format!("{profile}-{depth}"))
}

fn normalize(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

#[cfg(test)]
mod tests {
    use tempfile::tempdir;

    use super::*;

    fn test_workspace(config: &str) -> (tempfile::TempDir, Ctx) {
        let temp = tempdir().expect("tempdir");
        let root = temp.path();
        fs::write(
            root.join("Cargo.toml"),
            "[workspace]\nmembers = [\"demo\"]\nresolver = \"3\"\n",
        )
        .expect("workspace manifest");
        fs::create_dir_all(root.join("demo/src")).expect("source directory");
        fs::write(
            root.join("demo/Cargo.toml"),
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        )
        .expect("package manifest");
        fs::write(root.join("demo/src/lib.rs"), "pub struct Demo;\n").expect("source");
        fs::create_dir_all(root.join(".config")).expect("config directory");
        fs::write(root.join(".config/xtask.toml"), config).expect("xtask config");
        let ctx = Ctx::load_from_manifest(&root.join("Cargo.toml")).expect("context");
        (temp, ctx)
    }

    const fn assess_args(depth: AssessmentDepth, profile: AssessmentProfile) -> AssessArgs {
        AssessArgs {
            depth,
            profile,
            baseline: None,
            krate: None,
            module: None,
            reuse_existing: true,
        }
    }

    fn coverage_status(coverage: &[ToolCoverage], tool_name: &str) -> CoverageStatus {
        coverage
            .iter()
            .find(|entry| entry.tool == tool_name)
            .unwrap_or_else(|| panic!("missing coverage entry for `{tool_name}`"))
            .status
    }

    #[test]
    fn scope_threshold_is_proportional_and_never_zero() {
        assert_eq!(scaled_threshold(50, 1_000, "crate"), 5);
        assert_eq!(scaled_threshold(1, 100_000, "module"), 1);
        assert_eq!(scaled_threshold(50, 1_000, "workspace"), 100);
    }

    #[test]
    fn coverage_matrix_covers_standard_and_deep_across_product_and_complete() {
        let (_temp, ctx) = test_workspace(
            r#"
[[quality.assessment.deep_stages]]
name = "coverage-risk"
command = ["just", "quality", "coverage-risk"]
tools = ["cargo-llvm-cov", "cargo-crap"]

[[quality.assessment.deep_stages]]
name = "selenium-firefox"
command = ["just", "test", "run", "--lane=selenium-firefox"]
tools = ["selenium-tests"]
complete_only = true
"#,
        );

        let standard_product = tool_coverage(
            &assess_args(AssessmentDepth::Standard, AssessmentProfile::Product),
            &ctx,
            &[],
            &[],
        );
        assert_eq!(
            coverage_status(&standard_product, "clippy"),
            CoverageStatus::EvidenceGap
        );
        assert_eq!(
            coverage_status(&standard_product, "cargo-deny"),
            CoverageStatus::NotApplicable
        );
        assert_eq!(
            coverage_status(&standard_product, "cargo-crap"),
            CoverageStatus::NotApplicable
        );
        assert_eq!(
            coverage_status(&standard_product, "cargo-shear"),
            CoverageStatus::NotApplicable
        );
        assert_eq!(
            coverage_status(&standard_product, "selenium-tests"),
            CoverageStatus::NotApplicable
        );
        assert_eq!(
            coverage_status(&standard_product, "integration-test-surfaces"),
            CoverageStatus::NotApplicable
        );
        assert_eq!(
            coverage_status(&standard_product, "tooling-surfaces"),
            CoverageStatus::NotApplicable
        );

        let standard_complete = tool_coverage(
            &assess_args(AssessmentDepth::Standard, AssessmentProfile::Complete),
            &ctx,
            &[],
            &[],
        );
        assert_eq!(
            coverage_status(&standard_complete, "clippy"),
            CoverageStatus::EvidenceGap
        );
        assert_eq!(
            coverage_status(&standard_complete, "cargo-deny"),
            CoverageStatus::NotApplicable
        );
        assert_eq!(
            coverage_status(&standard_complete, "selenium-tests"),
            CoverageStatus::NotApplicable
        );
        assert_eq!(
            coverage_status(&standard_complete, "integration-test-surfaces"),
            CoverageStatus::EvidenceGap
        );
        assert_eq!(
            coverage_status(&standard_complete, "tooling-surfaces"),
            CoverageStatus::EvidenceGap
        );

        let deep_product = tool_coverage(
            &assess_args(AssessmentDepth::Deep, AssessmentProfile::Product),
            &ctx,
            &[],
            &[],
        );
        assert_eq!(
            coverage_status(&deep_product, "cargo-deny"),
            CoverageStatus::EvidenceGap
        );
        assert_eq!(
            coverage_status(&deep_product, "cargo-crap"),
            CoverageStatus::EvidenceGap
        );
        assert_eq!(
            coverage_status(&deep_product, "cargo-shear"),
            CoverageStatus::EvidenceGap
        );
        assert_eq!(
            coverage_status(&deep_product, "selenium-tests"),
            CoverageStatus::NotApplicable
        );
        assert_eq!(
            coverage_status(&deep_product, "integration-test-surfaces"),
            CoverageStatus::NotApplicable
        );

        let deep_complete = tool_coverage(
            &assess_args(AssessmentDepth::Deep, AssessmentProfile::Complete),
            &ctx,
            &[],
            &[],
        );
        assert_eq!(
            coverage_status(&deep_complete, "cargo-deny"),
            CoverageStatus::EvidenceGap
        );
        assert_eq!(
            coverage_status(&deep_complete, "cargo-crap"),
            CoverageStatus::EvidenceGap
        );
        assert_eq!(
            coverage_status(&deep_complete, "cargo-shear"),
            CoverageStatus::EvidenceGap
        );
        assert_eq!(
            coverage_status(&deep_complete, "selenium-tests"),
            CoverageStatus::EvidenceGap
        );
        assert_eq!(
            coverage_status(&deep_complete, "integration-test-surfaces"),
            CoverageStatus::EvidenceGap
        );
    }

    #[test]
    fn unavailable_platform_deep_stage_remains_evidence_gap() {
        let (_temp, ctx) = test_workspace(
            r#"
[[quality.assessment.deep_stages]]
name = "apple-build"
command = ["just", "platform", "apple", "single"]
tools = ["apple-build"]
platforms = ["unavailable-os"]
"#,
        );

        let deep = tool_coverage(
            &assess_args(AssessmentDepth::Deep, AssessmentProfile::Product),
            &ctx,
            &[],
            &[],
        );
        assert_eq!(
            coverage_status(&deep, "apple-build"),
            CoverageStatus::EvidenceGap
        );
        let gaps = coverage_gap_findings(&deep, "workspace", &[]);
        assert!(gaps.iter().any(|finding| finding.tool == "apple-build"));

        let standard = tool_coverage(
            &assess_args(AssessmentDepth::Standard, AssessmentProfile::Product),
            &ctx,
            &[],
            &[],
        );
        assert_eq!(
            coverage_status(&standard, "apple-build"),
            CoverageStatus::NotApplicable
        );
    }

    #[test]
    fn project_policy_marks_deep_tool_not_applicable() {
        let (_temp, ctx) = test_workspace(
            r#"
[[quality.assessment.not_applicable_tools]]
tool = "cargo-mutants"
reason = "not actionable for this workspace"
"#,
        );

        let coverage = tool_coverage(
            &assess_args(AssessmentDepth::Deep, AssessmentProfile::Complete),
            &ctx,
            &[],
            &[],
        );

        let entry = coverage
            .iter()
            .find(|entry| entry.tool == "cargo-mutants")
            .expect("cargo-mutants coverage");
        assert_eq!(entry.status, CoverageStatus::NotApplicable);
        assert_eq!(entry.owner.as_deref(), Some("project-policy"));
        assert_eq!(entry.note, "not actionable for this workspace");
    }

    #[test]
    fn fresh_static_overview_reports_confirmed_crate_contours_without_gaps() {
        let (temp, ctx) = test_workspace(
            r#"[architecture.filters]
exclude_crates = ["z*", "a*"]
exclude_modules = ["*::z", "*::a"]
"#,
        );
        let root = temp.path();
        let source = capture_source(&ctx).expect("source");
        let directory = root.join("target/architecture").join(source.directory());
        fs::create_dir_all(&directory).expect("architecture directory");
        let manifest = directory.join("manifest.json");
        let overview = serde_json::json!({
            "schema_version": 5, "status": "static-only", "view": "overview",
            "source_identity": &source,
            "filters": {"exclude_crates": ["a*", "z*"], "exclude_modules": ["*::a", "*::z"]}
        });
        fs::write(&manifest, overview.to_string()).expect("manifest");
        let mut metrics = serde_json::json!({
            "architecture_complexity_index": 95,
            "contours": {"crates/demo/module": {"architecture_complexity_index": 99}}
        });
        const CRATE_COUNT: usize = 11;
        for index in 1..=CRATE_COUNT {
            metrics["contours"][format!("crates/example-{index}")] = serde_json::json!({
                "architecture_complexity_index": index,
                "confirmed": {
                    "cyclic_nodes": 3, "multi_owner_resources": 4,
                    "normalized_propagation": 0.1, "propagation_cost": 0.25
                },
                "including_candidates": {"cyclic_nodes": 8}
            });
        }
        fs::write(directory.join("metrics.json"), metrics.to_string()).expect("metrics");
        let stage = StageEvidence {
            name: "architecture".to_owned(),
            status: StageStatus::Clean,
            evidence_artifacts: vec![relative(root, &manifest)],
            tools: vec!["architecture".to_owned()],
            command: Vec::new(),
            exit_code: Some(0),
            log: String::new(),
            note: String::new(),
            hard_invariant: false,
        };
        let mut args = assess_args(AssessmentDepth::Standard, AssessmentProfile::Product);
        args.reuse_existing = false;
        let assessment = collect(&args, &ctx, &source, &[stage]).expect("assessment");
        assert_eq!(assessment.status, AnalysisStatus::Complete);
        assert_eq!(
            coverage_status(&assessment.tool_coverage, "architecture"),
            CoverageStatus::Executed
        );
        for alias in ["cargo-depgraph", "cargo-modules-structure"] {
            assert_eq!(
                coverage_status(&assessment.tool_coverage, alias),
                CoverageStatus::CoveredBy,
                "{alias}"
            );
        }
        super::super::artifact::write_payloads(&assessment, root, &ctx.config.quality.render)
            .expect("reports");
        let markdown = fs::read_to_string(assessment.output_directory.join("assessment.md"))
            .expect("markdown");
        let table = markdown
            .split_once("## Top Architecture Contours\n\n")
            .expect("contours")
            .1
            .split_once("\n\n")
            .expect("table")
            .0;
        let rows: Vec<_> = table
            .lines()
            .filter(|line| line.starts_with("| example-"))
            .collect();
        assert_eq!(rows.len(), 10);
        assert!(!table.contains("module"));
        assert_eq!(rows[0], "| example-11 | 11.0000 | 3 | 4 | 0.25 |");
        assert_eq!(rows[9], "| example-2 | 2.0000 | 3 | 4 | 0.25 |");
    }

    #[test]
    fn reused_compatible_evidence_upgrades_gap_to_reused_and_covered_by() {
        let (temp, ctx) = test_workspace("");
        let root = temp.path();
        fs::create_dir_all(root.join(".config/arch")).expect("arch baseline dir");
        fs::write(
            root.join(".config/arch/baseline.toml"),
            "schema_version = 1\n",
        )
        .expect("arch baseline");
        let source = capture_source(&ctx).expect("capture source");
        let arch_dir = root.join("target/architecture").join(source.directory());
        let sim_dir = root.join("target/similarity").join(source.directory());
        fs::create_dir_all(&arch_dir).expect("architecture dir");
        fs::create_dir_all(&sim_dir).expect("similarity dir");
        fs::write(
            arch_dir.join("manifest.json"),
            serde_json::to_vec(&serde_json::json!({
                "schema_version": 5,
                "status": "complete",
                "view": "overview",
                "source_identity": &source,
                "package": null,
                "module": null,
                "filters": { "exclude_crates": [], "exclude_modules": [] }
            }))
            .expect("architecture manifest JSON"),
        )
        .expect("architecture manifest");
        fs::write(arch_dir.join("metrics.json"), r#"{"scope":{"crates":[]}}"#).expect("metrics");
        fs::write(
            sim_dir.join("manifest.json"),
            serde_json::to_vec(&serde_json::json!({
                "schema_version": 3,
                "status": "clean",
                "source_identity": &source,
                "profile": "strict",
                "include_default_excluded": true,
                "roots": ["demo"]
            }))
            .expect("similarity manifest JSON"),
        )
        .expect("similarity manifest");
        fs::write(sim_dir.join("report.json"), r#"{"candidates":[]}"#).expect("report");

        let args = assess_args(AssessmentDepth::Standard, AssessmentProfile::Complete);
        let assessment = collect(&args, &ctx, &source, &[]).expect("collect reused");

        assert_eq!(
            coverage_status(&assessment.tool_coverage, "arch-lint"),
            CoverageStatus::Reused
        );
        assert_eq!(
            coverage_status(&assessment.tool_coverage, "architecture"),
            CoverageStatus::Reused
        );
        assert_eq!(
            coverage_status(&assessment.tool_coverage, "similarity-native"),
            CoverageStatus::Reused
        );
        assert_eq!(
            coverage_status(&assessment.tool_coverage, "similarity-rs"),
            CoverageStatus::Reused
        );
        assert_eq!(
            coverage_status(&assessment.tool_coverage, "cargo-depgraph"),
            CoverageStatus::CoveredBy
        );
        assert_eq!(
            coverage_status(&assessment.tool_coverage, "cargo-modules-structure"),
            CoverageStatus::CoveredBy
        );
        assert_eq!(
            coverage_status(&assessment.tool_coverage, "integration-test-surfaces"),
            CoverageStatus::CoveredBy
        );
        assert_eq!(
            coverage_status(&assessment.tool_coverage, "tooling-surfaces"),
            CoverageStatus::CoveredBy
        );
    }

    #[test]
    fn failing_hard_stage_is_a_hard_invariant() {
        let stage = StageEvidence {
            exit_code: Some(1),
            status: StageStatus::Findings,
            log: "target/logs/clippy.log".to_owned(),
            name: "clippy".to_owned(),
            note: "stage exited with findings".to_owned(),
            command: vec!["cargo".to_owned(), "clippy".to_owned()],
            evidence_artifacts: Vec::new(),
            tools: vec!["clippy".to_owned()],
            hard_invariant: true,
        };

        let findings = stage_findings(&[stage], "workspace");

        assert_eq!(findings[0].category, "hard-invariant");
    }
}
