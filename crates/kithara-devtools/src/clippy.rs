use std::process::Command;

use anyhow::{Context, Result, bail};
use clap::Args;

use crate::{Ctx, sccache, verdict::ChildFailure};

/// Arguments for the Clippy gate (`just check clippy`).
#[derive(Debug, Default, Args)]
pub struct ClippyArgs {
    /// Restrict Clippy to the packages declared by a configured test lane.
    #[arg(long)]
    pub lane: Option<String>,
}

/// Arguments for the `cargo check` gate (`just check workspace`).
#[derive(Debug, Default, Args)]
pub struct CheckArgs {
    /// Restrict `cargo check` to the packages declared by a configured test lane.
    #[arg(long)]
    pub lane: Option<String>,
}

/// Run the workspace or lane-scoped Clippy gate with the caching that suits
/// where it runs.
///
/// The recipe used to state one caching policy for both, which is one policy too
/// few: see [`sccache::clippy_cleared`] for why a workstation and a CI job want
/// opposite halves of a trade they cannot both have.
///
/// The gate lints every target, not only the libraries and binaries Cargo picks
/// by default: `#[cfg(test)]` modules, integration tests, benches and examples
/// compile only under their own targets, and the lint policy holds them to the
/// same standard.
///
/// Native product features come from the selected project's configuration.
///
/// # Errors
///
/// Returns an error when the lane is unknown, Clippy cannot be started, or the
/// child reports a lint.
pub(crate) fn run(args: &ClippyArgs, ctx: &Ctx) -> Result<()> {
    let mut cmd = build_clippy_command(ctx, args.lane.as_deref(), cfg!(target_os = "macos"))?;
    for name in sccache::clippy_cleared() {
        cmd.env_remove(name);
    }
    let status = cmd.status().context("failed to run `cargo clippy`")?;
    if !status.success() {
        return Err(ChildFailure::inherited("clippy".to_owned(), status.code()));
    }
    Ok(())
}

/// Run `cargo check` across the whole workspace or a single configured lane's
/// packages.
///
/// # Errors
///
/// Returns an error when the lane is unknown, `cargo check` cannot be started,
/// or checking fails.
pub(crate) fn run_check(args: &CheckArgs, ctx: &Ctx) -> Result<()> {
    let mut cmd = build_check_command(ctx, args.lane.as_deref(), cfg!(target_os = "macos"))?;
    let status = cmd.status().context("failed to run `cargo check`")?;
    if !status.success() {
        return Err(ChildFailure::inherited("check".to_owned(), status.code()));
    }
    Ok(())
}

fn lane_packages<'a>(ctx: &'a Ctx, lane_name: &str) -> Result<&'a [String]> {
    let Some(lane) = ctx.config.test.lanes.get(lane_name) else {
        let known: Vec<&str> = ctx.config.test.lanes.keys().map(String::as_str).collect();
        bail!(
            "unknown lane `{lane_name}`; known lanes: {}",
            known.join(", ")
        );
    };
    if lane.cargo.packages.is_empty() {
        bail!("lane `{lane_name}` declares no packages");
    }
    Ok(&lane.cargo.packages)
}

fn build_clippy_command(ctx: &Ctx, lane: Option<&str>, is_macos: bool) -> Result<Command> {
    let mut cmd = Command::new(ctx.config.tools.program("cargo"));
    cmd.current_dir(&ctx.root);
    cmd.arg("clippy");
    match lane {
        Some(name) => {
            for package in lane_packages(ctx, name)? {
                cmd.args(["-p", package]);
            }
        }
        None => {
            cmd.arg("--workspace");
        }
    }
    cmd.arg("--all-targets");
    if is_macos && !ctx.config.clippy.macos_features.is_empty() {
        cmd.args(["--features", &ctx.config.clippy.macos_features.join(",")]);
    }
    cmd.args(["--", "-D", "warnings"]);
    Ok(cmd)
}

fn build_check_command(ctx: &Ctx, lane: Option<&str>, is_macos: bool) -> Result<Command> {
    let mut cmd = Command::new(ctx.config.tools.program("cargo"));
    cmd.current_dir(&ctx.root);
    cmd.arg("check");
    match lane {
        Some(name) => {
            for package in lane_packages(ctx, name)? {
                cmd.args(["-p", package]);
            }
            if is_macos && !ctx.config.clippy.macos_features.is_empty() {
                cmd.args(["--features", &ctx.config.clippy.macos_features.join(",")]);
            }
        }
        None => {
            cmd.arg("--workspace");
        }
    }
    Ok(cmd)
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::common::project::{ProjectConfig, TestLaneConfig};

    fn ctx_with_apple_lane() -> Ctx {
        let mut config = ProjectConfig::default();
        config.clippy.macos_features = vec!["kithara-ffi/apple".to_owned()];
        let mut apple = TestLaneConfig::default();
        apple.cargo.packages = vec!["kithara-apple".to_owned(), "kithara-ffi".to_owned()];
        config.test.lanes.insert("apple".to_owned(), apple);
        Ctx::new(PathBuf::from("/workspace"), config)
    }

    fn argv(cmd: &Command) -> Vec<String> {
        cmd.get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn clippy_defaults_to_workspace_and_narrows_to_lane_packages() {
        let ctx = ctx_with_apple_lane();
        assert_eq!(
            argv(&build_clippy_command(&ctx, None, false).unwrap()),
            [
                "clippy",
                "--workspace",
                "--all-targets",
                "--",
                "-D",
                "warnings"
            ]
        );
        assert_eq!(
            argv(&build_clippy_command(&ctx, Some("apple"), true).unwrap()),
            [
                "clippy",
                "-p",
                "kithara-apple",
                "-p",
                "kithara-ffi",
                "--all-targets",
                "--features",
                "kithara-ffi/apple",
                "--",
                "-D",
                "warnings",
            ]
        );
    }

    #[test]
    fn check_narrows_to_lane_packages_with_macos_features() {
        let ctx = ctx_with_apple_lane();
        assert_eq!(
            argv(&build_check_command(&ctx, None, true).unwrap()),
            ["check", "--workspace"]
        );
        assert_eq!(
            argv(&build_check_command(&ctx, Some("apple"), true).unwrap()),
            [
                "check",
                "-p",
                "kithara-apple",
                "-p",
                "kithara-ffi",
                "--features",
                "kithara-ffi/apple",
            ]
        );
    }

    #[test]
    fn unknown_lane_is_rejected() {
        let ctx = ctx_with_apple_lane();
        assert!(build_clippy_command(&ctx, Some("missing"), true).is_err());
        assert!(build_check_command(&ctx, Some("missing"), true).is_err());
    }
}
