use std::{collections::BTreeMap, fmt::Write, fs, io::ErrorKind, path::Path};

use anyhow::{Context, Result, ensure};
use kithara_devtools_context::{common::project::ProjectConfig, io};
use sha2::{Digest, Sha256};

use crate::{
    evidence,
    gecko::ProfileSummary,
    lanes::RunPaths,
    profile::{
        IsolatedRun, ProfileOutput, expected_profile_identities, lane_slow_identities,
        validate_profiles,
    },
    slow,
    slow::SlowReport,
};

struct CaptureProvenance {
    bundle_sha256: String,
    captures: Vec<(String, String, String)>,
}

struct ReportView<'a> {
    summaries: &'a BTreeMap<(String, String), ProfileSummary>,
    provenance: &'a CaptureProvenance,
    slow: &'a SlowReport,
    isolated: &'a [IsolatedRun],
    commit: &'a str,
    lane: &'a str,
    pilot: Option<(usize, usize, &'a str)>,
}

struct QualifiedProfiles {
    summaries: BTreeMap<(String, String), ProfileSummary>,
    provenance: CaptureProvenance,
    isolated: Vec<IsolatedRun>,
    pilot: bool,
}

fn ownership_marker(run_id: &str, lane: &str) -> String {
    let identity = serde_json::json!([run_id, lane]).to_string();
    format!("<!-- kithara-perf-report:v1:{} -->", hex::encode(identity))
}

fn report_is_owned(bytes: &[u8], run_id: &str, lane: &str) -> bool {
    bytes.starts_with(format!("{}\n", ownership_marker(run_id, lane)).as_bytes())
}

fn bundle_digest(isolated: &[u8], selection: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(isolated);
    hasher.update(selection);
    hex::encode(hasher.finalize())
}

fn capture_provenance(
    isolated_bytes: &[u8],
    selection_bytes: &[u8],
    runs: &[IsolatedRun],
) -> CaptureProvenance {
    CaptureProvenance {
        bundle_sha256: bundle_digest(isolated_bytes, selection_bytes),
        captures: runs
            .iter()
            .map(|run| {
                (
                    run.suite.clone(),
                    run.name.clone(),
                    run.profile_sha256.clone().unwrap_or_default(),
                )
            })
            .collect(),
    }
}

fn write_stamp(out: &mut String, run_id: &str, lane: &str, threshold_ms: f64, commit: &str) {
    let _ = writeln!(out, "Lane: {lane}");
    let _ = writeln!(out, "Threshold: {threshold_ms}");
    let _ = writeln!(out, "Run: {run_id}");
    let _ = writeln!(out, "Commit: {commit}");
}

fn write_provenance(out: &mut String, provenance: &CaptureProvenance) {
    out.push_str("\n## Capture provenance\n\n");
    let _ = writeln!(out, "- bundle: {}", provenance.bundle_sha256);
    for (suite, name, digest) in &provenance.captures {
        let _ = writeln!(out, "- {suite} {name}: {digest}");
    }
}

fn render_report(view: &ReportView<'_>) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "{}", ownership_marker(&view.slow.run_id, view.lane));
    let _ = write!(out, "# Test-suite perf report - {}\n\n", view.slow.run_id);
    write_stamp(
        &mut out,
        &view.slow.run_id,
        view.lane,
        view.slow.threshold_ms,
        view.commit,
    );
    out.push_str("Status: VALID\n");
    write_provenance(&mut out, view.provenance);
    if let Some((selected, full, lane)) = view.pilot {
        let _ = write!(
            out,
            "\nPilot profile selection: {selected} of {full} slow tests in {lane}. This report does not qualify full coverage.\n"
        );
    }
    let mut class_totals: BTreeMap<&str, f64> = BTreeMap::new();
    let (mut total_on, mut total_off) = (0.0, 0.0);
    for summary in view.summaries.values() {
        total_on += summary.on_cpu_ms;
        total_off += summary.off_cpu_ms;
        for wait in &summary.waits {
            *class_totals.entry(wait.class.as_str()).or_default() += wait.ms;
        }
    }
    out.push_str("\n## Totals across profiled tests\n\n");
    let _ = write!(
        out,
        "- on-CPU: {:.0}ms, off-CPU (waiting): {:.0}ms\n\n",
        total_on, total_off
    );
    out.push_str("| wait class | total ms |\n|---|---|\n");
    let mut classes: Vec<_> = class_totals.into_iter().collect();
    classes.sort_by(|a, b| b.1.total_cmp(&a.1));
    for (class, ms) in classes {
        let _ = writeln!(out, "| {class} | {ms:.0} |");
    }
    let iso: BTreeMap<(String, String), &IsolatedRun> = view
        .isolated
        .iter()
        .map(|run| ((run.suite.clone(), run.name.clone()), run))
        .collect();
    out.push_str("\n## Top-20 cards\n");
    for test in view.slow.tests.iter().take(20) {
        let key = (test.suite.clone(), test.name.clone());
        let _ = write!(out, "\n### {} {}\n\n", test.suite, test.name);
        for (lane, stat) in &test.lanes {
            let _ = writeln!(
                out,
                "- {lane}: median {:.0}ms (min {:.0} / max {:.0}, {} reps{})",
                stat.median_ms,
                stat.min_ms,
                stat.max_ms,
                stat.repeats,
                if stat.failed > 0 { ", FAILURES" } else { "" }
            );
        }
        if let Some(run) = iso.get(&key) {
            let digest = run.profile_sha256.as_deref().unwrap_or("missing");
            let _ = writeln!(
                out,
                "- isolated: {:.1}s exit={:?}{} digest={digest}",
                run.secs,
                run.exit_code,
                if run.timed_out { " TIMED OUT" } else { "" }
            );
        }
        if let Some(summary) = view.summaries.get(&key) {
            let _ = writeln!(
                out,
                "- on-CPU {:.0}ms / off-CPU {:.0}ms",
                summary.on_cpu_ms, summary.off_cpu_ms
            );
            for wait in summary.waits.iter().take(5) {
                let _ = writeln!(
                    out,
                    "  - wait {} {:.0}ms @ {}",
                    wait.class, wait.ms, wait.attributed
                );
            }
            for frame in summary.cpu.iter().take(5) {
                let _ = writeln!(out, "  - cpu {:.0}ms @ {}", frame.ms, frame.frame);
            }
        } else {
            out.push_str("- (no profile captured)\n");
        }
    }
    out.push_str("\n## Ranked candidates\n\n| rank score | test |\n|---|---|\n");
    for test in &view.slow.tests {
        let _ = writeln!(
            out,
            "| {:.0} | {} {} |",
            test.rank_score, test.suite, test.name
        );
    }
    out
}

