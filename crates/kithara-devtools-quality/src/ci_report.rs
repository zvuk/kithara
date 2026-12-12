use std::{
    ffi::OsStr,
    fmt::Write as _,
    fs,
    path::{Path, PathBuf},
    process::Command,
};

use anyhow::{Context, Result};
use clap::Args;
use kithara_devtools_context::{
    Ctx,
    common::project::{HealthConfig, ProjectConfig},
};
use serde_json::Value;

use crate::{assessment::lcom, consts};

#[derive(Debug, Args)]
pub struct CiReportArgs {
    /// Directory holding the quality artifacts of one run.
    #[arg(long, value_name = "DIR")]
    pub artifacts: PathBuf,
    /// Commit whose versioned artifacts to read; defaults to the checkout HEAD.
    #[arg(long, value_name = "SHA")]
    pub revision: Option<String>,
}

/// Render the aggregate CI quality report from collected artifacts.
///
/// # Errors
/// Returns an error if reading artifacts or resolving git revision fails.
pub fn run(args: &CiReportArgs, ctx: &Ctx) -> Result<()> {
    let revision = if let Some(revision) = &args.revision {
        revision.clone()
    } else {
        let output = Command::new("git")
            .args(["rev-parse", "HEAD"])
            .current_dir(&ctx.root)
            .output()
            .context("resolve report revision")?;
        anyhow::ensure!(output.status.success(), "cannot resolve report revision");
        String::from_utf8(output.stdout)
            .context("decode report revision")?
            .trim()
            .to_owned()
    };
    anyhow::ensure!(
        revision.len() >= 12 && revision.bytes().all(|byte| byte.is_ascii_hexdigit()),
        "report revision must be a commit SHA with at least 12 hex digits"
    );
    let report = render(&args.artifacts, &ctx.config, &revision[..12])?;
    let target = ctx.root.join("target");
    fs::create_dir_all(&target).with_context(|| format!("create {}", target.display()))?;
    let output = target.join("consolidated-quality-report.md");
    fs::write(&output, &report).with_context(|| format!("write {}", output.display()))?;
    print!("{report}");
    Ok(())
}

/// Every producer in the run, in the order a reader wants them: the verdict
/// first, then what the verdict was drawn from.
///
/// The assessment and the duplication report were archived by the run and read
/// by nobody - the collector waited for three of the five jobs and rendered
/// what those three left. A measurement taken, uploaded and never opened is
/// the same cost as one that was never taken.
fn render(artifacts: &Path, config: &ProjectConfig, revision: &str) -> Result<String> {
    let budgets = &config.ci_report;
    let mut out = String::new();
    out.push_str(&assessment(artifacts, revision)?);
    out.push_str(&health(artifacts, health_report_name(&config.health)?)?);
    out.push_str(&coverage_risk(artifacts, budgets.crap_rows, revision)?);
    out.push_str(&type_cohesion(
        artifacts,
        config.quality.render.summary_rows,
        revision,
    )?);
    out.push_str(&architecture(artifacts, budgets.top_contours, revision)?);
    out.push_str(&duplication(artifacts, budgets.similarity_rows, revision)?);
    out.push_str(&parallel_chains(artifacts, budgets.chain_rows, revision)?);
    Ok(out)
}

fn type_cohesion(artifacts: &Path, rows: usize, revision: &str) -> Result<String> {
    let Some(assessment) = find(artifacts, &|path| {
        named(path, "assessment.json")
            && under(path, consts::ASSESSMENT_DIRECTORY)
            && at_revision(path, revision)
    })?
    else {
        return Ok(missing(
            "Type cohesion (LCOM4)",
            "quality-assessment/assessment.json",
        ));
    };
    lcom::render_file(&assessment, rows)
}

/// The health report is this workspace's own artifact rather than a foreign
/// tool's, so the file to look for is the tail of the path the health command
/// was configured to write, not a second spelling of it.
fn health_report_name(config: &HealthConfig) -> Result<&str> {
    Path::new(&config.report_path)
        .file_name()
        .and_then(OsStr::to_str)
        .with_context(|| format!("health.report_path names no file: {}", config.report_path))
}

