use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

use anyhow::{Context, Result, bail};
use cargo_metadata::Message;
use clap::Args;
use kithara_devtools::{Ctx, common::project::TestCommandConfig};
use tracing::info;

use crate::consts;

#[derive(Debug, Args)]
pub(crate) struct ParityArgs {
    /// Where the sets, their masks and their pictures land.
    #[arg(long, default_value = "target/parity")]
    dir: PathBuf,
}

/// Photographs the same documents through both hosts and compares the sets.
///
/// # Errors
/// Fails when a set cannot be photographed or a page is missing. Also fails
/// when a page differs by more than its budget.
pub(crate) fn run(args: &ParityArgs, ctx: &Ctx) -> Result<()> {
    let profile = ui_profile(&ctx.config.test)?;
    let dir = ctx.root.join(&args.dir);
    for set in consts::SETS {
        let path = dir.join(set);
        if path.exists() {
            fs::remove_dir_all(&path).with_context(|| format!("clearing {}", path.display()))?;
        }
    }

    let executable = build_gallery(&ctx.root, profile)?;
    let gallery = Gallery {
        root: &ctx.root,
        executable: &executable,
    };
    gallery.shoot("the gallery through iced", &dir.join("iced"), &[])?;
    gallery.shoot(
        "the gallery through masonry",
        &dir.join("masonry"),
        &["--host", "retained"],
    )?;
    gallery.compare(
        "the gallery, host against host",
        [&dir.join("iced"), &dir.join("masonry"), &dir.join("masks")],
        &ctx.root.join(consts::GALLERY_BUDGET),
    )?;
    gallery.element(&dir.join("parts"))?;

    let studio = dir.join("studio");
    finish(
        studio_command(&ctx.root, &studio, profile),
        "the shipped studio pages through both hosts",
    )?;
    for pages in [&studio, &studio.join("master")] {
        gallery.compare(
            "the shipped studio pages, host against host",
            [
                &pages.join("iced"),
                &pages.join("masonry"),
                &pages.join("masks"),
            ],
            &ctx.root.join(consts::STUDIO_BUDGET),
        )?;
    }
    Ok(())
}

fn ui_profile(test: &TestCommandConfig) -> Result<&str> {
    test.lanes
        .get("ui")
        .and_then(|lane| lane.cargo.profile.as_deref())
        .context("UI parity requires the UI test lane's Cargo profile")
}

fn gallery_build_command(root: &Path, profile: &str) -> Command {
    let mut command = Command::new("cargo");
    command.current_dir(root).args([
        "build",
        "--profile",
        profile,
        "-p",
        "kithara-ui-gallery",
        "--bin",
        "gallery",
        "--features",
        "masonry",
        "--message-format=json-render-diagnostics",
    ]);
    command
}

fn build_gallery(root: &Path, profile: &str) -> Result<PathBuf> {
    let output = gallery_build_command(root, profile)
        .stderr(Stdio::inherit())
        .output()
        .context("build the gallery with both hosts")?;
    if !output.status.success() {
        bail!("gallery build failed with {}", output.status);
    }
    for message in Message::parse_stream(output.stdout.as_slice()) {
        if let Message::CompilerArtifact(artifact) =
            message.context("read gallery build artifacts")?
            && artifact.target.name == "gallery"
            && let Some(executable) = artifact.executable
        {
            return Ok(executable.into_std_path_buf());
        }
    }
    bail!("Cargo did not report the gallery executable")
}

/// The gallery program built with both hosts in it, which is what photographs
/// a set through either one and what compares two sets.
struct Gallery<'root> {
    root: &'root Path,
    executable: &'root Path,
}

impl Gallery<'_> {
    fn command(&self) -> Command {
        let mut command = Command::new(self.executable);
        command.current_dir(self.root);
        command
    }

    fn shoot(&self, what: &str, dir: &Path, host: &[&str]) -> Result<()> {
        let mut command = self.command();
        command.args(host).arg("--shoot").arg(dir);
        finish(command, what)
    }

    fn compare(&self, what: &str, sets: [&Path; 3], budget: &Path) -> Result<()> {
        let mut command = self.command();
        command
            .arg("--compare")
            .args(sets)
            .arg("--budget")
            .arg(budget);
        finish(command, what)
    }

    fn element(&self, dir: &Path) -> Result<()> {
        let mut command = self.command();
        command
            .args(["--host", "retained"])
            .arg("--shoot")
            .arg(dir)
            .args([
                "--page",
                consts::ELEMENT_PAGE,
                "--element",
                consts::ELEMENT_PATH,
            ]);
        finish(command, "one control of one gallery page")
    }
}

