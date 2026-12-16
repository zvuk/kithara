use std::{
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::Result;
use clap::{Args, Subcommand, ValueEnum};
use kithara_devtools_context::{
    Ctx, callback_tail::LabProfileOutcome, consts as context_consts, io, lock::FileLock,
};

use super::{
    config::QualityLabConfig,
    manifest::{CallbackTailRunner, Profile, Tool},
    orchestrator,
};

#[derive(Debug, Subcommand)]
pub enum LabCommand {
    /// List configured Quality Lab profiles and tools.
    List,
    /// Run a profile or one analyzer.
    Run(RunArgs),
}

#[derive(Debug, Args)]
pub struct RunArgs {
    /// Absolute cargo-crap JSON report from a successful production run.
    #[arg(long, requires = "lcov")]
    pub(super) baseline: Option<PathBuf>,
    /// LCOV input for the cargo-crap coverage profile.
    #[arg(long)]
    pub(super) lcov: Option<PathBuf>,
    #[arg(value_enum)]
    pub(super) target: RunTarget,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
pub(super) enum RunTarget {
    Coverage,
    Scheduled,
    Manual,
    AudioCallbackTails,
    CargoCrap,
    Cha,
    Rustqual,
    CargoDupes,
    Pmat,
}

impl RunTarget {
    pub(super) const fn profile(self) -> Option<Profile> {
        match self {
            Self::Coverage => Some(Profile::Coverage),
            Self::Scheduled => Some(Profile::Scheduled),
            Self::Manual => Some(Profile::Manual),
            Self::AudioCallbackTails => Some(Profile::AudioCallbackTails),
            Self::CargoCrap | Self::Cha | Self::Rustqual | Self::CargoDupes | Self::Pmat => None,
        }
    }

    pub(super) const fn tool(self) -> Option<Tool> {
        match self {
            Self::CargoCrap => Some(Tool::CargoCrap),
            Self::Cha => Some(Tool::Cha),
            Self::Rustqual => Some(Tool::Rustqual),
            Self::CargoDupes => Some(Tool::CargoDupes),
            Self::Pmat => Some(Tool::Pmat),
            Self::Coverage | Self::Scheduled | Self::Manual | Self::AudioCallbackTails => None,
        }
    }
}

/// Runs a configured heavyweight analysis profile or prints its policy.
///
/// # Errors
///
/// Returns an error when configuration is invalid, a required analyzer cannot
/// run, a native report is malformed, or a gating profile finds a regression.
pub fn run(command: &LabCommand, ctx: &Ctx) -> Result<()> {
    run_with_callback_tail(command, ctx, &unwired_callback_tail)
}

pub(crate) fn unwired_callback_tail(
    _root: &Path,
    out: &Path,
    _rev: &str,
    _timeout: Duration,
) -> Result<(LabProfileOutcome, FileLock)> {
    let lock = io::lock_publication(
        out,
        context_consts::CALLBACK_TAIL_PUBLISH_LOCK,
        "callback-tail publication",
    )?;
    Ok((
        LabProfileOutcome::Unavailable {
            attempt_id: "unwired".to_owned(),
            duration_ms: 0,
            note: "callback-tail runner not wired".to_owned(),
        },
        lock,
    ))
}

/// Runs a Quality Lab command using an injected `audio-callback-tails` runner.
///
/// # Errors
///
/// Returns an error when configuration is invalid, collection is unavailable,
/// or a gating profile reports findings.
pub fn run_with_callback_tail(
    command: &LabCommand,
    ctx: &Ctx,
    callback_tail: CallbackTailRunner<'_>,
) -> Result<()> {
    let config = QualityLabConfig::load(&ctx.root)?;
    match command {
        LabCommand::List => {
            print_config(&config);
            Ok(())
        }
        LabCommand::Run(args) => {
            orchestrator::run_with_callback_tail(args, &config, ctx, callback_tail)
        }
    }
}

fn print_config(config: &QualityLabConfig) {
    println!("Quality Lab profiles:");
    for profile in [
        Profile::Coverage,
        Profile::Scheduled,
        Profile::Manual,
        Profile::AudioCallbackTails,
    ] {
        let profile_cfg = config.profiles.get(profile);
        let summary = if profile_cfg.tools.is_empty() {
            "native USDT/DTrace collector".to_owned()
        } else {
            profile_cfg
                .tools
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(", ")
        };
        println!(
            "  {profile}: {summary} (budget: {}s)",
            profile_cfg.timeout_secs
        );
    }
    println!("Pinned tools:");
    for tool in Tool::ALL {
        let tool_config = config.tools.get(tool);
        println!(
            "  {tool} {} (timeout: {}s)",
            tool_config.version, tool_config.timeout_secs
        );
    }
}
