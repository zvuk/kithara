use std::{
    fs,
    path::Path,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, anyhow, bail};
use kithara_devtools_context::{Ctx, callback_tail::LabProfileOutcome, io};

use super::{
    adapter::AdapterOptions,
    cli::RunArgs,
    config::QualityLabConfig,
    execution::{ToolRunContext, error_manifest, finish_manifest, run_tool},
    manifest::{CallbackTailRunner, Profile, Status, Tool},
    report, workspace,
};

pub(super) fn run_with_callback_tail(
    args: &RunArgs,
    config: &QualityLabConfig,
    ctx: &Ctx,
    callback_tail: CallbackTailRunner<'_>,
) -> Result<()> {
    let (profile, tools) = selection(args, config)?;
    let revision = workspace::git_text(&ctx.root, &["rev-parse", "HEAD"], "resolve Git revision")?;
    let revision_dir = ctx.root.join(&config.output_dir).join(&revision);

    let profile_started = Instant::now();
    let profile_budget = Duration::from_secs(config.profiles.get(profile).timeout_secs);
    if profile == Profile::AudioCallbackTails {
        return run_callback_tail_profile(
            ctx,
            &revision_dir,
            &revision,
            profile_budget,
            callback_tail,
        );
    }
    fs::create_dir_all(&revision_dir).with_context(|| {
        format!(
            "create Quality Lab revision output: {}",
            revision_dir.display()
        )
    })?;
    let options = AdapterOptions {
        lcov: args.lcov.as_deref(),
        baseline: args.baseline.as_deref(),
    };
    let run_context = ToolRunContext {
        profile,
        config,
        workspace_root: &ctx.root,
        revision_dir: &revision_dir,
        revision: &revision,
        options: &options,
    };
    let mut manifests = Vec::with_capacity(tools.len());
    for tool in tools {
        let remaining = profile_budget.saturating_sub(profile_started.elapsed());
        if remaining.is_zero() {
            let tool_dir = revision_dir.join(tool.to_string());
            workspace::reset_directory(&tool_dir)?;
            manifests.push(finish_manifest(
                &tool_dir,
                error_manifest(
                    &revision,
                    profile,
                    tool,
                    &config.tools.get(tool).version,
                    "profile time budget exhausted before tool started",
                ),
            )?);
            continue;
        }
        manifests.push(run_tool(&run_context, tool, remaining)?);
    }

    let paths = report::write(&revision_dir, &revision, profile, &manifests)?;
    for manifest in &manifests {
        println!("{}: {}", manifest.tool, manifest.status);
    }
    println!("Quality Lab JSON: {}", paths.json.display());
    println!("Quality Lab report: {}", paths.markdown.display());

    if should_fail(profile, manifests.iter().map(|manifest| manifest.status)) {
        bail!(
            "Quality Lab {profile} profile failed; see {}",
            paths.markdown.display()
        );
    }
    Ok(())
}

fn run_callback_tail_profile(
    ctx: &Ctx,
    revision_dir: &Path,
    revision: &str,
    budget: Duration,
    callback_tail: CallbackTailRunner<'_>,
) -> Result<()> {
    io::ensure_real_dir_within(&ctx.root, revision_dir, "Quality Lab revision output")?;
    let profile_dir = revision_dir.join(Profile::AudioCallbackTails.to_string());
    io::ensure_real_dir_within(
        revision_dir,
        &profile_dir,
        "Quality Lab callback-tail profile output",
    )?;
    report::validate_callback_tail_targets(revision_dir)?;
    let (outcome, publish_lock) = callback_tail(&ctx.root, &profile_dir, revision, budget)?;
    let (attempt_id, status, duration_ms, note) = match outcome {
        LabProfileOutcome::Pass {
            attempt_id,
            duration_ms,
            note,
        } => (attempt_id, Status::Clean, duration_ms, note),
        LabProfileOutcome::Fail {
            attempt_id,
            duration_ms,
            note,
        } => (attempt_id, Status::Findings, duration_ms, Some(note)),
        LabProfileOutcome::Unavailable {
            attempt_id,
            duration_ms,
            note,
        } => (attempt_id, Status::Unavailable, duration_ms, Some(note)),
        _ => bail!("unexpected callback-tail outcome"),
    };
    let paths = report::write_callback_tail(
        revision_dir,
        &report::CallbackTailSummary {
            revision,
            attempt_id: &attempt_id,
            status,
            duration_ms,
            note: note.as_deref(),
        },
    )?;
    drop(publish_lock);
    println!(
        "native-usdt-dtrace: {status}\nQuality Lab JSON: {}\nQuality Lab report: {}",
        paths.json.display(),
        paths.markdown.display()
    );
    if should_fail(Profile::AudioCallbackTails, [status]) {
        bail!(
            "Quality Lab audio-callback-tails profile failed ({status}); see {}",
            paths.markdown.display()
        );
    }
    Ok(())
}