/// The assessment's own headline, read from the manifest it publishes for
/// exactly this purpose. The document behind it is far too long for a step
/// summary, so this says where it is rather than carrying it.
///
/// The downloaded artifact keeps the uploader's `quality-assessment-{run}-{attempt}`
/// name and packs Quality Lab manifests beside the assessment. Those share the
/// commit, so the manifest has to sit in a directory named `quality-assessment`.
fn assessment(artifacts: &Path, revision: &str) -> Result<String> {
    let Some(manifest) = find(artifacts, &|path| {
        named(path, consts::ASSESSMENT_MANIFEST)
            && path.components().any(|component| {
                component
                    .as_os_str()
                    .to_str()
                    .is_some_and(|found| found == consts::ASSESSMENT_DIRECTORY)
            })
            && at_revision(path, revision)
    })?
    else {
        return Ok(missing("Repository assessment", "quality-assessment"));
    };
    let text = read(&manifest)?;
    let value: Value =
        serde_json::from_str(&text).with_context(|| format!("parse {}", manifest.display()))?;
    let mut out = String::from("\n## Repository assessment\n\n");
    for (label, name) in [
        ("Verdict", "verdict"),
        ("Status", "status"),
        ("Scope", "scope"),
        ("Profile", "profile"),
        ("Depth", "depth"),
        ("Revision", "revision"),
    ] {
        let _ = writeln!(out, "- {label}: {}", field(&value, name));
    }
    out.push_str(
        "\nThe assessed document is `assessment.md` in the `quality-assessment` artifact.\n",
    );
    Ok(out)
}

/// The similarity report of the requested commit. A download of a single
/// artifact is flattened to its contents, so a `report.md` outside the
/// `similarity-report` directory counts only when its title names it.
fn similarity_report(artifacts: &Path, revision: &str) -> Result<Option<(PathBuf, String)>> {
    let (report, flattened) = if let Some(report) = find(artifacts, &|path| {
        named(path, consts::SIMILARITY_REPORT)
            && under(path, consts::SIMILARITY_ARTIFACT)
            && at_revision(path, revision)
    })? {
        (report, false)
    } else {
        let Some(report) = find(artifacts, &|path| {
            named(path, consts::SIMILARITY_REPORT) && at_revision(path, revision)
        })?
        else {
            return Ok(None);
        };
        (report, true)
    };
    let text = read(&report)?;
    if flattened && !text.starts_with("# Behavioral similarity") {
        return Ok(None);
    }
    Ok(Some((report, text)))
}

/// Where the parallel-chain section of a similarity report begins. The stage
/// writes it last, under a heading on a line of its own.
fn chains_start(text: &str) -> Option<usize> {
    text.rfind(&format!(
        "\n{}\n",
        kithara_devtools_context::consts::PARALLEL_CHAINS
    ))
    .map(|newline| newline + 1)
}

fn duplication(artifacts: &Path, rows: usize, revision: &str) -> Result<String> {
    let Some((_, text)) = similarity_report(artifacts, revision)? else {
        return Ok(missing("Duplication", "similarity-report"));
    };
    let pairs = chains_start(&text).map_or(text.as_str(), |start| &text[..start]);
    let mut out = String::from("\n## Duplication\n\n");
    out.push_str(&capped(
        pairs,
        rows,
        "the whole report is in the `similarity-report` artifact",
    ));
    Ok(out)
}

/// The chains close a similarity report that runs to megabytes, so the cap on
/// the duplicated pairs above them never reached them. They carry a budget of
/// their own.
fn parallel_chains(artifacts: &Path, rows: usize, revision: &str) -> Result<String> {
    let Some((report, text)) = similarity_report(artifacts, revision)? else {
        return Ok(missing("Parallel chains", "similarity-report"));
    };
    let Some(start) = chains_start(&text) else {
        anyhow::bail!(
            "{} has no `{}` section",
            report.display(),
            kithara_devtools_context::consts::PARALLEL_CHAINS
        );
    };
    let mut out = String::from("\n");
    out.push_str(&capped(
        &text[start..],
        rows,
        "the whole table is in the `similarity-report` artifact",
    ));
    Ok(out)
}

/// A row budget counts lines, and a fenced block is not one line.
///
/// The similarity report draws its candidate map as a `mermaid` block. Cutting
/// the report at its budget shipped the opening fence without the closing one,
/// and every renderer then read the rest of the document as code - the map
/// showed up as an error on a page whose job all reported success. A cap that
/// can cut a fence has to close it.
fn capped(text: &str, rows: usize, artifact: &str) -> String {
    let mut out = String::new();
    let mut fenced = false;
    for line in text.lines().take(rows) {
        if line.trim_start().starts_with("```") {
            fenced = !fenced;
        }
        out.push_str(line);
        out.push('\n');
    }
    if text.lines().count() > rows {
        if fenced {
            out.push_str("```\n");
        }
        let _ = writeln!(out, "\nTruncated here; {artifact}.");
    }
    out
}

