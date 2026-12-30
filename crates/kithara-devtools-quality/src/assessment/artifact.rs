use std::{
    collections::BTreeMap,
    fs::{self, OpenOptions},
    path::{Component, Path, PathBuf},
};

use anyhow::{Context, Result, anyhow, bail};
use kithara_devtools_context::{
    common::project::QualityRenderBudgets,
    io::{atomic_write, remove_file_if_exists},
    lock::FileLock,
};
use kithara_devtools_ratchet::source_identity::SourceStamp;
use serde::{Deserialize, Serialize};

use super::model::{AnalysisStatus, Assessment, Signal, ToolCoverage, Verdict};
use crate::consts;

pub(super) struct ArtifactSet {
    pub(super) document: PathBuf,
}

#[derive(Deserialize, Serialize)]
struct Manifest {
    status: AnalysisStatus,
    depth: super::AssessmentDepth,
    profile: super::AssessmentProfile,
    files: BTreeMap<String, String>,
    revision: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    source_identity: Option<SourceStamp>,
    scope: String,
    verdict: Verdict,
    schema_version: u32,
}

/// Admits this run as the only writer of `output` and drops earlier acceptance.
pub(super) fn begin_publication(output: &Path) -> Result<FileLock> {
    fs::create_dir_all(output)
        .with_context(|| format!("create assessment output: {}", output.display()))?;
    let lock_path = output.join(".publication.lock");
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&lock_path)
        .with_context(|| format!("open assessment publication lock {}", lock_path.display()))?;
    let custody = FileLock::try_exclusive(file).with_context(|| {
        format!(
            "another run holds quality assessment publication custody for {}",
            output.display()
        )
    })?;
    remove_file_if_exists(&output.join(consts::ASSESSMENT_MANIFEST))?;
    Ok(custody)
}

/// Writes every payload the final manifest requires.
pub(super) fn write_payloads(
    assessment: &Assessment,
    root: &Path,
    budgets: &QualityRenderBudgets,
) -> Result<()> {
    let output = &assessment.output_directory;
    fs::create_dir_all(output.join("stages"))
        .with_context(|| format!("create assessment stages: {}", output.display()))?;
    fs::create_dir_all(output.join("logs"))
        .with_context(|| format!("create assessment logs: {}", output.display()))?;
    write_json(&output.join("assessment.json"), assessment)?;
    let document = output.join("assessment.md");
    fs::write(&document, markdown(assessment, root, budgets))
        .with_context(|| format!("write assessment report: {}", document.display()))
}

/// Publishes the final manifest for payloads that are already written.
pub(super) fn publish_manifest(assessment: &Assessment) -> Result<ArtifactSet> {
    let output = &assessment.output_directory;
    let manifest = Manifest {
        schema_version: assessment.schema_version,
        revision: assessment.revision.clone(),
        source_identity: assessment.source_identity.clone(),
        status: assessment.status,
        profile: assessment.profile,
        depth: assessment.depth,
        scope: assessment.scope.name.clone(),
        verdict: assessment.verdict,
        files: BTreeMap::from([
            ("assessment".to_owned(), "assessment.json".to_owned()),
            ("document".to_owned(), "assessment.md".to_owned()),
            ("logs".to_owned(), "logs/".to_owned()),
            (
                "manifest".to_owned(),
                consts::ASSESSMENT_MANIFEST.to_owned(),
            ),
            ("stages".to_owned(), "stages/".to_owned()),
        ]),
    };
    let json = serde_json::to_string_pretty(&manifest).context("serialize quality assessment")?;
    atomic_write(
        &output.join(consts::ASSESSMENT_MANIFEST),
        format!("{json}\n").as_bytes(),
    )?;
    Ok(ArtifactSet {
        document: output.join("assessment.md"),
    })
}