fn selection(args: &RunArgs, config: &QualityLabConfig) -> Result<(Profile, Vec<Tool>)> {
    if let Some(profile) = args.target.profile() {
        return Ok((profile, config.profiles.get(profile).tools.clone()));
    }
    let tool = args
        .target
        .tool()
        .ok_or_else(|| anyhow!("Quality Lab target has neither a profile nor a tool"))?;
    let profile = if tool == Tool::CargoCrap {
        Profile::Coverage
    } else {
        Profile::Manual
    };
    Ok((profile, vec![tool]))
}

fn should_fail(profile: Profile, statuses: impl IntoIterator<Item = Status>) -> bool {
    statuses.into_iter().any(|status| {
        status == Status::ToolError
            || status == Status::Unavailable
            || (matches!(profile, Profile::Coverage | Profile::AudioCallbackTails)
                && status == Status::Findings)
    })
}

#[cfg(test)]
mod tests {
    use std::{
        sync::{Arc, Barrier},
        thread,
    };

    use kithara_devtools_context::{consts as context_consts, lock::FileLock};
    use tempfile::tempdir;

    use super::*;

    #[test]
    fn coverage_findings_gate_but_scheduled_findings_are_advisory() {
        assert!(should_fail(Profile::Coverage, [Status::Findings]));
        assert!(!should_fail(Profile::Scheduled, [Status::Findings]));
        assert!(!should_fail(Profile::Manual, [Status::Skipped]));
        assert!(should_fail(Profile::Manual, [Status::ToolError]));
        assert!(should_fail(Profile::AudioCallbackTails, [Status::Findings]));
        assert!(should_fail(
            Profile::AudioCallbackTails,
            [Status::Unavailable]
        ));
        assert!(!should_fail(Profile::AudioCallbackTails, [Status::Clean]));
    }

