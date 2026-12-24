use std::{
    fs,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail};
use tracing::info;

use super::runners::{RunnerManager, require_macos};
use crate::{ci::process::path_text, consts};

pub(super) fn guest_developer_dir() -> String {
    format!(
        "{GUEST_SHARE}/Xcode.app/Contents/Developer",
        GUEST_SHARE = consts::GUEST_SHARE
    )
}

impl RunnerManager<'_> {
    pub(super) fn prepare_guest(&self) -> Result<()> {
        self.config.host.require_macos_guest()?;
        require_macos()?;
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .context("guest HOME is not set")?;
        let shared = Path::new(consts::GUEST_SHARE);
        for (name, source) in [
            (".cargo", shared.join("kithara-cargo")),
            (".rustup", shared.join("kithara-rustup")),
        ] {
            let target = home.join(name);
            remove_guest_path(&target)?;
            create_guest_symlink(&source, &target)?;
        }
        // Homebrew embeds its prefix in dylib install names.
        let brew = &self.config.host.brew_root;
        let brew_parent = brew
            .parent()
            .context("brew_root has no parent directory to create in the guest")?;
        sudo(
            &["install", "-d", "-m", "0755", path_text(brew_parent)?],
            "create guest Homebrew parent directory",
        )?;
        sudo(
            &[
                "ln",
                "-sfn",
                &format!(
                    "{GUEST_SHARE}/kithara-brew",
                    GUEST_SHARE = consts::GUEST_SHARE
                ),
                path_text(brew)?,
            ],
            "link guest Homebrew prefix",
        )?;
        sudo(
            &["xcode-select", "-s", &guest_developer_dir()],
            "select guest Xcode",
        )?;
        // Shared `Xcode.app` omits system content needed by `IDESimulatorFoundation`.
        sudo(
            &["/usr/bin/xcodebuild", "-runFirstLaunch"],
            "install guest Xcode system content",
        )?;
        // Fresh guests lack developer mode (debugger attach) and safaridriver.
        sudo(
            &["/usr/sbin/DevToolsSecurity", "-enable"],
            "enable guest developer mode",
        )?;
        sudo(
            &["/usr/bin/safaridriver", "--enable"],
            "enable guest Safari driver",
        )?;
        // Per-user half of `safaridriver --enable`; without it sessions time out pairing.
        for key in ["IncludeDevelopMenu", "AllowRemoteAutomation"] {
            plain(
                &[
                    "/usr/bin/defaults",
                    "write",
                    "com.apple.Safari",
                    key,
                    "-bool",
                    "true",
                ],
                "allow guest Safari automation",
            )?;
        }
        // Stock macOS sleeps after 1m, stalling long lanes.
        sudo(
            &[
                "/usr/bin/pmset",
                "-a",
                "sleep",
                "0",
                "displaysleep",
                "0",
                "disablesleep",
                "1",
            ],
            "keep the guest awake",
        )?;
        // Fresh macOS lacks `/usr/local/bin`.
        sudo(
            &["install", "-d", "-m", "0755", "/usr/local/bin"],
            "create guest local bin directory",
        )?;
        sudo(
            &[
                "install",
                "-m",
                "0755",
                path_text(&shared.join("kithara-tools/xcodegen"))?,
                "/usr/local/bin/xcodegen",
            ],
            "install guest xcodegen",
        )?;
        sudo(
            &["install", "-d", "-m", "0755", consts::LANE_CONFIG_DIR],
            "create guest lane configuration directory",
        )?;
        sudo(
            &[
                "install",
                "-m",
                "0644",
                path_text(&shared.join("kithara-tools/mac-host.toml"))?,
                consts::MAC_CONFIG_PATH,
            ],
            "install guest host profile",
        )?;
        let xcode =
            self.process
                .capture("/usr/bin/xcodebuild", &["-version"], "guest Xcode version")?;
        info!(xcode = xcode.trim(), "guest Apple toolchain selected");
        self.process.run(
            "/usr/bin/xcodebuild",
            &["-checkFirstLaunchStatus"],
            "guest Xcode readiness",
        )?;
        // GNU make breaks on spaces in toolchain paths passed by cmake.
        let make =
            self.process
                .capture("/usr/bin/xcrun", &["--find", "make"], "guest make path")?;
        if make.contains(char::is_whitespace) {
            bail!("guest toolchain path contains whitespace, which make cannot use: {make}");
        }
        self.process.require_tools(&[
            "cargo",
            "cmake",
            "ffmpeg",
            "just",
            "kache",
            "pkg-config",
            "sccache",
            "xcodegen",
        ])?;
        Ok(())
    }
}

fn remove_guest_path(path: &Path) -> Result<()> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error).with_context(|| format!("reading {}", path.display())),
    };
    if metadata.is_dir() && !metadata.file_type().is_symlink() {
        fs::remove_dir_all(path).with_context(|| format!("removing {}", path.display()))
    } else {
        fs::remove_file(path).with_context(|| format!("removing {}", path.display()))
    }
}

#[cfg(unix)]
fn create_guest_symlink(source: &Path, target: &Path) -> Result<()> {
    std::os::unix::fs::symlink(source, target).with_context(|| {
        format!(
            "linking guest {} to shared {}",
            target.display(),
            source.display()
        )
    })
}

#[cfg(not(unix))]
fn create_guest_symlink(_source: &Path, _target: &Path) -> Result<()> {
    bail!("macOS guest preparation requires Unix symlinks")
}

/// Runs without `sudo` so per-user defaults land in the guest account's domain.
fn plain(args: &[&str], label: &str) -> Result<()> {
    let (program, rest) = args.split_first().context("empty guest command")?;
    run_guest_command(std::process::Command::new(program).args(rest), label)
}

fn sudo(args: &[&str], label: &str) -> Result<()> {
    run_guest_command(
        std::process::Command::new("/usr/bin/sudo")
            .arg("-n")
            .args(args),
        label,
    )
}

fn run_guest_command(command: &mut std::process::Command, label: &str) -> Result<()> {
    let status = command
        .status()
        .with_context(|| format!("starting {label}"))?;
    if !status.success() {
        bail!(
            "{label} failed with exit code {}",
            status.code().unwrap_or(-1)
        );
    }
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn run_guest_command_reports_exit_code_on_failure() {
        let error = run_guest_command(
            std::process::Command::new("sh").args(["-c", "exit 9"]),
            "fixture guest command",
        )
        .expect_err("non-zero exit");

        assert_eq!(
            error.to_string(),
            "fixture guest command failed with exit code 9"
        );
    }
}
