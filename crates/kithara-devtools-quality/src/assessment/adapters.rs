use std::{collections::BTreeSet, fs, path::Path};

use anyhow::{Context, Result};
use kithara_devtools_context::{Ctx, io::relative_display_path as relative};
use kithara_devtools_ratchet::source_identity::SourceStamp;

use super::{
    AssessArgs, AssessmentDepth, AssessmentProfile,
    model::{CoverageStatus, Finding, Signal, StageEvidence, StageStatus},
};

#[derive(Default)]
pub(super) struct AdapterOutput {
    pub(super) coverage: Vec<CoverageEvidence>,
    pub(super) findings: Vec<Finding>,
    pub(super) signals: Vec<Signal>,
}

pub(super) struct CoverageEvidence {
    pub(super) status: CoverageStatus,
    pub(super) note: String,
    pub(super) owner: String,
    pub(super) tool: String,
    pub(super) artifacts: Vec<String>,
}

pub(super) fn collect(
    ctx: &Ctx,
    source: &SourceStamp,
    scope: &str,
    args: &AssessArgs,
    stages: &[StageEvidence],
) -> Result<AdapterOutput> {
    let root = &ctx.root;
    let mut output = AdapterOutput::default();
    let revision = source.directory();
    let architecture_directory = root.join("target/architecture").join(revision);
    let similarity_directory = root.join("target/similarity").join(revision);
    let input = EvalInput {
        args,
        ctx,
        source,
        stages,
    };
    let architecture_decision =
        architecture_coverage(input, &architecture_directory, &mut output.coverage)?;
    let similarity_decision =
        similarity_coverage(input, &similarity_directory, &mut output.coverage)?;
    if architecture_decision.compatible {
        architecture(
            root,
            scope,
            &architecture_directory.join("metrics.json"),
            &mut output,
        )?;
    }
    if similarity_decision.compatible {
        similarity(
            root,
            scope,
            &similarity_directory.join("report.json"),
            &mut output,
        )?;
    }
    let health = root.join(&ctx.config.health.report_path);
    let current_health = stages.iter().any(|stage| {
        stage.name == "health"
            && stage
                .evidence_artifacts
                .iter()
                .any(|artifact| artifact == &ctx.config.health.report_path)
    });
    if current_health {
        output.findings.extend(health_findings(&health, scope)?);
        output.coverage.extend(health_coverage(root, &health)?);
    }
    if let Some(revision) = source.git_head() {
        quality_lab(
            root,
            &root.join("target/quality-lab").join(revision),
            scope,
            source,
            stages,
            &mut output,
        )?;
    }
    Ok(output)
}

#[derive(Clone, Copy)]
struct EvalInput<'a> {
    args: &'a AssessArgs,
    ctx: &'a Ctx,
    source: &'a SourceStamp,
    stages: &'a [StageEvidence],
}

#[derive(Clone, Copy)]
struct ManifestSpec<'a> {
    directory: &'a Path,
    stage_name: &'a str,
    validator: fn(&Ctx, &SourceStamp, &AssessArgs, &Path) -> Result<bool>,
}

struct ArtifactDecision {
    alias_status: CoverageStatus,
    status: CoverageStatus,
    note: String,
    artifacts: Vec<String>,
    compatible: bool,
}

fn evaluate_manifest(input: EvalInput<'_>, spec: ManifestSpec<'_>) -> Result<ArtifactDecision> {
    let manifest = spec.directory.join("manifest.json");
    let compatible = (spec.validator)(input.ctx, input.source, input.args, &manifest)?;
    let current = !input.args.reuse_existing
        && current_artifact(input.stages, spec.stage_name, &input.ctx.root, &manifest);
    let artifacts = existing_artifact(&input.ctx.root, &manifest);
    let status = if current && compatible {
        CoverageStatus::Executed
    } else if compatible {
        CoverageStatus::Reused
    } else {
        CoverageStatus::EvidenceGap
    };
    let alias_status = if compatible {
        CoverageStatus::CoveredBy
    } else {
        CoverageStatus::EvidenceGap
    };
    let note = compatibility_note(compatible, spec.stage_name);
    Ok(ArtifactDecision {
        alias_status,
        status,
        note,
        artifacts,
        compatible,
    })
}

fn architecture_coverage(
    input: EvalInput<'_>,
    directory: &Path,
    coverage: &mut Vec<CoverageEvidence>,
) -> Result<ArtifactDecision> {
    let decision = evaluate_manifest(
        input,
        ManifestSpec {
            directory,
            stage_name: "architecture",
            validator: architecture_manifest_compatible,
        },
    )?;
    push_coverage(
        coverage,
        "architecture",
        decision.status,
        CoverageNote {
            artifacts: &decision.artifacts,
            note: &decision.note,
            owner: "architecture",
        },
    );
    push_coverage_tools(
        coverage,
        &["cargo-depgraph", "cargo-modules-structure"],
        decision.alias_status,
        CoverageNote {
            artifacts: &decision.artifacts,
            note: "the architecture graph owns the equivalent topology evidence",
            owner: "architecture",
        },
    );
    if input.args.profile == AssessmentProfile::Complete {
        push_coverage_tools(
            coverage,
            &["integration-test-surfaces", "tooling-surfaces"],
            decision.alias_status,
            CoverageNote {
                artifacts: &decision.artifacts,
                note: "complete architecture evidence includes normally excluded source surfaces",
                owner: "architecture",
            },
        );
    }
    Ok(decision)
}

fn similarity_coverage(
    input: EvalInput<'_>,
    directory: &Path,
    coverage: &mut Vec<CoverageEvidence>,
) -> Result<ArtifactDecision> {
    let decision = evaluate_manifest(
        input,
        ManifestSpec {
            directory,
            stage_name: "similarity",
            validator: similarity_manifest_compatible,
        },
    )?;
    push_coverage_tools(
        coverage,
        &["similarity-native", "similarity-rs"],
        decision.status,
        CoverageNote {
            artifacts: &decision.artifacts,
            note: &decision.note,
            owner: "similarity",
        },
    );
    Ok(decision)
}