    #[test]
    fn callback_tail_profile_preserves_prior_attempts_and_fails_when_unavailable() {
        let dir = tempdir().expect("tempdir");
        let cfg = kithara_devtools_context::common::project::ProjectConfig::default();
        let ctx = Ctx::new(dir.path().to_path_buf(), cfg);
        let rev_dir = dir.path().join("target/quality-lab/deadbeef");
        let profile_dir = rev_dir.join("audio-callback-tails");
        fs::create_dir_all(&profile_dir).expect("profile dir");
        fs::write(profile_dir.join("prior-attempt.json"), "{}").expect("prior");
        let stub = |_: &Path, out: &Path, _: &str, _: Duration| {
            let lock = io::lock_publication(
                out,
                context_consts::CALLBACK_TAIL_PUBLISH_LOCK,
                "callback-tail publication",
            )?;
            Ok((
                LabProfileOutcome::Unavailable {
                    attempt_id: "attempt-1".into(),
                    duration_ms: 5,
                    note: "dtrace unavailable".into(),
                },
                lock,
            ))
        };
        assert!(
            run_callback_tail_profile(&ctx, &rev_dir, "deadbeef", Duration::from_secs(10), &stub)
                .is_err()
        );
        assert!(profile_dir.join("prior-attempt.json").is_file());
        let summary_path = rev_dir.join("audio-callback-tails-summary.json");
        assert!(summary_path.is_file());
        let summary: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(summary_path).expect("summary"))
                .expect("summary json");
        assert_eq!(summary["attempt_id"], "attempt-1");
    }

    fn publish_test_attempt(out: &Path, idx: u64) -> Result<(LabProfileOutcome, FileLock)> {
        let lock = io::lock_publication(
            out,
            context_consts::CALLBACK_TAIL_PUBLISH_LOCK,
            "callback-tail publication",
        )?;
        let native_path = out.join("report.json");
        if native_path.exists() {
            let summary_path = out
                .parent()
                .expect("profile_dir has rev_dir parent")
                .join("audio-callback-tails-summary.json");
            let prev_native: serde_json::Value =
                serde_json::from_str(&fs::read_to_string(&native_path).expect("prev native"))
                    .expect("prev native json");
            let prev_summary: serde_json::Value = serde_json::from_str(
                &fs::read_to_string(&summary_path)
                    .expect("prev summary must exist before lock release"),
            )
            .expect("prev summary json");
            assert_eq!(prev_native["attempt_id"], prev_summary["attempt_id"]);
        }

        let attempt_id = format!("attempt-{idx}");
        let duration_ms = idx * 100;
        let note = format!("attempt-note-{idx}");
        let is_pass = idx.is_multiple_of(2);
        let expected_status = if is_pass { "clean" } else { "findings" };
        let payload = serde_json::json!({
            "attempt_id": attempt_id,
            "expected_status": expected_status,
            "duration_ms": duration_ms,
            "note": note,
        });
        let json = serde_json::to_vec_pretty(&payload).expect("serialize payload");
        let line = serde_json::to_string(&payload).expect("serialize line");
        let md = format!("# Callback Tail\n\n- Attempt: `{attempt_id}`\n");
        let attempt_dir = out.join(&attempt_id);
        fs::create_dir(&attempt_dir).expect("create attempt dir");
        for dir in [attempt_dir.as_path(), out] {
            io::atomic_write(&dir.join("report.json"), &json)?;
            io::atomic_write(&dir.join("report.md"), md.as_bytes())?;
        }
        io::append_line_synced(&out.join("attempts.jsonl"), &line)?;

        let outcome = if is_pass {
            LabProfileOutcome::Pass {
                attempt_id,
                duration_ms,
                note: Some(note),
            }
        } else {
            LabProfileOutcome::Fail {
                attempt_id,
                duration_ms,
                note,
            }
        };
        Ok((outcome, lock))
    }

    #[test]
    fn concurrent_callback_tail_runs_keep_native_report_and_summary_bound_to_same_attempt() {
        let dir = tempdir().expect("tempdir");
        let cfg = kithara_devtools_context::common::project::ProjectConfig::default();
        let rev_dir = dir.path().join("target/quality-lab/deadbeef");
        let profile_dir = rev_dir.join("audio-callback-tails");
        fs::create_dir_all(&profile_dir).expect("profile dir");
        let barrier = Arc::new(Barrier::new(6));

        let handles: Vec<_> = (1_u64..=6)
            .map(|idx| {
                let root = dir.path().to_path_buf();
                let cfg = cfg.clone();
                let rev_dir = rev_dir.clone();
                let barrier = Arc::clone(&barrier);
                thread::spawn(move || {
                    let ctx = Ctx::new(root, cfg);
                    let runner = |_: &Path, out: &Path, _: &str, _: Duration| {
                        barrier.wait();
                        publish_test_attempt(out, idx)
                    };
                    (
                        idx,
                        run_callback_tail_profile(
                            &ctx,
                            &rev_dir,
                            "deadbeef",
                            Duration::from_secs(10),
                            &runner,
                        ),
                    )
                })
            })
            .collect();

        for handle in handles {
            let (idx, res) = handle.join().expect("join");
            assert_eq!(
                res.is_ok(),
                idx.is_multiple_of(2),
                "unexpected result for {idx}: {res:?}"
            );
        }

        let native: serde_json::Value = serde_json::from_str(
            &fs::read_to_string(profile_dir.join("report.json")).expect("native report.json"),
        )
        .expect("parse native report.json");
        let native_md =
            fs::read_to_string(profile_dir.join("report.md")).expect("native report.md");
        let summary: serde_json::Value = serde_json::from_str(
            &fs::read_to_string(rev_dir.join("audio-callback-tails-summary.json"))
                .expect("summary.json"),
        )
        .expect("parse summary.json");
        let summary_md = fs::read_to_string(rev_dir.join("audio-callback-tails-summary.md"))
            .expect("summary.md");

        let attempt_id = native["attempt_id"].as_str().expect("native attempt_id");
        let expected_status = native["expected_status"]
            .as_str()
            .expect("native expected_status");
        let duration_ms = native["duration_ms"].as_u64().expect("native duration_ms");
        let note = native["note"].as_str().expect("native note");

        assert!(native_md.contains(attempt_id));
        assert_eq!(summary["attempt_id"], attempt_id);
        assert_eq!(summary["status"], expected_status);
        assert_eq!(summary["duration_ms"], duration_ms);
        assert_eq!(summary["note"], note);
        assert!(summary_md.contains(&format!("- Attempt: `{attempt_id}`")));
        assert!(summary_md.contains(&format!("| {expected_status} | {duration_ms} | {note} |")));

        let ledger =
            fs::read_to_string(profile_dir.join("attempts.jsonl")).expect("attempts ledger");
        let ledger_ids: Vec<String> = ledger
            .lines()
            .map(|line| {
                serde_json::from_str::<serde_json::Value>(line).expect("ledger json")["attempt_id"]
                    .as_str()
                    .expect("ledger attempt_id")
                    .to_owned()
            })
            .collect();
        assert_eq!(ledger_ids.len(), 6);
        assert_eq!(ledger_ids.last().map(String::as_str), Some(attempt_id));
        let mut sorted = ledger_ids;
        sorted.sort();
        assert_eq!(
            sorted,
            vec![
                "attempt-1",
                "attempt-2",
                "attempt-3",
                "attempt-4",
                "attempt-5",
                "attempt-6",
            ]
        );
    }

    #[cfg(unix)]
    mod native {
        use std::os::unix::fs::symlink;

        use super::*;

        #[test]
        fn callback_tail_profile_rejects_symlinked_output_paths() {
            let dir = tempdir().expect("tempdir");
            let cfg = kithara_devtools_context::common::project::ProjectConfig::default();
            let ctx = Ctx::new(dir.path().to_path_buf(), cfg);
            let rev_dir = dir.path().join("target/quality-lab/deadbeef");
            fs::create_dir_all(&rev_dir).expect("rev dir");
            let outside = dir.path().join("outside");
            fs::create_dir(&outside).expect("outside");
            symlink(&outside, rev_dir.join("audio-callback-tails")).expect("symlink profile");

            let stub = |_: &Path, _: &Path, _: &str, _: Duration| {
                panic!("runner must not execute into symlinked output directory");
            };
            assert!(
                run_callback_tail_profile(
                    &ctx,
                    &rev_dir,
                    "deadbeef",
                    Duration::from_secs(10),
                    &stub
                )
                .is_err()
            );
            assert!(!rev_dir.join("audio-callback-tails-summary.json").exists());

            let outside_summary = outside.join("summary.json");
            fs::write(&outside_summary, "keep").expect("outside summary");
            let sym_rev = dir.path().join("target/quality-lab/cafebabe");
            fs::create_dir_all(&sym_rev).expect("sym_rev");
            symlink(
                &outside_summary,
                sym_rev.join("audio-callback-tails-summary.json"),
            )
            .expect("symlink summary");
            assert!(
                run_callback_tail_profile(
                    &ctx,
                    &sym_rev,
                    "cafebabe",
                    Duration::from_secs(10),
                    &stub
                )
                .is_err()
            );
            assert_eq!(fs::read_to_string(&outside_summary).expect("read"), "keep");
        }
    }
}
