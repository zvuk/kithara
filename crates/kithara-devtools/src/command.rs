use std::{path::Path, time::Duration};

use kithara_devtools_context::lock::FileLock;

#[cfg(feature = "lint")]
use super::audit;
#[cfg(feature = "lint")]
use super::lint;
#[cfg(feature = "viz")]
use super::viz;
use super::{
    Ctx, ast_grep, audit_clippy, ci_report, clippy, format, health, init, manifest, orphans, perf,
    perf_compare, powerset, quality, scope, semver, similarity, stress, test, typos,
};

#[derive(Debug, clap::Subcommand)]
pub enum CoreCommand {
    /// Scaffold the workspace tooling config and lint baselines.
    Init(init::InitArgs),
    #[cfg(feature = "lint")]
    /// Run the scoped formatter, lint, typo, similarity, and orphan audit.
    Audit(audit::AuditArgs),
    /// Format Rust, manifests, TOML, JSON, and Markdown through project tooling.
    Format(format::FormatArgs),
    /// Thin wrapper around `ast-grep scan` that bakes in the policy filter list.
    AstGrep(ast_grep::AstGrepArgs),
    /// Opt-in, non-gating Clippy sweep for extended advisory lints.
    AuditClippy(audit_clippy::AuditClippyArgs),
    /// Thin wrapper around `typos` that pins the workspace config.
    Typos(typos::TyposArgs),
    /// Workspace or lane-scoped `cargo check` gate.
    Check(clippy::CheckArgs),
    /// Workspace or lane-scoped Clippy gate, cached the way the machine it runs on wants.
    Clippy(clippy::ClippyArgs),
    /// Analyze structural and behavioral similarity, then run similarity-rs.
    Similarity(similarity::SimilarityArgs),
    /// Cargo manifest hygiene checks.
    Manifest(manifest::ManifestArgs),
    /// Per-package `cargo modules orphans` with `--cfg-test`.
    Orphans(orphans::OrphansArgs),
    #[cfg(feature = "lint")]
    /// Workspace linters: arch, style, idioms (run all, or one via subcommand).
    Lint(lint::LintArgs),
    /// Compare perf results.
    PerfCompare(perf_compare::PerfCompareArgs),
    /// Check every feature combination the workspace admits.
    Powerset(powerset::PowersetArgs),
    /// Test-suite performance measurement pipeline (matrix/slow/profile/report/trace).
    Perf(perf::PerfArgs),
    /// Code quality checks.
    Quality {
        #[command(subcommand)]
        command: quality::QualityCommand,
    },
    /// Translate scope tokens to tool-specific flags (used by `just ci audit`).
    Scope(scope::ScopeArgs),
    /// Compare the workspace's public surface against a baseline revision.
    Semver(semver::SemverArgs),
    /// Run workspace tests through `cargo nextest`.
    Test(test::TestArgs),
    /// Compare nextest test identities across a package split.
    TestCensus(test::CensusArgs),
    /// Execute or independently verify a repeated-test evidence run.
    Stress {
        #[command(subcommand)]
        command: stress::StressCommand,
    },
    /// Comprehensive workspace health check with markdown report.
    Health(health::HealthArgs),
    /// Render one consolidated report from a run's quality artifacts.
    CiReport(ci_report::CiReportArgs),
    #[cfg(feature = "viz")]
    /// Build architecture views from shared source and runtime evidence.
    Viz(viz::VizArgs),
}

/// Runs a core xtask command.
///
/// # Errors
///
/// Returns an error when the selected command fails.
pub fn run(cmd: &CoreCommand, ctx: &Ctx) -> anyhow::Result<()> {
    run_with_plugins(cmd, ctx, &crate::PluginRegistry::default())
}

/// Run a core command with explicitly registered project policy.
///
/// # Errors
/// Returns the selected command's error.
pub fn run_with_plugins(
    cmd: &CoreCommand,
    ctx: &Ctx,
    plugins: &crate::PluginRegistry,
) -> anyhow::Result<()> {
    match cmd {
        CoreCommand::Init(args) => init::run(args, ctx),
        #[cfg(feature = "lint")]
        CoreCommand::Audit(args) => audit::run(args, ctx, plugins),
        CoreCommand::Format(args) => format::run(args, ctx),
        CoreCommand::AstGrep(args) => ast_grep::run(args, ctx),
        CoreCommand::AuditClippy(args) => audit_clippy::run(args, ctx, plugins.apple_cfg_targets()),
        CoreCommand::Typos(args) => typos::run(args, ctx),
        CoreCommand::Check(args) => clippy::run_check(args, ctx),
        CoreCommand::Clippy(args) => clippy::run(args, ctx, plugins.apple_cfg_targets()),
        CoreCommand::Similarity(args) => similarity::run(args, ctx),
        CoreCommand::Manifest(args) => manifest::run(args, ctx),
        CoreCommand::Orphans(args) => orphans::run(args, ctx),
        #[cfg(feature = "lint")]
        CoreCommand::Lint(args) => lint::run_with_plugins(args, ctx, plugins),
        CoreCommand::PerfCompare(args) => perf_compare::run(args),
        CoreCommand::Powerset(args) => powerset::run(args, ctx),
        CoreCommand::Perf(args) => perf::run(args, ctx),
        CoreCommand::Quality { command } => {
            quality::run_with_callback_tail(command, ctx, &run_callback_tail_profile)
        }
        CoreCommand::Scope(args) => scope::run(args),
        CoreCommand::Semver(args) => semver::run(args, ctx),
        CoreCommand::Test(args) => test::run(args, ctx, plugins.test_targets()),
        CoreCommand::TestCensus(args) => test::census(args),
        CoreCommand::Stress { command } => stress::run_command(command, ctx),
        CoreCommand::Health(args) => health::run(args, ctx),
        CoreCommand::CiReport(args) => ci_report::run(args, ctx),
        #[cfg(feature = "viz")]
        CoreCommand::Viz(args) => viz::run(args, ctx),
    }
}

fn run_callback_tail_profile(
    root: &Path,
    out: &Path,
    rev: &str,
    timeout: Duration,
) -> anyhow::Result<(quality::lab::LabProfileOutcome, FileLock)> {
    let (outcome, publish_lock) = perf::callback_tail::run_lab_profile(root, out, rev, timeout)?;
    let mapped = match outcome {
        perf::callback_tail::LabProfileOutcome::Pass {
            attempt_id,
            duration_ms,
            note,
        } => quality::lab::LabProfileOutcome::Pass {
            attempt_id,
            duration_ms,
            note,
        },
        perf::callback_tail::LabProfileOutcome::Fail {
            attempt_id,
            duration_ms,
            note,
        } => quality::lab::LabProfileOutcome::Fail {
            attempt_id,
            duration_ms,
            note,
        },
        perf::callback_tail::LabProfileOutcome::Unavailable {
            attempt_id,
            duration_ms,
            note,
        } => quality::lab::LabProfileOutcome::Unavailable {
            attempt_id,
            duration_ms,
            note,
        },
        _ => anyhow::bail!("unexpected callback-tail outcome"),
    };
    Ok((mapped, publish_lock))
}