pub(super) fn current_artifact(
    stages: &[StageEvidence],
    stage_name: &str,
    root: &Path,
    path: &Path,
) -> bool {
    let expected = relative(root, path);
    stages.iter().any(|stage| {
        stage.name == stage_name
            && stage.status != StageStatus::Broken
            && stage
                .evidence_artifacts
                .iter()
                .any(|artifact| artifact == &expected)
    })
}

fn manifest_matches_source(manifest: &serde_json::Value, source: &SourceStamp) -> bool {
    if manifest["status"].as_str() == Some("incomplete") || !manifest["source_drift"].is_null() {
        return false;
    }
    let Some(value) = manifest.get("source_identity") else {
        return false;
    };
    serde_json::from_value::<SourceStamp>(value.clone())
        .is_ok_and(|manifest_source| manifest_source.matches_source(source))
}

fn architecture_manifest_compatible(
    ctx: &Ctx,
    source: &SourceStamp,
    args: &AssessArgs,
    path: &Path,
) -> Result<bool> {
    let Some(manifest) = read_json(path)? else {
        return Ok(false);
    };
    if !manifest_matches_source(&manifest, source)
        || manifest["schema_version"].as_u64().unwrap_or(0) < 5
    {
        return Ok(false);
    }
    if manifest["view"] != "overview"
        || manifest
            .get("revision")
            .is_some_and(|revision| revision.as_str() != Some(source.directory()))
        || !path.with_file_name("metrics.json").is_file()
    {
        return Ok(false);
    }
    let status = manifest["status"].as_str();
    if args.depth == AssessmentDepth::Deep {
        if status != Some("complete") || !runtime_matches(ctx, &manifest) {
            return Ok(false);
        }
    } else if !matches!(
        status,
        Some("static-only" | "runtime-enriched" | "complete")
    ) {
        return Ok(false);
    }
    let (expected_package, expected_module) = selected_scope(args);
    if manifest["package"].as_str() != expected_package
        || manifest["module"].as_str() != expected_module
    {
        return Ok(false);
    }
    let filters = &ctx.config.architecture.filters;
    let include_all = super::orchestrator::include_default_excluded(args);
    let matches = |key: &str, configured: &[String]| {
        let expected = if include_all { &[] } else { configured };
        let expected: BTreeSet<_> = expected.iter().map(String::as_str).collect();
        manifest["filters"][key]
            .as_array()
            .and_then(|values| {
                values
                    .iter()
                    .map(serde_json::Value::as_str)
                    .collect::<Option<BTreeSet<_>>>()
            })
            .is_some_and(|actual| actual == expected)
    };
    Ok(matches("exclude_crates", &filters.exclude_crates)
        && matches("exclude_modules", &filters.exclude_modules))
}

fn runtime_matches(ctx: &Ctx, manifest: &serde_json::Value) -> bool {
    let scenarios = manifest["runtime"]["scenarios"].as_array();
    ctx.config
        .architecture
        .runtime
        .scenarios
        .iter()
        .all(|expected| {
            scenarios.is_some_and(|entries| {
                entries
                    .iter()
                    .any(|entry| entry["name"] == expected.name() && entry["state"] == "complete")
            })
        })
}

fn similarity_manifest_compatible(
    ctx: &Ctx,
    source: &SourceStamp,
    args: &AssessArgs,
    path: &Path,
) -> Result<bool> {
    let Some(manifest) = read_json(path)? else {
        return Ok(false);
    };
    let expected_profile = if args.profile == AssessmentProfile::Complete {
        "strict"
    } else {
        "advisory"
    };
    let expected_include = super::orchestrator::include_default_excluded(args);
    if !manifest_matches_source(&manifest, source)
        || manifest["schema_version"].as_u64().unwrap_or(0) < 2
        || manifest["profile"].as_str() != Some(expected_profile)
        || manifest["include_default_excluded"].as_bool() != Some(expected_include)
    {
        return Ok(false);
    }
    let expected_roots = super::orchestrator::similarity_roots(args, ctx)?;
    Ok(string_array(&manifest["roots"]) == expected_roots)
}

fn selected_scope(args: &AssessArgs) -> (Option<&str>, Option<&str>) {
    if let Some(module) = args.module.as_deref()
        && let Some((package, module)) = module.split_once("::")
    {
        return (Some(package), Some(module));
    }
    (args.krate.as_deref(), None)
}

fn string_array(value: &serde_json::Value) -> Vec<String> {
    value
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|value| value.as_str().map(str::to_owned))
        .collect()
}

fn compatibility_note(available: bool, owner: &str) -> String {
    if available {
        format!("compatible {owner} evidence matches this assessment scope and profile")
    } else {
        format!("no compatible {owner} evidence for this content, scope, and profile")
    }
}

fn existing_artifact(root: &Path, path: &Path) -> Vec<String> {
    path.is_file()
        .then(|| relative(root, path))
        .into_iter()
        .collect()
}

fn architecture(root: &Path, scope: &str, path: &Path, output: &mut AdapterOutput) -> Result<()> {
    let Some(value) = read_json(path)? else {
        return Ok(());
    };
    let artifact = relative(root, path);
    architecture_signals(scope, &value, &artifact, &mut output.signals);
    architecture_findings(scope, &value, &artifact, &mut output.findings);
    if let Some(contours) = value["contours"].as_object() {
        for (contour, metrics) in contours {
            architecture_signals(contour, metrics, &artifact, &mut output.signals);
            architecture_findings(contour, metrics, &artifact, &mut output.findings);
        }
    }
    Ok(())
}