pub(super) fn read(directory: &Path) -> Result<Assessment> {
    if !directory.is_dir() {
        bail!(
            "quality assessment directory does not exist: {}",
            directory.display()
        );
    }
    let manifest_path = directory.join(consts::ASSESSMENT_MANIFEST);
    if !manifest_path.is_file() {
        bail!(
            "quality assessment manifest does not exist: {}",
            manifest_path.display()
        );
    }
    let manifest_text = fs::read_to_string(&manifest_path).with_context(|| {
        format!(
            "read quality assessment manifest: {}",
            manifest_path.display()
        )
    })?;
    let manifest: Manifest = serde_json::from_str(&manifest_text).with_context(|| {
        format!(
            "parse quality assessment manifest: {}",
            manifest_path.display()
        )
    })?;
    let assessment_file = manifest.files.get("assessment").ok_or_else(|| {
        anyhow!(
            "quality assessment manifest omits files.assessment: {}",
            manifest_path.display()
        )
    })?;
    let assessment_file = Path::new(assessment_file);
    if assessment_file.as_os_str().is_empty()
        || !assessment_file
            .components()
            .all(|component| matches!(component, Component::Normal(_)))
    {
        bail!(
            "quality assessment manifest files.assessment must be a relative file path: {}",
            manifest_path.display()
        );
    }
    let assessment_path = directory.join(assessment_file);
    let assessment_text = fs::read_to_string(&assessment_path)
        .with_context(|| format!("read quality assessment: {}", assessment_path.display()))?;
    serde_json::from_str(&assessment_text)
        .with_context(|| format!("parse quality assessment: {}", assessment_path.display()))
}

fn write_json(path: &Path, value: &impl Serialize) -> Result<()> {
    let json = serde_json::to_string_pretty(value).context("serialize quality assessment")?;
    fs::write(path, format!("{json}\n"))
        .with_context(|| format!("write quality assessment: {}", path.display()))
}

fn markdown(assessment: &Assessment, root: &Path, budgets: &QualityRenderBudgets) -> String {
    let mut output = header(assessment);
    output.push_str(verdict_guidance(assessment));
    append_comparison(&mut output, assessment);
    append_contours(&mut output, &assessment.signals);
    append_prioritized_section(
        &mut output,
        assessment,
        budgets,
        PrioritizedSection::Signals,
    );
    super::lcom::append(&mut output, &assessment.lcom4, budgets.findings);
    append_coverage(&mut output, assessment);
    append_stages(&mut output, assessment);
    append_prioritized_section(
        &mut output,
        assessment,
        budgets,
        PrioritizedSection::Findings,
    );
    output.push_str(&format!(
        "\n## Interpretation contract\n\n\
         The tool verdict is deterministic and based on repository evidence. An agent may add \
         contextual interpretation, but must report it separately and preserve links to the \
         evidence above. Existing baseline entries are debt, not accepted quality. The target is \
         zero; the workspace refactor threshold is 100 and smaller scopes use a LOC-proportional \
         threshold with a minimum of one.\n\n\
         Workspace root: `{}`\n",
        root.display()
    ));
    output
}

fn header(assessment: &Assessment) -> String {
    format!(
        "# Repository quality assessment\n\n\
         - Revision: `{}`\n\
         - Profile: `{}`\n\
         - Depth: `{}`\n\
         - Scope: `{}`\n\
         - Verdict: **{}**\n\n\
         ## Decision summary\n\n\
         | Signal | Value |\n\
         | --- | ---: |\n\
         | Technical debt | {} |\n\
         | Refactor threshold | {} |\n\
         | Baseline entries | {} |\n\
         | Findings | {} |\n\
         | Diagnostic signals | {} |\n\
         | Evidence gaps | {} |\n\
         | Scope LOC | {} |\n\
         | Workspace LOC | {} |\n\n",
        assessment.revision,
        assessment.profile,
        assessment.depth,
        assessment.scope.name,
        assessment.verdict.as_str(),
        assessment.summary.debt_units,
        assessment.summary.debt_threshold,
        assessment.summary.baseline_entries,
        assessment.summary.findings,
        assessment.summary.signals,
        assessment.summary.evidence_gaps,
        assessment.scope.loc,
        assessment.scope.workspace_loc,
    )
}