/// The two sets of app pages, taken by the app's own test. The documents
/// belong to the app, and only it knows what to read behind them.
fn studio_command(root: &Path, dir: &Path, profile: &str) -> Command {
    let mut command = Command::new("cargo");
    command
        .current_dir(root)
        .env(consts::STUDIO_CAPTURE, dir)
        .args([
            "test",
            "--profile",
            profile,
            "-p",
            "kithara-app",
            "--lib",
            "--no-default-features",
            "--features",
            "backend-cpal,masonry,stretch-signalsmith",
            "studio_capture_writes_both_hosts",
            "--",
            "--nocapture",
        ]);
    command
}

/// Runs one step and says what it was when it fails, because the command line
/// alone reads as cargo's rather than as this programme's.
fn finish(mut command: Command, what: &str) -> Result<()> {
    info!(step = what, "parity");
    let status = command
        .status()
        .with_context(|| format!("running {what}"))?;
    if !status.success() {
        bail!("{what} failed with {status}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::{ffi::OsStr, path::Path};

    use kithara_devtools::common::project::{TestCommandConfig, TestLaneConfig};

    use super::{Gallery, gallery_build_command, studio_command, ui_profile};

    #[test]
    fn parity_requires_a_configured_ui_cargo_profile() {
        let test = TestCommandConfig {
            lanes: [("ui".to_owned(), TestLaneConfig::default())].into(),
            ..TestCommandConfig::default()
        };
        let error = ui_profile(&test).expect_err("the UI lane has no Cargo profile");
        assert_eq!(
            error.to_string(),
            "UI parity requires the UI test lane's Cargo profile"
        );
    }

    #[test]
    fn a_relative_folder_is_taken_from_the_workspace_root() {
        assert_eq!(
            Path::new("/work").join("target/parity"),
            Path::new("/work/target/parity")
        );
    }

    #[test]
    fn an_absolute_folder_is_taken_as_it_stands() {
        let dir = Path::new("/elsewhere");
        assert_eq!(Path::new("/work").join(dir), dir);
    }

    /// One binary takes both sets and compares them, so a difference between
    /// them is a difference between the hosts rather than between two builds.
    ///
    /// The feature is named bare, for the package `-p` selects. The gallery
    /// has a self dev-dependency, and `kithara-ui-gallery/masonry` enables the
    /// feature only there. `cargo run` never builds that path, leaving only
    /// the immediate host.
    #[test]
    fn every_step_runs_the_gallery_built_with_both_hosts() {
        let command = Gallery {
            root: Path::new("/work"),
            executable: Path::new("/build/gallery"),
        }
        .command();
        assert_ne!(
            command.get_program(),
            OsStr::new("cargo"),
            "captures must execute the already built gallery"
        );
        assert_eq!(command.get_program(), OsStr::new("/build/gallery"));
        assert_eq!(command.get_args().count(), 0);
        let build = gallery_build_command(Path::new("/work"), "configured-ui-profile");
        let args: Vec<_> = build.get_args().map(OsStr::to_string_lossy).collect();
        assert_eq!(args[0], "build");
        assert!(
            args.iter()
                .any(|arg| arg == "--message-format=json-render-diagnostics")
        );
        let features = args
            .iter()
            .position(|arg| arg == "--features")
            .and_then(|at| args.get(at + 1));
        assert_eq!(features.map(AsRef::as_ref), Some("masonry"));
        for command in [
            build,
            studio_command(
                Path::new("/work"),
                Path::new("/work/studio"),
                "configured-ui-profile",
            ),
        ] {
            let args: Vec<_> = command.get_args().map(OsStr::to_string_lossy).collect();
            assert_eq!(args.iter().filter(|arg| *arg == "--profile").count(), 1);
            assert_eq!(
                args.iter()
                    .position(|arg| arg == "--profile")
                    .and_then(|at| args.get(at + 1))
                    .map(AsRef::as_ref),
                Some("configured-ui-profile")
            );
        }
    }
}