fn architecture_signals(
    scope: &str,
    value: &serde_json::Value,
    artifact: &str,
    signals: &mut Vec<Signal>,
) {
    let confirmed = &value["confirmed"];
    for (name, unit) in [
        ("architecture_complexity_index", "score"),
        ("normalized_propagation", "ratio"),
        ("propagation_cost", "ratio"),
        ("cyclic_nodes", "nodes"),
        ("normalized_depth", "ratio"),
        ("external_coupling_ratio", "ratio"),
        ("shared_resource_ratio", "ratio"),
        ("multi_owner_resources", "resources"),
        ("cohesion", "ratio"),
    ] {
        let metric = if name == "architecture_complexity_index" {
            &value[name]
        } else {
            &confirmed[name]
        };
        if let Some(metric) = metric.as_f64().or_else(|| {
            metric
                .as_u64()
                .and_then(|value| u32::try_from(value).ok())
                .map(f64::from)
        }) {
            signals.push(Signal {
                id: format!("architecture:{scope}:{name}"),
                tool: "architecture".to_owned(),
                scope: scope.to_owned(),
                category: name.to_owned(),
                value: metric,
                unit: unit.to_owned(),
                state: "diagnostic".to_owned(),
                confidence: 1.0,
                evidence_artifacts: vec![artifact.to_owned()],
            });
        }
    }
}

fn architecture_findings(
    scope: &str,
    value: &serde_json::Value,
    artifact: &str,
    findings: &mut Vec<Finding>,
) {
    let confirmed = &value["confirmed"];
    let cyclic_nodes = confirmed["cyclic_nodes"].as_u64().unwrap_or(0);
    if cyclic_nodes > 0 {
        findings.push(Finding {
            id: format!("architecture:{scope}:cycles"),
            tool: "architecture".to_owned(),
            scope: scope.to_owned(),
            category: "architecture-cycle".to_owned(),
            severity: "warning".to_owned(),
            confidence: 1.0,
            debt_units: 0,
            locations: vec![scope.to_owned()],
            evidence_artifacts: vec![artifact.to_owned()],
            baseline_state: "unbaselined".to_owned(),
            recommended_action: format!(
                "Inspect {cyclic_nodes} nodes in cyclic contours and remove the narrowest back-edge."
            ),
        });
    }
    let multi_owner = confirmed["multi_owner_resources"].as_u64().unwrap_or(0);
    if multi_owner > 0 {
        findings.push(Finding {
            id: format!("architecture:{scope}:multi-owner"),
            tool: "architecture".to_owned(),
            scope: scope.to_owned(),
            category: "shared-ownership".to_owned(),
            severity: "warning".to_owned(),
            confidence: 1.0,
            debt_units: 0,
            locations: vec![scope.to_owned()],
            evidence_artifacts: vec![artifact.to_owned()],
            baseline_state: "unbaselined".to_owned(),
            recommended_action: format!(
                "Name one canonical owner for {multi_owner} resources with multiple visible owners."
            ),
        });
    }
}

fn similarity(root: &Path, scope: &str, path: &Path, output: &mut AdapterOutput) -> Result<()> {
    let Some(value) = read_json(path)? else {
        return Ok(());
    };
    let artifact = relative(root, path);
    let candidates = value["candidates"].as_array().cloned().unwrap_or_default();
    let candidate_count =
        u32::try_from(candidates.len()).context("similarity candidate count exceeds u32")?;
    output.signals.push(Signal {
        id: format!("similarity:{scope}:candidates"),
        tool: "similarity-native".to_owned(),
        scope: scope.to_owned(),
        category: "candidate-count".to_owned(),
        value: f64::from(candidate_count),
        unit: "candidates".to_owned(),
        state: if candidates.is_empty() {
            "clean"
        } else {
            "diagnostic"
        }
        .to_owned(),
        confidence: 1.0,
        evidence_artifacts: vec![artifact.clone()],
    });
    for candidate in candidates {
        let left = &candidate["left"];
        let right = &candidate["right"];
        let left_location = location(left);
        let right_location = location(right);
        let score = candidate["overall_similarity"].as_f64().unwrap_or(0.0);
        let recommendation = candidate["recommendation"].as_str().unwrap_or("inspect");
        output.findings.push(Finding {
            id: format!("similarity:{left_location}:{right_location}"),
            tool: "similarity-native".to_owned(),
            scope: scope.to_owned(),
            category: "similarity-candidate".to_owned(),
            severity: "advisory".to_owned(),
            confidence: score,
            debt_units: 0,
            locations: vec![left_location, right_location],
            evidence_artifacts: vec![artifact.clone()],
            baseline_state: "unbaselined".to_owned(),
            recommended_action: format!(
                "Review `{recommendation}` at {:.1}% similarity; prove substitutability before refactoring.",
                score * 100.0
            ),
        });
    }
    Ok(())
}

fn location(value: &serde_json::Value) -> String {
    let path = value["path"].as_str().unwrap_or("unknown");
    value["line"]
        .as_u64()
        .map_or_else(|| path.to_owned(), |line| format!("{path}:{line}"))
}

pub(super) fn health_findings(path: &Path, scope: &str) -> Result<Vec<Finding>> {
    let content = fs::read_to_string(path)
        .with_context(|| format!("read health report: {}", path.display()))?;
    let artifact = path.display().to_string();
    let mut findings = Vec::new();
    for (tool, status) in health_stages(&content) {
        if !matches!(status, "FAIL" | "WARN" | "SKIP") {
            continue;
        }
        let category = match status {
            "FAIL" => "hard-invariant",
            "SKIP" => "evidence-gap",
            _ => "advisory",
        };
        findings.push(Finding {
            id: format!("health:{tool}:{status}"),
            tool: tool.to_owned(),
            scope: scope.to_owned(),
            category: category.to_owned(),
            severity: if status == "FAIL" { "error" } else { "warning" }.to_owned(),
            confidence: 1.0,
            debt_units: 0,
            locations: Vec::new(),
            evidence_artifacts: vec![artifact.clone()],
            baseline_state: "unbaselined".to_owned(),
            recommended_action: match status {
                "FAIL" => format!("Restore the `{tool}` invariant before continuing."),
                "SKIP" => {
                    format!("Run `{tool}` in an environment where its evidence is available.")
                }
                _ => format!("Inspect the advisory `{tool}` output and seek corroboration."),
            },
        });
    }
    Ok(findings)
}