fn append_comparison(output: &mut String, assessment: &Assessment) {
    if let Some(comparison) = &assessment.comparison {
        output.push_str(&format!(
            "## Baseline comparison\n\n\
             - Source: `{}`\n\
             - State: **{}**\n\
             - Debt delta: {:+}\n\
             - Finding delta: {:+}\n\n",
            comparison.source, comparison.state, comparison.debt_delta, comparison.finding_delta,
        ));
    }
}

fn append_contours(output: &mut String, signals: &[Signal]) {
    const TOP_CRATES: usize = 10;

    let mut crates = BTreeMap::new();
    let architecture = signals
        .iter()
        .filter(|signal| signal.tool == "architecture");
    for signal in architecture {
        let Some(name) = signal.scope.strip_prefix("crates/") else {
            continue;
        };
        if !name.contains('/') {
            crates
                .entry(name)
                .or_insert_with(BTreeMap::new)
                .insert(signal.category.as_str(), signal.value);
        }
    }
    let mut ranked: Vec<_> = crates
        .into_iter()
        .filter_map(|(name, metrics)| {
            let aci = *metrics.get("architecture_complexity_index")?;
            Some((name, aci, metrics))
        })
        .collect();
    if ranked.is_empty() {
        return;
    }
    ranked.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(b.0)));
    output.push_str(
        "## Top Architecture Contours\n\n\
         | Crate | ACI | cyclic_nodes | multi_owner_resources | propagation_cost |\n\
         | --- | ---: | ---: | ---: | ---: |\n",
    );
    for (name, aci, metrics) in ranked.into_iter().take(TOP_CRATES) {
        let metric = |key: &str| {
            metrics
                .get(key)
                .map_or_else(|| "n/a".to_owned(), ToString::to_string)
        };
        output.push_str(&format!(
            "| {} | {aci:.4} | {} | {} | {} |\n",
            escape(name),
            metric("cyclic_nodes"),
            metric("multi_owner_resources"),
            metric("propagation_cost"),
        ));
    }
    output.push('\n');
}

#[derive(Clone, Copy)]
enum PrioritizedSection {
    Findings,
    Signals,
}

fn append_prioritized_section(
    output: &mut String,
    assessment: &Assessment,
    budgets: &QualityRenderBudgets,
    section: PrioritizedSection,
) {
    match section {
        PrioritizedSection::Signals => {
            output.push_str(
                "## Diagnostic signals\n\n\
                 | Scope | Tool | Metric | Value | State | Evidence |\n\
                 | --- | --- | --- | ---: | --- | --- |\n",
            );
            if assessment.signals.is_empty() {
                output.push_str("| n/a | n/a | n/a | 0 | unavailable | n/a |\n");
                return;
            }
            let mut signals = assessment
                .signals
                .iter()
                .filter(|signal| {
                    signal.scope == assessment.scope.name
                        || signal.tool != "architecture"
                        || signal.category == "architecture_complexity_index"
                })
                .collect::<Vec<_>>();
            signals.sort_by(|left, right| {
                let left_primary = left.scope == assessment.scope.name;
                let right_primary = right.scope == assessment.scope.name;
                right_primary
                    .cmp(&left_primary)
                    .then_with(|| {
                        if left.category == "architecture_complexity_index"
                            && right.category == "architecture_complexity_index"
                        {
                            right.value.total_cmp(&left.value)
                        } else {
                            left.category.cmp(&right.category)
                        }
                    })
                    .then_with(|| left.scope.cmp(&right.scope))
            });
            let primary_count = signals
                .iter()
                .filter(|signal| signal.scope == assessment.scope.name)
                .count();
            let hotspots = budgets.architecture_hotspots;
            signals.truncate(primary_count + hotspots);
            for signal in signals {
                output.push_str(&format!(
                    "| {} | {} | {} | {:.4} {} | {} | {} |\n",
                    escape(&signal.scope),
                    escape(&signal.tool),
                    escape(&signal.category),
                    signal.value,
                    escape(&signal.unit),
                    escape(&signal.state),
                    escape(&signal.evidence_artifacts.join(", ")),
                ));
            }
            output.push_str(&format!(
                "\nThe table keeps scope-level signals and the top \
                 {hotspots} architecture hotspots. All {} signals remain in \
                 `assessment.json`.\n\n",
                assessment.signals.len()
            ));
        }
        PrioritizedSection::Findings => {
            output.push_str(
                "\n## Prioritized findings\n\n\
                 | Debt | Tool | Category | Location | Recommended action |\n\
                 | ---: | --- | --- | --- | --- |\n",
            );
            if assessment.findings.is_empty() {
                output.push_str("| 0 | n/a | n/a | n/a | No baseline debt in this scope. |\n");
                return;
            }
            let mut findings = assessment.findings.iter().collect::<Vec<_>>();
            findings.sort_by(|left, right| {
                right
                    .debt_units
                    .cmp(&left.debt_units)
                    .then_with(|| left.id.cmp(&right.id))
            });
            let rendered = budgets.findings;
            for finding in findings.iter().take(rendered) {
                output.push_str(&format!(
                    "| {} | {} | {} | {} | {} |\n",
                    finding.debt_units,
                    escape(&finding.tool),
                    escape(&finding.category),
                    escape(&finding.locations.join(", ")),
                    escape(&finding.recommended_action),
                ));
            }
            if findings.len() > rendered {
                output.push_str(&format!(
                    "\nThe table shows the first {rendered} of {} prioritized findings. \
                     Every finding remains available in `assessment.json`; no evidence was removed \
                     from analysis.\n",
                    findings.len()
                ));
            }
        }
    }
}