fn render_invalid_report(run_id: &str, lane: &str, reason: &str) -> String {
    format!(
        "{}\n# Test-suite perf report - {run_id}\n\nStatus: INVALID\nLane: {lane}\nRun: {run_id}\nReason: {reason}\n",
        ownership_marker(run_id, lane)
    )
}

fn read_existing_report(path: &Path) -> Result<Option<Vec<u8>>> {
    io::reject_symlink(path)?;
    match fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).with_context(|| format!("read {}", path.display())),
    }
}

fn qualify_report(
    project: &ProjectConfig,
    paths: &RunPaths,
    run_id: &str,
    lane: &str,
) -> Result<String> {
    let frame_prefix = project
        .perf
        .frame_prefix
        .as_deref()
        .unwrap_or(&project.project.name);
    let slow = slow::load_report(paths, run_id)?;
    let (plan, _) = evidence::read_matrix(paths, run_id)?;
    ensure!(
        plan.lanes.iter().any(|measured| measured.name == lane),
        "lane {lane} has no measured inventory"
    );
    let qualified = load_qualified_profiles(paths, &slow, lane, &plan.commit, frame_prefix)?;
    Ok(render_report(&ReportView {
        slow: &slow,
        isolated: &qualified.isolated,
        summaries: &qualified.summaries,
        pilot: qualified.pilot.then_some((
            qualified.isolated.len(),
            lane_slow_identities(&slow, lane).len(),
            lane,
        )),
        lane,
        commit: &plan.commit,
        provenance: &qualified.provenance,
    }))
}

pub(crate) fn run(
    project: &ProjectConfig,
    data_dir: &Path,
    run_id: &str,
    lane: &str,
) -> Result<()> {
    evidence::component(run_id)?;
    evidence::component(lane)?;
    let paths = RunPaths::new(data_dir, run_id);
    let _claim = ProfileOutput::claim(&paths.profiles_dir(lane))?;
    let report_path = paths.report_md(lane);
    let existing = read_existing_report(&report_path)?;
    if existing
        .as_ref()
        .is_some_and(|bytes| !report_is_owned(bytes, run_id, lane))
    {
        anyhow::bail!(
            "refusing to overwrite unowned report {}",
            report_path.display()
        );
    }
    match qualify_report(project, &paths, run_id, lane) {
        Ok(markdown) => {
            io::atomic_write(&report_path, markdown.as_bytes())
                .with_context(|| format!("write {}", report_path.display()))?;
            println!("[perf report] wrote {}", report_path.display());
            Ok(())
        }
        Err(error) => {
            if existing.is_some() {
                let invalid = render_invalid_report(run_id, lane, &format!("{error:#}"));
                if let Err(invalidation) = io::atomic_write(&report_path, invalid.as_bytes()) {
                    return Err(error.context(format!(
                        "invalidate {} failed: {invalidation:#}",
                        report_path.display()
                    )));
                }
            }
            Err(error)
        }
    }
}

fn load_qualified_profiles(
    paths: &RunPaths,
    slow: &SlowReport,
    lane: &str,
    commit: &str,
    frame_prefix: &str,
) -> Result<QualifiedProfiles> {
    let evidence_dir = paths.profile_evidence_dir(lane);
    let iso_path = evidence_dir.join("isolated.json");
    let isolated_bytes =
        fs::read(&iso_path).with_context(|| format!("read {}", iso_path.display()))?;
    let isolated: Vec<IsolatedRun> = serde_json::from_slice(&isolated_bytes)
        .with_context(|| format!("parse {}", iso_path.display()))?;
    let selection_path = evidence_dir.join("selection.json");
    let selection_bytes =
        fs::read(&selection_path).with_context(|| format!("read {}", selection_path.display()))?;
    let recorded = serde_json::from_slice(&selection_bytes)
        .with_context(|| format!("parse {}", selection_path.display()))?;
    let expected = expected_profile_identities(slow, lane, &recorded, commit)?;
    let summaries = validate_profiles(&isolated, &expected, &evidence_dir, 20, frame_prefix)?;
    let provenance = capture_provenance(&isolated_bytes, &selection_bytes, &isolated);
    let full = lane_slow_identities(slow, lane);
    Ok(QualifiedProfiles {
        isolated,
        summaries,
        provenance,
        pilot: expected.len() < full.len(),
    })
}

#[cfg(test)]
#[path = "../tests/contracts/report.rs"]
mod tests;