fn health_coverage(root: &Path, path: &Path) -> Result<Vec<CoverageEvidence>> {
    let content = fs::read_to_string(path)
        .with_context(|| format!("read health report: {}", path.display()))?;
    let artifact = relative(root, path);
    let mut coverage = Vec::new();
    for (stage, health_status) in health_stages(&content) {
        let status = if health_status == "SKIP" {
            CoverageStatus::EvidenceGap
        } else {
            CoverageStatus::Executed
        };
        for tool in health_stage_tools(stage) {
            coverage.push(CoverageEvidence {
                status,
                tool: (*tool).to_owned(),
                owner: format!("health:{stage}"),
                note: format!("health stage `{stage}` reported {health_status}"),
                artifacts: vec![artifact.clone()],
            });
        }
    }
    Ok(coverage)
}

fn health_stages(content: &str) -> Vec<(&str, &str)> {
    content
        .lines()
        .filter_map(|line| {
            if !line.starts_with('|') {
                return None;
            }
            let columns = line
                .trim_matches('|')
                .split('|')
                .map(str::trim)
                .collect::<Vec<_>>();
            (columns.len() >= 5 && columns[0].parse::<usize>().is_ok())
                .then(|| (columns[1], columns[2]))
        })
        .collect()
}

fn health_stage_tools(stage: &str) -> &'static [&'static str] {
    match stage {
        "format-check" => &["rustfmt", "cargo-sort", "taplo", "tidy-json"],
        "markdown-format-check" => &["md-formatter"],
        "clippy" => &["cargo-check", "clippy"],
        "ast-grep-advisory" => &["ast-grep"],
        "xtask-lint" => &["arch-lint", "style-lint", "idioms-lint"],
        "quality-report" => &["quality-report"],
        "typos" => &["typos"],
        "orphans" => &["cargo-modules-orphans"],
        "machete" => &["cargo-machete"],
        "deny" => &["cargo-deny"],
        "hack-feature-powerset" => &["cargo-hack"],
        "semver-checks" => &["cargo-semver-checks"],
        "geiger" => &["cargo-geiger"],
        "lockbud-deadlock" => &["lockbud"],
        "workspace-tests" => &["workspace-tests", "cargo-nextest"],
        "doc-tests" => &["doc-tests", "rustdoc"],
        _ => &[],
    }
}

fn quality_lab(
    root: &Path,
    directory: &Path,
    scope: &str,
    source: &SourceStamp,
    stages: &[StageEvidence],
    output: &mut AdapterOutput,
) -> Result<()> {
    for profile in ["manual", "scheduled", "coverage"] {
        let path = directory.join(format!("{profile}-summary.json"));
        let stage = if profile == "coverage" {
            "coverage-risk"
        } else {
            "quality-lab"
        };
        let current = current_artifact(stages, stage, root, &path);
        if !source.is_clean_git() && !current {
            continue;
        }
        let Some(value) = read_json(&path)? else {
            continue;
        };
        let artifact = relative(root, &path);
        let Some(tools) = value["tools"].as_array() else {
            continue;
        };
        for tool in tools {
            let name = tool["tool"].as_str().unwrap_or("quality-lab");
            let state = tool["status"].as_str().unwrap_or("tool_error");
            let status = if matches!(state, "clean" | "findings") {
                if current {
                    CoverageStatus::Executed
                } else {
                    CoverageStatus::Reused
                }
            } else {
                CoverageStatus::EvidenceGap
            };
            output.coverage.push(CoverageEvidence {
                status,
                tool: name.to_owned(),
                owner: format!("quality-lab-{profile}"),
                note: format!("Quality Lab status: {state}"),
                artifacts: vec![artifact.clone()],
            });
            if state != "clean" {
                output.findings.push(Finding {
                    id: format!("quality-lab:{profile}:{name}:{state}"),
                    tool: name.to_owned(),
                    scope: scope.to_owned(),
                    category: if matches!(state, "skipped" | "tool_error") {
                        "evidence-gap"
                    } else {
                        "quality-lab-finding"
                    }
                    .to_owned(),
                    severity: if state == "tool_error" {
                        "error"
                    } else {
                        "warning"
                    }
                    .to_owned(),
                    confidence: 1.0,
                    debt_units: 0,
                    locations: Vec::new(),
                    evidence_artifacts: vec![artifact.clone()],
                    baseline_state: "unbaselined".to_owned(),
                    recommended_action: if matches!(state, "skipped" | "tool_error") {
                        format!("Restore `{name}` evidence before making a deep health claim.")
                    } else {
                        format!("Inspect `{name}` findings and correlate them with another tool.")
                    },
                });
            }
        }
    }
    Ok(())
}

#[derive(Clone, Copy)]
struct CoverageNote<'a> {
    artifacts: &'a [String],
    note: &'a str,
    owner: &'a str,
}

fn push_coverage(
    coverage: &mut Vec<CoverageEvidence>,
    tool: &str,
    status: CoverageStatus,
    detail: CoverageNote<'_>,
) {
    coverage.push(CoverageEvidence {
        status,
        tool: tool.to_owned(),
        owner: detail.owner.to_owned(),
        note: detail.note.to_owned(),
        artifacts: detail.artifacts.to_vec(),
    });
}

