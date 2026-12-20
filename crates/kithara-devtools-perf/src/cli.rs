use std::{
    num::NonZeroUsize,
    path::PathBuf,
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result};
use clap::{Args, Subcommand};
use kithara_devtools_context::Ctx;

use crate::{
    evidence, lanes::RunPaths, matrix, matrix::MatrixParams, profile, profile::ProfileParams,
    report, slow, trace, trace::TraceParams,
};

#[derive(Debug, Args)]
pub struct PerfArgs {
    #[command(subcommand)]
    command: PerfCommand,
}

#[derive(Debug, Subcommand)]
enum PerfCommand {
    /// Build, select or dispatch workspace Criterion benchmarks.
    Bench(super::bench::BenchArgs),
    /// Callback-tail USDT/DTrace collector and verdict controls.
    CallbackTail(super::callback_tail::CallbackTailArgs),
    /// Run the full suite across feature lanes, saving `JUnit` + metadata.
    Matrix(MatrixCli),
    /// Profile every slow-list test in isolation under samply.
    Profile(ProfileCli),
    /// Render merged slow/profile report markdown.
    Report(ReportCli),
    /// Aggregate matrix `JUnit` data into `slow.json` / `slow.md`.
    Slow(SlowCli),
    /// Record one test under Instruments Time Profiler.
    Trace(TraceCli),
}

#[derive(Debug, Args)]
struct MatrixCli {
    /// Test lane whose complete selection is measured.
    #[arg(long)]
    suite_lane: Option<String>,
    /// Nextest policy used for the measurement and its inventory.
    #[arg(long)]
    profile: Option<String>,
    /// Enable the lane's blocking checks, as in the native CI gates.
    #[arg(long)]
    no_block: bool,
    /// Additional Cargo features recorded in the measured runner.
    #[arg(long, value_delimiter = ',')]
    features: Vec<String>,
    /// Identifier for this measurement run; default: run-<unix-secs>.
    #[arg(long)]
    run_id: Option<String>,
    /// Root directory for measurement data (outside the repo).
    #[arg(long)]
    data_dir: PathBuf,
    /// Root for per-lane `CARGO_TARGET_DIRs`.
    #[arg(long)]
    target_root: PathBuf,
    /// Extra args passed through to `cargo nextest run`.
    #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
    extra: Vec<String>,
    /// Lane subset (repeatable); default: all configured lanes.
    #[arg(long = "lane")]
    lanes: Vec<String>,
    /// Full-suite repetitions per lane.
    #[arg(long, default_value_t = 3)]
    repeats: u32,
}

#[derive(Debug, Args)]
struct SlowCli {
    #[arg(long)]
    data_dir: PathBuf,
    #[arg(long)]
    run_id: String,
    /// Slow threshold in milliseconds.
    #[arg(long, default_value_t = 1000.0)]
    threshold_ms: f64,
    /// Fail if any selected measurement reaches the threshold or evidence is incomplete.
    #[arg(long)]
    check: bool,
}

#[derive(Debug, Args)]
struct ProfileCli {
    /// Lane whose build/list is used for binaries (default: perf primary lane).
    #[arg(long)]
    lane: Option<String>,
    /// Profile only the first N slow tests (pilot use).
    #[arg(long)]
    limit: Option<NonZeroUsize>,
    #[arg(long)]
    data_dir: PathBuf,
    #[arg(long)]
    target_root: PathBuf,
    #[arg(long)]
    run_id: String,
    /// Kill a profiled test after this many seconds.
    #[arg(long, default_value_t = 180)]
    timeout_secs: u64,
}

#[derive(Debug, Args)]
struct ReportCli {
    /// Lane whose isolated profiles are read (default: perf primary lane).
    #[arg(long)]
    lane: Option<String>,
    #[arg(long)]
    data_dir: PathBuf,
    #[arg(long)]
    run_id: String,
}

#[derive(Debug, Args)]
struct TraceCli {
    #[arg(long)]
    data_dir: PathBuf,
    #[arg(long)]
    target_root: PathBuf,
    #[arg(long)]
    lane: String,
    #[arg(long)]
    run_id: String,
    #[arg(long)]
    suite: String,
    #[arg(long)]
    test: String,
}