fn health(artifacts: &Path, report_name: &str) -> Result<String> {
    let Some(report) = find(artifacts, &|path| named(path, report_name))? else {
        return Ok(missing("Workspace health", "health-report"));
    };
    let text = read(&report)?;
    let summary = text
        .split_once(consts::STAGE_DETAILS)
        .map_or(text.as_str(), |(before, _)| before);
    let (title, body) = summary.split_once('\n').unwrap_or((summary, ""));
    if !title.starts_with("# ") || !title.ends_with(" health report") {
        anyhow::bail!("{} has an unexpected title {title:?}", report.display());
    }
    Ok(format!("\n## Workspace health\n\n{}\n", body.trim()))
}

fn coverage_risk(artifacts: &Path, rows: usize, revision: &str) -> Result<String> {
    // The assessment download is named `quality-assessment-{run}-{attempt}` and
    // bundles the Quality Lab tree the coverage-risk lane also publishes.
    // `under` matches that prefix, so the bundled report is not this section.
    let Some(report) = find(artifacts, &|path| {
        named(path, consts::CRAP_REPORT)
            && parent_named(path, consts::CRAP_DIRECTORY)
            && at_revision(path, revision)
            && path
                .strip_prefix(artifacts)
                .is_ok_and(|relative| !under(relative, consts::ASSESSMENT_DIRECTORY))
    })?
    else {
        return Ok(missing("Coverage risk (CRAP)", "coverage-risk"));
    };
    let text = read(&report)?;
    let mut out = String::from("\n## Coverage risk (CRAP)\n\n");
    out.push_str(&capped(
        &text,
        rows,
        "the whole table is in the `coverage-risk` artifact",
    ));
    Ok(out)
}

fn architecture(artifacts: &Path, top_contours: usize, revision: &str) -> Result<String> {
    let Some(metrics) = find(artifacts, &|path| {
        named(path, consts::METRICS) && at_revision(path, revision)
    })?
    else {
        return Ok(missing("Architecture complexity", "architecture"));
    };
    let text = read(&metrics)?;
    let value: Value =
        serde_json::from_str(&text).with_context(|| format!("parse {}", metrics.display()))?;
    let mut out = String::from("\n## Architecture complexity\n\n");
    let _ = writeln!(
        out,
        "- Architecture complexity index: {}",
        index(&value, "architecture_complexity_index")
    );
    let _ = writeln!(
        out,
        "- Including candidate contours: {}",
        index(&value, "including_candidates_complexity_index")
    );
    let mut contours: Vec<(&String, f64)> = value
        .get("contours")
        .and_then(Value::as_object)
        .map(|contours| {
            contours
                .iter()
                .map(|(name, contour)| (name, aci(contour)))
                .collect()
        })
        .unwrap_or_default();
    if contours.is_empty() {
        return Ok(out);
    }
    contours.sort_by(|left, right| right.1.total_cmp(&left.1));
    out.push_str("\n| Contour | ACI |\n|---|---:|\n");
    for (name, score) in contours.iter().take(top_contours) {
        let _ = writeln!(out, "| `{name}` | {score} |");
    }
    Ok(out)
}

/// A section whose input never arrived says so. Dropping it silently would
/// read as "nothing to report" from a run that reported nothing.
fn missing(section: &str, artifact: &str) -> String {
    format!("\n## {section}\n\nNo `{artifact}` artifact in this run.\n")
}

/// A manifest field as a reader sees it: a string as itself, anything else as
/// the JSON it is, and an absent one named rather than skipped.
fn field(value: &Value, name: &str) -> String {
    match value.get(name) {
        None => "unavailable".to_owned(),
        Some(Value::String(text)) => text.clone(),
        Some(other) => other.to_string(),
    }
}

fn index(value: &Value, field: &str) -> String {
    value
        .get(field)
        .and_then(Value::as_f64)
        .map_or_else(|| "unavailable".to_owned(), |score| score.to_string())
}

fn aci(contour: &Value) -> f64 {
    contour
        .get("architecture_complexity_index")
        .and_then(Value::as_f64)
        .unwrap_or_default()
}

fn read(path: &Path) -> Result<String> {
    fs::read_to_string(path).with_context(|| format!("read {}", path.display()))
}

fn named(path: &Path, name: &str) -> bool {
    path.file_name().is_some_and(|found| found == name)
}