fn push_coverage_tools(
    coverage: &mut Vec<CoverageEvidence>,
    tools: &[&str],
    status: CoverageStatus,
    detail: CoverageNote<'_>,
) {
    for tool in tools {
        push_coverage(coverage, tool, status, detail);
    }
}

fn read_json(path: &Path) -> Result<Option<serde_json::Value>> {
    if !path.is_file() {
        return Ok(None);
    }
    let text =
        fs::read_to_string(path).with_context(|| format!("read artifact: {}", path.display()))?;
    let value = serde_json::from_str(&text)
        .with_context(|| format!("parse artifact JSON: {}", path.display()))?;
    Ok(Some(value))
}

#[cfg(test)]
mod tests {
    use std::{process::Command, slice};

    use kithara_devtools_context::common::{project::ProjectConfig, scope::Scope};
    use kithara_devtools_ratchet::source_identity::{self, CaptureRequest};
    use tempfile::tempdir;

    use super::*;

    #[test]
    fn standard_overview_accepts_static_evidence_only_with_matching_filters() {
        let temp = tempdir().expect("tempdir");
        let path = temp.path().join("manifest.json");
        fs::write(temp.path().join("metrics.json"), "{}").expect("metrics");
        let mut config = ProjectConfig::default();
        config.architecture.filters.exclude_crates =
            vec!["z*".to_owned(), "a*".to_owned(), "z*".to_owned()];
        config.architecture.filters.exclude_modules = vec!["*::mock".to_owned()];
        let ctx = Ctx::new(temp.path().to_path_buf(), config);
        let scope = Scope::default();
        let source = source_identity::capture(&CaptureRequest::new(temp.path(), &scope, &[]))
            .expect("capture unversioned");
        let mut args = AssessArgs {
            depth: AssessmentDepth::Standard,
            profile: AssessmentProfile::Product,
            baseline: None,
            krate: None,
            module: None,
            reuse_existing: false,
        };
        let manifest = serde_json::json!({
            "schema_version": 5,
            "status": "static-only", "view": "overview",
            "source_identity": serde_json::to_value(&source).expect("serialize stamp"),
            "package": null,
            "module": null,
            "filters": {
                "exclude_crates": ["a*", "z*"],
                "exclude_modules": ["*::mock"]
            },
            "semantic": {
                "state": "timed_out",
                "diagnostics": ["rust-analyzer timed out during workspace loading"]
            }
        });
        fs::write(
            &path,
            serde_json::to_vec(&manifest).expect("serialize manifest"),
        )
        .expect("write manifest");

        assert!(
            architecture_manifest_compatible(&ctx, &source, &args, &path)
                .expect("schema 5 compatibility")
        );

        args.depth = AssessmentDepth::Deep;
        assert!(
            !architecture_manifest_compatible(&ctx, &source, &args, &path)
                .expect("static evidence at deep depth")
        );
        args.depth = AssessmentDepth::Standard;
        for patch in [
            serde_json::json!({"status": "incomplete"}),
            serde_json::json!({"view": "ownership"}),
            serde_json::json!({"revision": "stale"}),
            serde_json::json!({"schema_version": 4}),
            serde_json::json!({"filters": {"exclude_crates": ["a*", "z*"], "exclude_modules": []}}),
        ] {
            let mut invalid = manifest.clone();
            invalid
                .as_object_mut()
                .expect("manifest")
                .extend(patch.as_object().expect("patch").clone());
            fs::write(&path, invalid.to_string()).expect("write manifest");
            assert!(
                !architecture_manifest_compatible(&ctx, &source, &args, &path)
                    .expect("incompatible manifest"),
                "{patch}"
            );
        }
    }

    fn init_dirty_adapter_fixture() -> tempfile::TempDir {
        let temp = tempdir().expect("tempdir");
        let root = temp.path();
        fs::create_dir_all(root.join("crates/demo/src")).expect("demo dir");
        fs::write(root.join(".gitignore"), "/target/\n").expect("gitignore");
        fs::write(
            root.join("Cargo.toml"),
            "[workspace]\nmembers = [\"crates/demo\"]\nresolver = \"2\"\n",
        )
        .expect("workspace");
        fs::write(
            root.join("crates/demo/Cargo.toml"),
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        )
        .expect("demo toml");
        fs::write(
            root.join("crates/demo/src/lib.rs"),
            "pub fn v() -> u32 { 1 }\n",
        )
        .expect("demo lib");
        fs::write(
            root.join("Cargo.lock"),
            concat!(
                "# This file is automatically @generated by Cargo.\n",
                "# It is not intended for manual editing.\n",
                "version = 4\n",
                "\n",
                "[[package]]\n",
                "name = \"demo\"\n",
                "version = \"0.1.0\"\n",
            ),
        )
        .expect("demo lockfile");
        for args in [
            vec!["init", "-q"],
            vec!["config", "user.email", "q@example.com"],
            vec!["config", "user.name", "Q"],
            vec!["add", "-A"],
            vec!["commit", "-q", "-m", "init"],
        ] {
            assert!(
                Command::new("git")
                    .current_dir(root)
                    .env_remove("GIT_DIR")
                    .env_remove("GIT_WORK_TREE")
                    .env_remove("GIT_INDEX_FILE")
                    .args(["-c", "commit.gpgsign=false"])
                    .args(&args)
                    .status()
                    .expect("git")
                    .success()
            );
        }
        temp
    }