fn append_coverage(output: &mut String, assessment: &Assessment) {
    output.push_str(
        "## Tool coverage\n\n\
         | Tool | Status | Owner | Evidence | Note |\n\
         | --- | --- | --- | --- | --- |\n",
    );
    for coverage in &assessment.tool_coverage {
        output.push_str(&coverage_row(coverage));
    }
}

fn append_stages(output: &mut String, assessment: &Assessment) {
    output.push_str(
        "\n## Executed stages\n\n\
         | Stage | Kind | Status | Exit | Evidence | Command |\n\
         | --- | --- | --- | ---: | --- | --- |\n",
    );
    if assessment.stages.is_empty() {
        output.push_str("| reuse-existing | n/a | n/a | n/a | existing artifacts only | n/a |\n");
    } else {
        for stage in &assessment.stages {
            output.push_str(&format!(
                "| {} | {} | {} | {} | {} | `{}` |\n",
                escape(&stage.name),
                if stage.hard_invariant {
                    "hard invariant"
                } else {
                    "advisory"
                },
                stage.status.as_str(),
                stage
                    .exit_code
                    .map_or_else(|| "n/a".to_owned(), |code| code.to_string()),
                escape(&stage.evidence_artifacts.join(", ")),
                escape(&stage.command.join(" ")),
            ));
        }
    }
}

fn verdict_guidance(assessment: &Assessment) -> &'static str {
    match assessment.verdict.as_str() {
        "refactor" => {
            "Inspect hard-invariant findings, the debt baseline comparison, and source locations \
             corroborated by multiple tools to identify why refactoring is indicated. Choose a \
             bounded refactor from that evidence and use the baseline comparison to measure \
             improvement.\n\n"
        }
        "investigate" => {
            "Signals need corroboration. Inspect the strongest source locations before choosing a \
             refactor boundary.\n\n"
        }
        "evidence-gap" => {
            "The available evidence is insufficient for a health claim. Fill the listed tool gaps \
             before making an architecture decision.\n\n"
        }
        "stable-with-debt" => {
            "Debt remains below the proportional refactor threshold. Do not grow it; reduce the \
             highest-value entries opportunistically.\n\n"
        }
        _ => "No debt or evidence gap currently triggers action.\n\n",
    }
}

fn coverage_row(coverage: &ToolCoverage) -> String {
    format!(
        "| {} | {} | {} | {} | {} |\n",
        escape(&coverage.tool),
        coverage.status.as_str(),
        escape(coverage.owner.as_deref().unwrap_or("")),
        escape(&coverage.evidence_artifacts.join(", ")),
        escape(&coverage.note),
    )
}

pub(super) fn escape(value: &str) -> String {
    value.replace('|', "\\|").replace('\n', " ")
}
