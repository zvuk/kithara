use std::{
    fs,
    path::Path,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, anyhow, bail};
use kithara_devtools_context::{Ctx, io};

use super::{
    adapter::AdapterOptions,
    cli::RunArgs,
    config::QualityLabConfig,
    execution::{ToolRunContext, error_manifest, finish_manifest, run_tool},
    manifest::{CallbackTailRunner, LabProfileOutcome, Profile, Status, Tool},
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
    let (status, duration_ms, note) =
        match callback_tail(&ctx.root, &profile_dir, revision, budget)? {
            LabProfileOutcome::Pass { duration_ms, note } => (Status::Clean, duration_ms, note),
            LabProfileOutcome::Fail { duration_ms, note } => {
                (Status::Findings, duration_ms, Some(note))
            }
            LabProfileOutcome::Unavailable { duration_ms, note } => {
                (Status::Unavailable, duration_ms, Some(note))
            }
        };
    let paths =
        report::write_callback_tail(revision_dir, revision, status, duration_ms, note.as_deref())?;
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
        let stub = |_: &Path, _: &Path, _: &str, _: Duration| {
            Ok(LabProfileOutcome::Unavailable {
                duration_ms: 5,
                note: "dtrace unavailable".into(),
            })
        };
        assert!(
            run_callback_tail_profile(&ctx, &rev_dir, "deadbeef", Duration::from_secs(10), &stub)
                .is_err()
        );
        assert!(profile_dir.join("prior-attempt.json").is_file());
        assert!(rev_dir.join("audio-callback-tails-summary.json").is_file());
    }

    #[cfg(unix)]
    #[test]
    fn callback_tail_profile_rejects_symlinked_output_paths() {
        let dir = tempdir().expect("tempdir");
        let cfg = kithara_devtools_context::common::project::ProjectConfig::default();
        let ctx = Ctx::new(dir.path().to_path_buf(), cfg);
        let rev_dir = dir.path().join("target/quality-lab/deadbeef");
        fs::create_dir_all(&rev_dir).expect("rev dir");
        let outside = dir.path().join("outside");
        fs::create_dir(&outside).expect("outside");
        std::os::unix::fs::symlink(&outside, rev_dir.join("audio-callback-tails"))
            .expect("symlink profile");

        let stub = |_: &Path, _: &Path, _: &str, _: Duration| {
            panic!("runner must not execute into symlinked output directory");
        };
        assert!(
            run_callback_tail_profile(&ctx, &rev_dir, "deadbeef", Duration::from_secs(10), &stub)
                .is_err()
        );
        assert!(!rev_dir.join("audio-callback-tails-summary.json").exists());
    }
}