    #[test]
    fn child_evidence_requires_exact_source_identity_and_skips_quality_lab_when_dirty() {
        let temp = init_dirty_adapter_fixture();
        let root = temp.path();
        let ctx = Ctx::load_from_manifest(&root.join("Cargo.toml")).expect("load ctx");
        let scope = Scope::default();
        let excluded = vec!["target".to_owned()];

        fs::write(
            root.join("crates/demo/src/lib.rs"),
            "pub fn v() -> u32 { 2 }\n",
        )
        .expect("dirty one");
        let dirty_one = source_identity::capture(&CaptureRequest::new(root, &scope, &excluded))
            .expect("dirty one stamp");
        let head = dirty_one.git_head().expect("git head").to_owned();

        // Populate matching child evidence for dirty_one and clean quality-lab report under HEAD.
        let arch_dir = root.join("target/architecture").join(dirty_one.directory());
        let sim_dir = root.join("target/similarity").join(dirty_one.directory());
        let lab_dir = root.join("target/quality-lab").join(&head);
        fs::create_dir_all(&arch_dir).expect("arch dir");
        fs::create_dir_all(&sim_dir).expect("sim dir");
        fs::create_dir_all(&lab_dir).expect("lab dir");

        let arch_manifest = serde_json::json!({
            "schema_version": 5,
            "status": "complete", "view": "overview",
            "revision": dirty_one.directory(),
            "source_identity": &dirty_one,
            "package": null,
            "module": null,
            "filters": { "exclude_crates": [], "exclude_modules": [] },
        });
        fs::write(
            arch_dir.join("manifest.json"),
            serde_json::to_vec(&arch_manifest).expect("arch manifest"),
        )
        .expect("write arch manifest");
        fs::write(
            arch_dir.join("metrics.json"),
            serde_json::to_vec(&serde_json::json!({ "scope": { "crates": [] } }))
                .expect("arch metrics"),
        )
        .expect("write arch metrics");

        let sim_manifest = serde_json::json!({
            "schema_version": 3,
            "status": "clean",
            "revision": dirty_one.directory(),
            "source_identity": &dirty_one,
            "profile": "advisory",
            "include_default_excluded": false,
            "roots": ["crates/demo/src"],
        });
        fs::write(
            sim_dir.join("manifest.json"),
            serde_json::to_vec(&sim_manifest).expect("sim manifest"),
        )
        .expect("write sim manifest");
        fs::write(
            sim_dir.join("report.json"),
            serde_json::to_vec(&serde_json::json!({ "candidates": [] })).expect("sim report"),
        )
        .expect("write sim report");
        fs::write(
            lab_dir.join("coverage-summary.json"),
            serde_json::to_vec(&serde_json::json!({
                "tools": [{ "tool": "cargo-crap", "status": "findings" }]
            }))
            .expect("lab summary"),
        )
        .expect("write lab summary");

        let args = AssessArgs {
            depth: AssessmentDepth::Standard,
            profile: AssessmentProfile::Product,
            baseline: None,
            krate: None,
            module: None,
            reuse_existing: true,
        };
        let matched =
            collect(&ctx, &dirty_one, "workspace", &args, &[]).expect("collect dirty_one");
        let tool_state = |tool: &str| {
            matched
                .coverage
                .iter()
                .find(|entry| entry.tool == tool)
                .map(|entry| entry.status)
        };
        assert_eq!(tool_state("architecture"), Some(CoverageStatus::Reused));
        assert_eq!(
            tool_state("similarity-native"),
            Some(CoverageStatus::Reused)
        );
        for alias in ["cargo-depgraph", "cargo-modules-structure"] {
            assert_eq!(
                tool_state(alias),
                Some(CoverageStatus::CoveredBy),
                "{alias}"
            );
        }
        assert!(
            matched.findings.is_empty(),
            "dirty stamp must skip clean quality-lab"
        );
        assert!(
            matched
                .coverage
                .iter()
                .all(|entry| entry.tool != "cargo-crap")
        );

        let strict_args = AssessArgs {
            depth: AssessmentDepth::Standard,
            profile: AssessmentProfile::Complete,
            baseline: None,
            krate: None,
            module: None,
            reuse_existing: true,
        };
        assert!(
            !similarity_manifest_compatible(
                &ctx,
                &dirty_one,
                &strict_args,
                &sim_dir.join("manifest.json")
            )
            .expect("profile mismatch rejected")
        );

        // Second dirty edit at same HEAD produces different SourceStamp and rejects stale child.
        fs::write(
            root.join("crates/demo/src/lib.rs"),
            "pub fn v() -> u32 { 3 }\n",
        )
        .expect("dirty two");
        let dirty_two = source_identity::capture(&CaptureRequest::new(root, &scope, &excluded))
            .expect("dirty two stamp");
        assert_ne!(dirty_one.directory(), dirty_two.directory());
        assert!(
            !architecture_manifest_compatible(
                &ctx,
                &dirty_two,
                &args,
                &arch_dir.join("manifest.json")
            )
            .expect("mismatched source rejected")
        );
        let mismatched =
            collect(&ctx, &dirty_two, "workspace", &args, &[]).expect("collect dirty_two");
        assert_eq!(
            mismatched
                .coverage
                .iter()
                .find(|entry| entry.tool == "architecture")
                .map(|entry| entry.status),
            Some(CoverageStatus::EvidenceGap)
        );
    }