/// Whether the artifact this file came from is the one named. Downloads keep
/// the run id and attempt suffix added by the uploader.
fn under(path: &Path, name: &str) -> bool {
    path.components().any(|component| {
        component.as_os_str().to_str().is_some_and(|found| {
            found == name
                || found
                    .strip_prefix(name)
                    .is_some_and(|suffix| suffix.starts_with('-'))
        })
    })
}

/// Versioned artifact directories contain the commit, optionally followed by
/// the assessment's dirty-content suffix.
fn at_revision(path: &Path, revision: &str) -> bool {
    path.components().any(|component| {
        component.as_os_str().to_str().is_some_and(|name| {
            name == revision
                || name.strip_prefix(revision).is_some_and(|tail| {
                    tail.starts_with("-dirty-") || tail.bytes().all(|byte| byte.is_ascii_hexdigit())
                })
        })
    })
}

fn parent_named(path: &Path, name: &str) -> bool {
    path.parent()
        .and_then(Path::file_name)
        .is_some_and(|found| found == name)
}

/// Artifact layouts differ by how many paths their upload listed, so the
/// report locates its inputs by name rather than by a path the workflow would
/// have to keep in step.
fn find(root: &Path, accept: &impl Fn(&Path) -> bool) -> Result<Option<PathBuf>> {
    if !root.is_dir() {
        return Ok(None);
    }
    let mut entries: Vec<PathBuf> = fs::read_dir(root)
        .with_context(|| format!("read {}", root.display()))?
        .map(|entry| entry.map(|entry| entry.path()))
        .collect::<Result<Vec<_>, _>>()
        .with_context(|| format!("walk {}", root.display()))?;
    entries.sort();
    let mut selected: Option<PathBuf> = None;
    for entry in &entries {
        let candidate = if entry.is_dir() {
            find(entry, accept)?
        } else {
            accept(entry).then(|| entry.clone())
        };
        if let Some(candidate) = candidate {
            if let Some(previous) = &selected {
                anyhow::bail!(
                    "ambiguous report artifacts: {} and {}",
                    previous.display(),
                    candidate.display()
                );
            }
            selected = Some(candidate);
        }
    }
    Ok(selected)
}

#[cfg(test)]
mod tests {
    use tempfile::tempdir;

    use super::*;

