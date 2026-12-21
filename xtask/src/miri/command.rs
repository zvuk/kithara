use std::{collections::BTreeSet, path::Path, process::Command};

use anyhow::{Context, Result, ensure};
use clap::Args;
use kithara_devtools::{Ctx, util::nightly_toolchain, verdict::ChildFailure};
use tracing::info;

use super::selection;
use crate::config::KitharaExt;

#[derive(Debug, Args)]
pub(crate) struct MiriArgs {
    /// Check package ownership of every Miri-marked test without running Miri.
    #[arg(long)]
    check: bool,
    /// Arguments forwarded unchanged to Miri's nextest runner.
    #[arg(last = true)]
    args: Vec<String>,
}

fn packages(ctx: &Ctx) -> Result<Vec<String>> {
    let ext = KitharaExt::from_ctx(ctx)?;
    let lane = ext
        .ci
        .lanes
        .get("deep-miri")
        .context("missing deep-miri lane")?;
    let packages = &lane.test_packages;
    ensure!(
        !packages.is_empty(),
        "deep-miri.test_packages must not be empty"
    );
    ensure!(
        packages.iter().collect::<BTreeSet<_>>().len() == packages.len(),
        "deep-miri.test_packages contains duplicates"
    );
    for package in packages {
        ensure!(
            ctx.metadata()?
                .workspace_packages()
                .iter()
                .any(|p| p.name.as_str() == package.as_str()),
            "deep-miri.test_packages names unknown package `{package}`"
        );
    }
    Ok(packages.clone())
}

pub(crate) fn check(ctx: &Ctx) -> Result<()> {
    selection::check(ctx, &packages(ctx)?)
}

pub(crate) fn run(args: &MiriArgs, ctx: &Ctx) -> Result<()> {
    if args.check {
        ensure!(
            args.args.is_empty(),
            "--check does not accept runner arguments"
        );
        return check(ctx);
    }
    let mut command = build_command(
        ctx.config.tools.program("cargo"),
        &ctx.root,
        &nightly_toolchain(),
        &packages(ctx)?,
        &args.args,
    );
    info!(?command, "running the declared Miri selection");
    let status = command.status().context("run Miri nextest")?;
    if !status.success() {
        return Err(ChildFailure::inherited(
            "Miri nextest".to_owned(),
            status.code(),
        ));
    }
    Ok(())
}

fn build_command(
    program: &str,
    root: &Path,
    toolchain: &str,
    packages: &[String],
    args: &[String],
) -> Command {
    let mut command = Command::new(program);
    command
        .current_dir(root)
        .env("MIRIFLAGS", "-Zmiri-disable-isolation")
        .arg(format!("+{toolchain}"))
        .args([
            "miri", "nextest", "run", "--profile", "miri", "--lib",
            "--no-default-features", "--features", "kithara-platform/tokio-rt-multi-thread",
            "--features",
            "kithara-queue/symphonia,kithara-queue/stretch-glide,kithara-queue/client-reqwest,kithara-queue/tls-rustls",
        ]);
    for package in packages {
        command.args(["-p", package]);
    }
    command.args(args);
    command
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runner_honors_the_selected_nightly_and_preserves_selection() {
        let command = build_command(
            "cargo",
            Path::new("/repo"),
            "reviewed-nightly",
            &["kithara-stream".to_owned()],
            &["--retries=0".to_owned()],
        );
        let args: Vec<_> = command
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert_eq!(args[0], "+reviewed-nightly");
        assert!(args.windows(2).any(|pair| pair == ["-p", "kithara-stream"]));
        assert_eq!(args.last().map(String::as_str), Some("--retries=0"));
    }
}