    #[test]
    fn quality_lab_reuse_requires_clean_source_or_successful_current_stage() {
        let temp = init_dirty_adapter_fixture();
        let root = temp.path();
        let ctx = Ctx::load_from_manifest(&root.join("Cargo.toml")).expect("context");
        let clean = super::super::collect::capture_source(&ctx).expect("clean source");
        let directory = root
            .join("target/quality-lab")
            .join(clean.git_head().expect("Git head"));
        fs::create_dir_all(&directory).expect("Quality Lab directory");
        fs::write(
            directory.join("coverage-summary.json"),
            serde_json::to_vec(&serde_json::json!({
                "tools": [{ "tool": "cargo-crap", "status": "findings" }]
            }))
            .expect("Quality Lab JSON"),
        )
        .expect("Quality Lab summary");
        let args = AssessArgs {
            depth: AssessmentDepth::Standard,
            profile: AssessmentProfile::Product,
            baseline: None,
            krate: None,
            module: None,
            reuse_existing: true,
        };
        let reused = collect(&ctx, &clean, "workspace", &args, &[]).expect("clean evidence");
        assert!(
            reused.coverage.iter().any(|entry| {
                entry.tool == "cargo-crap" && entry.status == CoverageStatus::Reused
            })
        );
        assert!(reused.findings.iter().any(|finding| {
            finding.tool == "cargo-crap" && finding.category == "quality-lab-finding"
        }));

        fs::write(
            root.join("crates/demo/src/lib.rs"),
            "pub fn v() -> u32 { 2 }\n",
        )
        .expect("dirty source");
        let dirty = super::super::collect::capture_source(&ctx).expect("dirty source");
        assert_eq!(clean.git_head(), dirty.git_head());
        let skipped = collect(&ctx, &dirty, "workspace", &args, &[]).expect("dirty evidence");
        assert!(
            skipped
                .coverage
                .iter()
                .all(|entry| entry.tool != "cargo-crap")
        );
        assert!(skipped.findings.is_empty());

        let mut stage = StageEvidence {
            name: "coverage-risk".to_owned(),
            command: vec!["analyzer".to_owned()],
            tools: vec!["cargo-crap".to_owned()],
            status: StageStatus::Broken,
            exit_code: Some(1),
            hard_invariant: false,
            note: "Quality Lab stage".to_owned(),
            log: "logs/coverage-risk.log".to_owned(),
            evidence_artifacts: vec![relative(root, &directory.join("coverage-summary.json"))],
        };
        let failed = collect(&ctx, &dirty, "workspace", &args, slice::from_ref(&stage))
            .expect("broken Quality Lab stage");
        assert!(
            failed
                .coverage
                .iter()
                .all(|entry| entry.tool != "cargo-crap")
        );
        assert!(failed.findings.is_empty());
        stage.status = StageStatus::Findings;
        let executed = collect(&ctx, &dirty, "workspace", &args, slice::from_ref(&stage))
            .expect("executed Quality Lab stage");
        assert!(executed.coverage.iter().any(|entry| {
            entry.tool == "cargo-crap" && entry.status == CoverageStatus::Executed
        }));
        assert_eq!(executed.findings.len(), 1);
    }

    #[test]
    fn manual_stage_does_not_authorize_stale_coverage_on_dirty_source() {
        let temp = init_dirty_adapter_fixture();
        let root = temp.path();
        let ctx = Ctx::load_from_manifest(&root.join("Cargo.toml")).expect("context");
        fs::write(root.join("crates/demo/src/lib.rs"), "pub fn changed() {}\n")
            .expect("dirty source");
        let source = super::super::collect::capture_source(&ctx).expect("source");
        let directory = root
            .join("target/quality-lab")
            .join(source.git_head().expect("head"));
        fs::create_dir_all(&directory).expect("reports");
        for (profile, tool, status) in [
            ("manual", "cha", "clean"),
            ("coverage", "cargo-crap", "findings"),
        ] {
            fs::write(
                directory.join(format!("{profile}-summary.json")),
                serde_json::to_vec(&serde_json::json!({"tools":[{"tool":tool,"status":status}]}))
                    .expect("report JSON"),
            )
            .expect("report");
        }
        let manual = StageEvidence {
            name: "quality-lab".to_owned(),
            command: vec!["analyzer".to_owned()],
            tools: vec!["cha".to_owned()],
            status: StageStatus::Clean,
            exit_code: Some(0),
            hard_invariant: false,
            note: "manual result".to_owned(),
            log: "logs/manual.log".to_owned(),
            evidence_artifacts: vec![relative(root, &directory.join("manual-summary.json"))],
        };
        let mut coverage = StageEvidence {
            name: "coverage-risk".to_owned(),
            tools: vec!["cargo-crap".to_owned()],
            status: StageStatus::Broken,
            exit_code: Some(1),
            evidence_artifacts: Vec::new(),
            ..manual.clone()
        };
        let args = AssessArgs {
            profile: AssessmentProfile::Product,
            depth: AssessmentDepth::Deep,
            krate: None,
            module: None,
            baseline: None,
            reuse_existing: false,
        };
        let rejected = collect(
            &ctx,
            &source,
            "workspace",
            &args,
            &[manual.clone(), coverage.clone()],
        )
        .expect("manual-only evidence");
        assert!(
            rejected
                .coverage
                .iter()
                .any(|entry| entry.tool == "cha" && entry.status == CoverageStatus::Executed)
        );
        assert!(
            rejected
                .coverage
                .iter()
                .all(|entry| entry.tool != "cargo-crap")
        );
        assert!(
            rejected
                .findings
                .iter()
                .all(|entry| entry.tool != "cargo-crap")
        );
        coverage.status = StageStatus::Findings;
        coverage.evidence_artifacts =
            vec![relative(root, &directory.join("coverage-summary.json"))];
        let accepted = collect(&ctx, &source, "workspace", &args, &[manual, coverage])
            .expect("current coverage evidence");
        assert!(accepted.coverage.iter().any(|entry| entry.tool == "cargo-crap" && entry.status == CoverageStatus::Executed));
        assert_eq!(accepted.findings.len(), 1);
    }