/// Run a performance command.
///
/// # Errors
///
/// Returns an error if the selected subcommand fails.
pub fn run(args: &PerfArgs, ctx: &Ctx) -> Result<()> {
    match &args.command {
        PerfCommand::Bench(args) => super::bench::run(args, ctx),
        PerfCommand::CallbackTail(args) => super::callback_tail::run(args, &ctx.root),
        PerfCommand::Matrix(cli) => {
            let run_id = match &cli.run_id {
                Some(id) => id.clone(),
                None => default_run_id()?,
            };
            let params = MatrixParams {
                suite_lane: cli.suite_lane.clone(),
                profile: cli.profile.clone(),
                no_block: cli.no_block,
                features: cli.features.clone(),
                run_id,
                data_dir: cli.data_dir.clone(),
                target_root: cli.target_root.clone(),
                repeats: cli.repeats,
                lanes: cli.lanes.clone(),
                extra: cli.extra.clone(),
            };
            matrix::run(&params, &ctx.config, &ctx.root)
        }
        PerfCommand::Profile(cli) => {
            let data_dir = ctx.root.join(&cli.data_dir);
            let lane = match &cli.lane {
                Some(lane) => lane.clone(),
                None => {
                    evidence::read_plan(&RunPaths::new(&data_dir, &cli.run_id), &cli.run_id)?
                        .primary_lane
                }
            };
            let params = ProfileParams {
                lane,
                data_dir,
                run_id: cli.run_id.clone(),
                target_root: ctx.root.join(&cli.target_root),
                timeout_secs: cli.timeout_secs,
                limit: cli.limit,
            };
            profile::run(&params, &ctx.config, &ctx.root)
        }
        PerfCommand::Report(cli) => {
            let data_dir = ctx.root.join(&cli.data_dir);
            let lane = match &cli.lane {
                Some(lane) => lane.clone(),
                None => {
                    evidence::read_plan(&RunPaths::new(&data_dir, &cli.run_id), &cli.run_id)
                        .context("cannot resolve primary report lane; specify --lane to invalidate a known report")?
                        .primary_lane
                }
            };
            report::run(&ctx.config, &data_dir, &cli.run_id, &lane)
        }
        PerfCommand::Slow(cli) => slow::run(
            &ctx.root.join(&cli.data_dir),
            &cli.run_id,
            cli.threshold_ms,
            cli.check,
        ),
        PerfCommand::Trace(cli) => {
            let params = TraceParams {
                data_dir: cli.data_dir.clone(),
                run_id: cli.run_id.clone(),
                target_root: cli.target_root.clone(),
                lane: cli.lane.clone(),
                suite: cli.suite.clone(),
                test: cli.test.clone(),
            };
            trace::run(&params, &ctx.config)
        }
    }
}

fn default_run_id() -> Result<String> {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .context("clock before epoch")?
        .as_secs();
    Ok(format!("run-{secs}"))
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroUsize;

    use clap::Parser;

    use super::*;

    #[derive(Parser)]
    struct Cli {
        #[command(flatten)]
        args: PerfArgs,
    }

    fn parse_profile(limit: Option<&str>) -> clap::error::Result<ProfileCli> {
        let mut args = vec![
            "perf",
            "profile",
            "--data-dir",
            "fixture-data",
            "--target-root",
            "fixture-target",
            "--run-id",
            "fixture-run",
        ];
        if let Some(limit) = limit {
            args.push("--limit");
            args.push(limit);
        }
        let PerfCommand::Profile(cli) = Cli::try_parse_from(args)?.args.command else {
            panic!("profile argv selects the profile command");
        };
        Ok(cli)
    }

    #[test]
    fn profile_limit_zero_rejects_before_run() {
        let error = parse_profile(Some("0")).expect_err("zero profile limit");
        assert_eq!(error.kind(), clap::error::ErrorKind::ValueValidation);
    }

    #[test]
    fn profile_limit_positive_accepts() {
        let cli = parse_profile(Some("3")).expect("positive profile limit");
        assert_eq!(cli.limit, NonZeroUsize::new(3));
    }

    #[test]
    fn profile_limit_omitted_is_unlimited() {
        let cli = parse_profile(None).expect("omitted profile limit");
        assert_eq!(cli.limit, None);
    }
}