    fn write(path: &Path, contents: &str) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("create artifact directory");
        }
        fs::write(path, contents).expect("write artifact");
    }

    #[test]
    fn run_writes_the_consolidated_report_with_numeric_crap_metrics() {
        let temp = tempdir().expect("tempdir");
        let artifacts = temp.path().join("artifacts");
        write(
            &artifacts.join("coverage-risk/abc123def456/cargo-crap/report.md"),
            "## 3 function(s) exceed CRAP threshold 30\n\n| | CRAP | CC | Cov % | Function | Location |\n|---|---:|---:|---:|---|---|\n| high | 35.48 | 28 | 78.79 | prepare_planned_variant_reader | prepare.rs:22 |\n",
        );
        let ctx = Ctx::new(temp.path().to_path_buf(), ProjectConfig::default());

        run(
            &CiReportArgs {
                artifacts,
                revision: Some("abc123def456".to_owned()),
            },
            &ctx,
        )
        .expect("write consolidated report");

        let report = fs::read_to_string(temp.path().join("target/consolidated-quality-report.md"))
            .expect("read consolidated report");
        assert!(report.contains("## Coverage risk (CRAP)"), "{report}");
        assert!(report.contains("| | CRAP | CC | Cov % |"), "{report}");
        assert!(report.contains("| high | 35.48 | 28 | 78.79 |"), "{report}");
    }

    #[test]
    fn health_section_drops_the_stage_logs() {
        let temp = tempdir().expect("tempdir");
        write(
            &temp.path().join("health-report/health-report.md"),
            "# health report\n\n## Summary\n\n| 1 | orphans | FAIL |\n\n## Stage details\n\nlog tail\n",
        );

        let report = health(temp.path(), "health-report.md").expect("health section");

        assert!(!report.contains("log tail"));
    }

    #[test]
    fn health_section_keeps_the_stage_table() {
        let temp = tempdir().expect("tempdir");
        write(
            &temp.path().join("health-report/health-report.md"),
            "# musicbox health report\n\n## Summary\n\n| 1 | orphans | FAIL |\n\n## Stage details\n\nlog tail\n",
        );

        let report = health(temp.path(), "health-report.md").expect("health section");

        assert!(report.contains("## Workspace health"));
        assert!(report.contains("| 1 | orphans | FAIL |"));
    }

    #[test]
    fn health_section_rejects_an_unexpected_title() {
        let temp = tempdir().expect("tempdir");
        write(
            &temp.path().join("health-report/health-report.md"),
            "# unrelated report\n",
        );

        let error = health(temp.path(), "health-report.md").expect_err("unexpected title");

        assert!(error.to_string().contains("unexpected title"), "{error:#}");
    }

    #[test]
    fn coverage_risk_section_caps_the_table() {
        let temp = tempdir().expect("tempdir");
        let rows = (0..40).fold(String::new(), |mut table, row| {
            let _ = writeln!(table, "| row {row} |");
            table
        });
        write(
            &temp.path().join("quality-lab/rev/cargo-crap/report.md"),
            &rows,
        );

        let report = coverage_risk(temp.path(), 5, "rev").expect("coverage-risk section");

        assert!(!report.contains("| row 6 |"));
    }

    #[test]
    fn coverage_risk_section_points_at_the_artifact_when_capped() {
        let temp = tempdir().expect("tempdir");
        write(
            &temp.path().join("quality-lab/rev/cargo-crap/report.md"),
            "| a |\n| b |\n| c |\n",
        );

        let report = coverage_risk(temp.path(), 1, "rev").expect("coverage-risk section");

        assert!(report.contains("coverage-risk` artifact"));
    }

    /// Weekly assessment downloads are named `quality-assessment-{run}-{attempt}`
    /// and include the Quality Lab tree the coverage-risk lane also publishes.
    #[test]
    fn coverage_risk_ignores_the_report_bundled_in_the_assessment_artifact() {
        let temp = tempdir().expect("directory");
        let revision = "cc0d32bb5373";
        let full = "cc0d32bb5373460584d45d88d8a2f6bf108aef8a";
        write(
            &temp.path().join(format!(
                "quality-assessment-48859735473-1/quality-lab/{full}/cargo-crap/report.md"
            )),
            "bundled assessment copy\n",
        );
        write(
            &temp.path().join(format!(
                "coverage-risk-48859735473-1/target/quality-lab/{full}/cargo-crap/report.md"
            )),
            "| parse | 12 |\n",
        );

        let report = coverage_risk(temp.path(), 10, revision).expect("coverage-risk section");

        assert!(report.contains("| parse | 12 |"), "{report}");
        assert!(!report.contains("bundled assessment copy"), "{report}");
    }

    #[test]
    fn coverage_risk_section_reads_only_the_crap_report() {
        let temp = tempdir().expect("tempdir");
        write(&temp.path().join("similarity/report.md"), "duplication\n");

        let report = coverage_risk(temp.path(), 10, "rev").expect("coverage-risk section");

        assert!(report.contains("No `coverage-risk` artifact"));
    }

    #[test]
    fn coverage_risk_selection_ignores_parent_directory_name() {
        let temp = tempdir().expect("tempdir");
        let artifacts = temp.path().join("quality-assessment-review/artifacts");
        write(
            &artifacts.join("quality-lab/rev/cargo-crap/report.md"),
            "| parse | 12 |\n",
        );

        let report = coverage_risk(&artifacts, 10, "rev").expect("coverage-risk section");

        assert!(report.contains("| parse | 12 |"), "{report}");
    }

    #[test]
    fn architecture_section_ranks_the_worst_contour_first() {
        let temp = tempdir().expect("tempdir");
        write(
            &temp.path().join("architecture/rev/metrics.json"),
            r#"{
                "architecture_complexity_index": 15.6,
                "including_candidates_complexity_index": 15.6,
                "contours": {
                    "crates/quiet": {"architecture_complexity_index": 1.0},
                    "crates/loud": {"architecture_complexity_index": 9.0}
                }
            }"#,
        );

        let report = architecture(temp.path(), 10, "rev").expect("architecture section");
        let rows: Vec<&str> = report
            .lines()
            .filter(|line| line.starts_with("| `crates/"))
            .collect();

        assert_eq!(rows.first().copied(), Some("| `crates/loud` | 9 |"));
    }

    #[test]
    fn architecture_section_states_the_workspace_index() {
        let temp = tempdir().expect("tempdir");
        write(
            &temp.path().join("architecture/rev/metrics.json"),
            r#"{"architecture_complexity_index": 15.6, "contours": {}}"#,
        );

        let report = architecture(temp.path(), 10, "rev").expect("architecture section");

        assert!(report.contains("- Architecture complexity index: 15.6"));
    }

    /// The health command writes where `health.report_path` says, and this
    /// report goes looking for what it wrote. Reading the name from the default
    /// cannot tell the two apart, so this moves the key and expects the search
    /// to follow it.
    #[test]
    fn the_health_section_looks_for_the_configured_report_name() {
        let temp = tempdir().expect("tempdir");
        let mut config = ProjectConfig::default();
        config.health.report_path = "target/renamed-health.md".to_owned();
        write(
            &temp.path().join("health-report/renamed-health.md"),
            "# health report\n\n| 1 | orphans | FAIL |\n",
        );

        let name = health_report_name(&config.health).expect("a configured report name");
        let report = health(temp.path(), name).expect("health section");

        assert_eq!(name, "renamed-health.md");
        assert!(report.contains("| 1 | orphans | FAIL |"), "{report}");
    }

    #[test]
    fn a_missing_artifact_is_stated_rather_than_dropped() {
        let temp = tempdir().expect("tempdir");

        let report = render(temp.path(), &ProjectConfig::default(), "rev").expect("report");

        assert!(report.contains("No `health-report` artifact in this run."));
    }

    /// Deriving `Default` on the config would zero both knobs, and a report
    /// that inlines nothing still looks like a report.
    #[test]
    fn the_default_configuration_carries_crap_rows() {
        assert!(ProjectConfig::default().ci_report.crap_rows > 0);
    }

    #[test]
    fn the_default_configuration_carries_contours() {
        assert!(ProjectConfig::default().ci_report.top_contours > 0);
    }

    #[test]
    fn the_default_configuration_carries_similarity_rows() {
        assert!(ProjectConfig::default().ci_report.similarity_rows > 0);
    }

    #[test]
    fn consolidated_report_includes_lcom4_and_crap_from_the_same_run() {
        let temp = tempdir().expect("directory");
        write(
            &temp
                .path()
                .join("quality-assessment/rev/product-standard/assessment.json"),
            r#"{
            "lcom4": {"notes": ["diagnostic only"], "types": [
                {"name": "demo::Pair", "target": "lib", "location": "src/lib.rs:1", "lcom4": 2,
                 "groups": [{"methods": ["read"], "fields": ["a"]}, {"methods": ["write"], "fields": ["b"]}]}
            ]}
        }"#,
        );
        write(
            &temp.path().join("quality-lab/rev/cargo-crap/report.md"),
            "| function | CRAP |\n| parse | 12 |\n",
        );
        let report = render(temp.path(), &ProjectConfig::default(), "rev").expect("report");
        assert!(report.contains("## Type cohesion (LCOM4)"));
        assert!(report.contains("demo::Pair"));
        assert!(report.contains("`read` (a); `write` (b)"));
        assert!(report.contains("| parse | 12 |"));
    }

    #[test]
    fn assessment_uses_the_requested_commit_among_archived_revisions() {
        let temp = tempdir().expect("directory");
        for (revision, verdict) in [("4117c7b0c7ae", "healthy"), ("faa609bf6ad5", "refactor")] {
            write(
                &temp.path().join(format!(
                    "quality-assessment/{revision}-dirty-content/product-standard/manifest.json"
                )),
                &format!(r#"{{"revision":"{revision}","verdict":"{verdict}"}}"#),
            );
        }
        let report = assessment(temp.path(), "faa609bf6ad5").expect("current assessment");
        assert!(report.contains("Revision: faa609bf6ad5"), "{report}");
        assert!(report.contains("Verdict: refactor"), "{report}");
        assert!(!report.contains("4117c7b0c7ae"), "{report}");
    }

    #[test]
    fn assessment_does_not_substitute_another_commit_when_requested_one_is_missing() {
        let temp = tempdir().expect("directory");
        write(
            &temp
                .path()
                .join("quality-assessment/4117c7b0c7ae/product-standard/manifest.json"),
            r#"{"revision":"4117c7b0c7ae","verdict":"healthy"}"#,
        );
        let report = assessment(temp.path(), "faa609bf6ad5").expect("missing assessment");
        assert!(
            report.contains("No `quality-assessment` artifact"),
            "{report}"
        );
        assert!(!report.contains("Verdict: healthy"), "{report}");
    }

    #[test]
    fn multiple_assessments_for_the_requested_commit_are_rejected() {
        let temp = tempdir().expect("directory");
        for profile in ["product-standard", "product-deep"] {
            write(
                &temp.path().join(format!(
                    "quality-assessment/faa609bf6ad5/{profile}/manifest.json"
                )),
                "{}",
            );
        }
        let error = assessment(temp.path(), "faa609bf6ad5").expect_err("ambiguous evidence");
        assert!(
            error.to_string().contains("ambiguous report artifacts"),
            "{error:#}"
        );
    }

    /// The weekly artifact download is rooted at `quality-assessment-{run}-{attempt}`
    /// and holds Quality Lab tool manifests beside the assessment tree. Those
    /// tool manifests share the commit, so a prefix match on the download root
    /// reports them as two assessments.
    #[test]
    fn assessment_reads_its_own_manifest_beside_quality_lab_manifests() {
        let temp = tempdir().expect("directory");
        let root = temp.path().join("quality-assessment-48859735473-1");
        let revision = "cc0d32bb5373";
        let full = "cc0d32bb5373460584d45d88d8a2f6bf108aef8a";
        for tool in ["cargo-crap", "cargo-dupes"] {
            write(
                &root.join(format!("quality-lab/{full}/{tool}/manifest.json")),
                &format!(r#"{{"tool":"{tool}","revision":"{full}","profile":"scheduled"}}"#),
            );
        }
        write(
            &root.join(format!(
                "quality-assessment/{revision}/product-deep/manifest.json"
            )),
            r#"{"verdict":"investigate","status":"complete","scope":"workspace","profile":"product","depth":"deep","revision":"cc0d32bb5373"}"#,
        );

        let report = assessment(temp.path(), revision).expect("assessment section");

        assert!(report.contains("Verdict: investigate"), "{report}");
        assert!(report.contains("Profile: product"), "{report}");
        assert!(report.contains("Depth: deep"), "{report}");
        assert!(report.contains("Revision: cc0d32bb5373"), "{report}");
        assert!(!report.contains(full), "{report}");
    }

    #[test]
    fn revision_selection_accepts_full_sha_paths_and_rejects_prefix_lookalikes() {
        assert!(at_revision(
            Path::new("quality-lab/faa609bf6ad5f9790ba119fe1d7cb59ee0c2b1db/cargo-crap/report.md"),
            "faa609bf6ad5"
        ));
        assert!(!at_revision(
            Path::new("quality-lab/faa609bf6ad5-old/cargo-crap/report.md"),
            "faa609bf6ad5"
        ));
    }

    #[test]
    fn assessment_section_states_the_verdict() {
        let temp = tempdir().expect("tempdir");
        write(
            &temp
                .path()
                .join("quality-assessment-shallow/quality-assessment/abc123def456/standard-shallow/manifest.json"),
            r#"{"verdict": "healthy", "status": "complete", "revision": "abc1234"}"#,
        );

        let report = assessment(temp.path(), "abc123def456").expect("assessment section");

        assert!(report.contains("Verdict: healthy"), "{report}");
        assert!(report.contains("Revision: abc1234"), "{report}");
    }

    #[test]
    fn assessment_section_names_a_field_the_manifest_omits() {
        let temp = tempdir().expect("tempdir");
        write(
            &temp
                .path()
                .join("quality-assessment-deep/quality-assessment/abc123def456/complete-deep/manifest.json"),
            r#"{"verdict": "healthy"}"#,
        );

        let report = assessment(temp.path(), "abc123def456").expect("assessment section");

        assert!(report.contains("Depth: unavailable"), "{report}");
    }

    #[test]
    fn duplication_section_reads_the_report_under_its_revision() {
        let temp = tempdir().expect("tempdir");
        write(
            &temp.path().join("similarity-report-42-1/abc1234/report.md"),
            "# duplication\n\n| pair | score |\n",
        );

        let report = duplication(temp.path(), 10, "abc1234").expect("duplication section");

        assert!(report.contains("| pair | score |"), "{report}");
    }

    #[test]
    fn duplication_section_reads_a_flattened_single_artifact() {
        let temp = tempdir().expect("tempdir");
        write(
            &temp.path().join("abc1234/report.md"),
            "# Behavioral similarity\n\n- Candidates: 42\n",
        );

        let report = duplication(temp.path(), 10, "abc1234").expect("duplication section");

        assert!(report.contains("Candidates: 42"), "{report}");
    }

    #[test]
    fn duplication_section_does_not_read_the_crap_report() {
        let temp = tempdir().expect("tempdir");
        write(
            &temp.path().join("coverage-risk/rev/cargo-crap/report.md"),
            "coverage risk\n",
        );

        let report = duplication(temp.path(), 10, "abc1234").expect("duplication section");

        assert!(
            report.contains("No `similarity-report` artifact"),
            "{report}"
        );
    }

    #[test]
    fn duplication_section_points_at_the_artifact_when_capped() {
        let temp = tempdir().expect("tempdir");
        write(
            &temp.path().join("similarity-report/abc1234/report.md"),
            "one\ntwo\nthree\n",
        );

        let report = duplication(temp.path(), 2, "abc1234").expect("duplication section");

        assert!(report.contains("Truncated here"), "{report}");
    }

    #[test]
    fn a_cap_that_lands_inside_a_fenced_block_closes_it() {
        let temp = tempdir().expect("tempdir");
        write(
            &temp.path().join("similarity-report/abc1234/report.md"),
            "# Behavioral similarity\n\n```mermaid\nflowchart LR\n    c0[\"a\"]\n```\n\n## Candidates\n",
        );

        let report = duplication(temp.path(), 4, "abc1234").expect("duplication section");

        assert_eq!(
            report.matches("```").count() % 2,
            0,
            "a truncated report must not leave a fence open: {report}"
        );
    }

    /// A similarity report as the similarity stage writes it: the duplicated
    /// pairs first, then the parallel-chain section.
    fn similarity_report(pairs: usize, chains: usize) -> String {
        let mut text = String::from("# Behavioral similarity\n\n");
        for pair in 0..pairs {
            let _ = writeln!(text, "| pair {pair} |");
        }
        let _ = write!(
            text,
            "\n{}\n\n- Chains: {chains}\n\n| # | Fork |\n|---:|---|\n",
            kithara_devtools_context::consts::PARALLEL_CHAINS
        );
        for chain in 1..=chains {
            let _ = writeln!(text, "| {chain} | `run` `src/chain_{chain}.rs:1` |");
        }
        text
    }

    #[test]
    fn the_parallel_chains_survive_a_long_duplication_report() {
        let temp = tempdir().expect("tempdir");
        let config = ProjectConfig::default();
        write(
            &temp.path().join("similarity-report/abc123def456/report.md"),
            &similarity_report(config.ci_report.similarity_rows * 2, 2),
        );

        let report = render(temp.path(), &config, "abc123def456").expect("report");

        assert!(report.contains("- Chains: 2"), "{report}");
        assert!(report.contains("`src/chain_2.rs:1`"), "{report}");
    }

    #[test]
    fn the_duplication_section_stops_where_the_parallel_chains_begin() {
        let temp = tempdir().expect("tempdir");
        write(
            &temp.path().join("similarity-report/abc1234/report.md"),
            &similarity_report(3, 1),
        );

        let report = duplication(temp.path(), 100, "abc1234").expect("duplication section");

        assert!(report.contains("| pair 2 |"), "{report}");
        assert!(!report.contains("- Chains:"), "{report}");
    }

    #[test]
    fn the_parallel_chains_section_caps_the_table() {
        let temp = tempdir().expect("tempdir");
        write(
            &temp.path().join("similarity-report/abc1234/report.md"),
            &similarity_report(1, 40),
        );

        let report = parallel_chains(temp.path(), 8, "abc1234").expect("chains section");

        assert!(report.contains("`src/chain_1.rs:1`"), "{report}");
        assert!(!report.contains("`src/chain_40.rs:1`"), "{report}");
        assert!(report.contains("similarity-report` artifact"), "{report}");
    }

    #[test]
    fn a_similarity_report_without_parallel_chains_is_rejected() {
        let temp = tempdir().expect("tempdir");
        write(
            &temp.path().join("similarity-report/abc1234/report.md"),
            "# Behavioral similarity\n\n| pair |\n",
        );

        let error = parallel_chains(temp.path(), 10, "abc1234").expect_err("no chains section");

        assert!(
            error
                .to_string()
                .contains(kithara_devtools_context::consts::PARALLEL_CHAINS),
            "{error:#}"
        );
    }

    #[test]
    fn a_missing_similarity_report_is_stated_for_the_parallel_chains() {
        let temp = tempdir().expect("tempdir");

        let report = parallel_chains(temp.path(), 10, "abc1234").expect("chains section");

        assert!(
            report.contains("## Parallel chains\n\nNo `similarity-report` artifact"),
            "{report}"
        );
    }

    #[test]
    fn the_default_configuration_carries_chain_rows() {
        assert!(ProjectConfig::default().ci_report.chain_rows > 0);
    }
}