    #[test]
    fn fresh_child_evidence_requires_compatible_complete_manifests() {
        let temp = init_dirty_adapter_fixture();
        let root = temp.path();
        let ctx = Ctx::load_from_manifest(&root.join("Cargo.toml")).expect("context");
        let source = super::super::collect::capture_source(&ctx).expect("source");
        let args = AssessArgs {
            profile: AssessmentProfile::Product,
            depth: AssessmentDepth::Standard,
            krate: None,
            module: None,
            baseline: None,
            reuse_existing: false,
        };
        let arch_dir = root.join("target/architecture").join(source.directory());
        let sim_dir = root.join("target/similarity").join(source.directory());
        fs::create_dir_all(&arch_dir).expect("architecture directory");
        fs::create_dir_all(&sim_dir).expect("similarity directory");
        fs::write(arch_dir.join("metrics.json"), r#"{"scope":{"crates":[]}}"#).expect("metrics");
        fs::write(sim_dir.join("report.json"), r#"{"candidates":[]}"#).expect("report");
        let stages = [("architecture", &arch_dir), ("similarity", &sim_dir)]
            .into_iter()
            .map(|(name, directory)| StageEvidence {
                name: name.to_owned(),
                command: vec!["analyzer".to_owned()],
                tools: vec![name.to_owned()],
                status: StageStatus::Findings,
                exit_code: Some(1),
                hard_invariant: false,
                note: "fresh child".to_owned(),
                log: format!("logs/{name}.log"),
                evidence_artifacts: vec![relative(root, &directory.join("manifest.json"))],
            })
            .collect::<Vec<_>>();
        let architecture = serde_json::json!({
            "schema_version": 5, "status": "static-only", "view": "overview",
            "source_identity": &source,
            "package": null, "module": null,
            "filters": { "exclude_crates": [], "exclude_modules": [] }
        });
        let similarity = serde_json::json!({
            "schema_version": 3, "status": "clean", "source_identity": &source,
            "profile": "advisory", "include_default_excluded": false,
            "roots": ["crates/demo/src"]
        });
        for (case, arch_patch, sim_patch) in [
            ("compatible", serde_json::json!({}), serde_json::json!({})),
            (
                "incomplete",
                serde_json::json!({"status":"incomplete"}),
                serde_json::json!({"status":"incomplete"}),
            ),
            (
                "drifted",
                serde_json::json!({"source_drift":{}}),
                serde_json::json!({"source_drift":{}}),
            ),
            (
                "wrong-source",
                serde_json::json!({"source_identity":null}),
                serde_json::json!({"source_identity":null}),
            ),
            (
                "wrong-scope",
                serde_json::json!({"package":"other"}),
                serde_json::json!({"roots":["other/src"]}),
            ),
            (
                "wrong-config",
                serde_json::json!({"filters":{"exclude_crates":["other"],"exclude_modules":[]}}),
                serde_json::json!({"profile":"strict"}),
            ),
        ] {
            let mut arch_manifest = architecture.clone();
            let mut sim_manifest = similarity.clone();
            arch_manifest
                .as_object_mut()
                .expect("architecture object")
                .extend(arch_patch.as_object().expect("architecture patch").clone());
            sim_manifest
                .as_object_mut()
                .expect("similarity object")
                .extend(sim_patch.as_object().expect("similarity patch").clone());
            fs::write(
                arch_dir.join("manifest.json"),
                serde_json::to_vec(&arch_manifest).expect("architecture JSON"),
            )
            .expect("architecture manifest");
            fs::write(
                sim_dir.join("manifest.json"),
                serde_json::to_vec(&sim_manifest).expect("similarity JSON"),
            )
            .expect("similarity manifest");
            let output =
                collect(&ctx, &source, "workspace", &args, &stages).expect("child evidence");
            for tool in [
                "architecture",
                "cargo-depgraph",
                "cargo-modules-structure",
                "similarity-native",
                "similarity-rs",
            ] {
                let coverage = output
                    .coverage
                    .iter()
                    .find(|entry| entry.tool == tool)
                    .expect("tool coverage");
                let expected = match (case == "compatible", tool) {
                    (false, _) => CoverageStatus::EvidenceGap,
                    (true, "cargo-depgraph" | "cargo-modules-structure") => {
                        CoverageStatus::CoveredBy
                    }
                    (true, _) => CoverageStatus::Executed,
                };
                assert_eq!(coverage.status, expected, "{case}: {tool}");
            }
        }
    }

    #[test]
    fn health_failures_are_normalized_as_hard_invariants() {
        let temp = tempdir().expect("tempdir");
        let report = temp.path().join("health.md");
        fs::write(
            &report,
            "# health\n\n| # | Stage | Status | Duration | Notes |\n\
             |---|---|---|---|---|\n\
             | 1 | clippy | FAIL | 1s | exit 1 |\n\
             | 2 | geiger | WARN | 1s | exit 1 |\n",
        )
        .expect("health report");

        let findings = health_findings(&report, "workspace").expect("health findings");

        assert_eq!(findings.len(), 2);
        assert_eq!(findings[0].category, "hard-invariant");
        assert_eq!(findings[0].tool, "clippy");
        assert_eq!(findings[1].category, "advisory");
    }

    #[test]
    fn health_coverage_preserves_successes_when_other_tools_are_skipped() {
        let temp = tempdir().expect("tempdir");
        let report = temp.path().join("health.md");
        fs::write(
            &report,
            "# health\n\n| # | Stage | Status | Duration | Notes |\n\
             |---|---|---|---|---|\n\
             | 1 | clippy | PASS | 1s | |\n\
             | 2 | xtask-lint | FAIL | 1s | exit 1 |\n\
             | 3 | geiger | SKIP | 0s | unavailable |\n",
        )
        .expect("health report");

        let coverage = health_coverage(temp.path(), &report).expect("health coverage");
        let status = |tool: &str| {
            coverage
                .iter()
                .find(|entry| entry.tool == tool)
                .map(|entry| entry.status)
        };

        assert_eq!(status("clippy"), Some(CoverageStatus::Executed));
        assert_eq!(status("cargo-check"), Some(CoverageStatus::Executed));
        assert_eq!(status("arch-lint"), Some(CoverageStatus::Executed));
        assert_eq!(status("cargo-geiger"), Some(CoverageStatus::EvidenceGap));
    }
}
