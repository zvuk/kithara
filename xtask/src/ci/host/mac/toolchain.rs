use std::{
    collections::BTreeSet,
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::Stdio,
};

use anyhow::{Context, Result, bail};
use kithara_devtools::common::tools::ToolsConfig;
use reqwest::blocking::Client;
use tracing::info;

use crate::{
    ci::{
        cache::client_environment,
        config::CiConfig,
        host::require_platform,
        kache::{self, KacheJob},
        process::{Process, path_text},
    },
    digest::file_sha256,
};

pub(super) struct ToolchainInstaller<'a> {
    config: &'a CiConfig,
    process: &'a Process,
}

impl<'a> ToolchainInstaller<'a> {
    pub(super) const fn new(config: &'a CiConfig, process: &'a Process) -> Self {
        Self { config, process }
    }

    pub(super) fn install_host_tools(&self) -> Result<()> {
        require_platform("macos", "toolchain installation supports macOS only")?;
        self.require_user(&self.config.host.admin_user)?;
        let brew = self.config.host.brew_tool("brew");
        if !brew.is_file() {
            bail!("Homebrew is not installed at {}", brew.display());
        }
        let mut analytics = self.process.command(&brew);
        analytics
            .env("HOMEBREW_NO_AUTO_UPDATE", "1")
            .arg("analytics")
            .arg("off");
        self.process
            .run_command(&mut analytics, "disable Homebrew analytics")?;
        let mut install = self.process.command(&brew);
        install
            .env("HOMEBREW_NO_AUTO_UPDATE", "1")
            .arg("install")
            .args(&self.config.pins.brew_formulae);
        self.process
            .run_command(&mut install, "install CI host formulae")?;
        for cask in &self.config.pins.brew_casks {
            let installed = self
                .process
                .command(&brew)
                .args(["list", "--cask", cask])
                .status()
                .is_ok_and(|status| status.success());
            if !installed {
                let mut command = self.process.command(&brew);
                command
                    .env("HOMEBREW_NO_AUTO_UPDATE", "1")
                    .args(["install", "--cask", cask]);
                self.process
                    .run_command(&mut command, "install CI host cask")?;
            }
        }
        let encoder = self
            .process
            .command(self.config.host.brew_tool("mac"))
            .output()
            .context("Monkey's Audio version")?;
        let banner = String::from_utf8_lossy(&encoder.stdout);
        if !banner.contains(&format!("v {}", self.config.pins.monkeys_audio_version)) {
            bail!(
                "Monkey's Audio {} is required, found {banner}",
                self.config.pins.monkeys_audio_version
            );
        }
        let runner_path = self.config.host.brew_tool("gitlab-runner");
        let runner = self.process.capture(
            path_text(&runner_path)?,
            &["--version"],
            "GitLab Runner version",
        )?;
        if !runner.contains(&self.config.pins.gitlab_runner_version) {
            bail!(
                "GitLab Runner {} is required, found {runner}",
                self.config.pins.gitlab_runner_version
            );
        }
        info!("CI host tools installed");
        Ok(())
    }

    pub(super) fn install_user_tools(&self) -> Result<()> {
        self.install_rust()?;
        self.install_cargo_tools()?;
        self.install_android()?;
        info!("CI user toolchain installed");
        Ok(())
    }

    /// Synchronize the pinned Rust toolchains, components, and targets for the
    /// CI account. Shared by first-time setup (`install-user-tools`) and live
    /// host provisioning (`host:provision`) so both use one installation path.
    pub(super) fn install_rust(&self) -> Result<()> {
        require_platform("macos", "toolchain installation supports macOS only")?;
        self.require_user(&self.config.host.ci_user)?;
        self.install_rust_toolchain()
    }

    /// Verify the host's installed Rust toolchain, components, and cross
    /// targets against `--pins` using read-only `rustup` queries so a drifted
    /// host fails preflight immediately instead of letting `rustup` download a
    /// bare toolchain mid-job.
    ///
    /// Shared by [`super::storage::HostStorage::preflight`] and
    /// [`super::command::provision`] so provisioning ends by proving the exact
    /// invariant preflight enforces.
    pub(super) fn verify_rust(&self, requested_toolchain: Option<&str>) -> Result<()> {
        let stable = self.config.pins.stable_toolchain.as_str();
        let default_output = self.rustup_query(&["default"], "read default Rust toolchain")?;
        let default_toolchain = default_output.split_whitespace().next().unwrap_or_default();
        if !toolchain_matches_pin(default_toolchain, stable) {
            bail!(
                "host does not match pins: rustup default is `{default_toolchain}`, expected \
                 `{stable}`; run host:provision (KITHARA_PROVISION=1)"
            );
        }

        let list_output =
            self.rustup_query(&["toolchain", "list"], "list installed Rust toolchains")?;
        let installed: Vec<&str> = list_output
            .lines()
            .filter_map(|line| line.split_whitespace().next())
            .collect();
        let Some(installed_stable) = installed
            .iter()
            .copied()
            .find(|toolchain| toolchain_matches_pin(toolchain, stable))
        else {
            bail!(
                "host does not match pins: pinned Rust toolchain `{stable}` is not installed; \
                 run host:provision (KITHARA_PROVISION=1)"
            );
        };

        let nightly = self.config.pins.nightly_toolchain.as_str();
        if !installed
            .iter()
            .any(|toolchain| toolchain_matches_pin(toolchain, nightly))
        {
            bail!(
                "host does not match pins: pinned nightly Rust toolchain `{nightly}` is not \
                 installed; run host:provision (KITHARA_PROVISION=1)"
            );
        }

        if let Some(requested) = requested_toolchain
            && !installed
                .iter()
                .any(|toolchain| toolchain_matches_pin(toolchain, requested))
        {
            bail!(
                "host does not match pins: RUSTUP_TOOLCHAIN=`{requested}` is not installed on \
                 this host; run host:provision (KITHARA_PROVISION=1)"
            );
        }

        self.verify_installation(
            installed_stable,
            &crate::consts::MAC_STABLE_COMPONENTS,
            &stable_targets(),
        )?;
        self.verify_installation(
            nightly,
            &[("rust-src", "rust-src")],
            &["wasm32-unknown-unknown"],
        )
    }

    fn verify_installation(
        &self,
        toolchain: &str,
        components: &[(&str, &str)],
        targets: &[&str],
    ) -> Result<()> {
        let components_output = self.rustup_query(
            &["component", "list", "--installed", "--toolchain", toolchain],
            "list installed Rust components",
        )?;
        let installed_components: Vec<&str> = components_output
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .collect();
        let missing_components: Vec<&str> = components
            .iter()
            .filter(|(_, reported_prefix)| {
                !installed_components.iter().any(|entry| {
                    *entry == *reported_prefix || entry.starts_with(&format!("{reported_prefix}-"))
                })
            })
            .map(|(install_name, _)| *install_name)
            .collect();
        if !missing_components.is_empty() {
            bail!(
                "host does not match pins: Rust toolchain `{toolchain}` is missing \
                 component(s) {}; run host:provision (KITHARA_PROVISION=1)",
                missing_components.join(", ")
            );
        }

        let targets_output = self.rustup_query(
            &["target", "list", "--installed", "--toolchain", toolchain],
            "list installed Rust targets",
        )?;
        let installed_targets: BTreeSet<&str> = targets_output
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .collect();
        let missing_targets: Vec<&str> = targets
            .iter()
            .copied()
            .filter(|target| !installed_targets.contains(target))
            .collect();
        if !missing_targets.is_empty() {
            bail!(
                "host does not match pins: Rust toolchain `{toolchain}` is missing \
                 target(s) {}; run host:provision (KITHARA_PROVISION=1)",
                missing_targets.join(", ")
            );
        }
        Ok(())
    }

    fn rustup_query(&self, args: &[&str], label: &str) -> Result<String> {
        let mut command = self.process.command("rustup");
        command.env_remove("RUSTUP_TOOLCHAIN").args(args);
        self.process.capture_command(&mut command, label)
    }

    pub(super) fn install_cache(&self) -> Result<PathBuf> {
        require_platform("macos", "toolchain installation supports macOS only")?;
        self.require_user(&self.config.host.ci_user)?;
        let version = &self.config.pins.rustfs_version;
        let directory = self
            .config
            .host
            .host_root
            .join("toolchains/rustfs")
            .join(version);
        let temporary = tempfile::tempdir()?;
        let archive = temporary.path().join("rustfs.zip");
        download(
            &format!(
                "https://github.com/rustfs/rustfs/releases/download/{version}/rustfs-macos-aarch64-v{version}.zip"
            ),
            &archive,
        )?;
        verify_sha256(&archive, &self.config.pins.rustfs_macos_arm64_sha256)?;
        let extracted = temporary.path().join("extracted");
        let mut extract = self.process.command("/usr/bin/ditto");
        extract.args(["-x", "-k"]).arg(&archive).arg(&extracted);
        self.process
            .run_command(&mut extract, "extract pinned native RustFS")?;
        fs::create_dir_all(&directory)?;
        super::runners::replace_file(&extracted.join("rustfs"), &directory.join("rustfs"))?;
        Ok(directory)
    }

    fn install_rust_toolchain(&self) -> Result<()> {
        let home = self.ci_home();
        let cargo_home = home.join(".cargo");
        let rustup_home = home.join(".rustup");
        let cargo_bin = cargo_home.join("bin");
        fs::create_dir_all(&cargo_bin)?;
        fs::create_dir_all(&rustup_home)?;
        // The macOS guest reaches these over a share and traverses them as its
        // own account, so they have to stay readable to everyone. A directory
        // left at 0750 is not an error here and is a missing `cargo` there:
        // every job on that executor died reporting no such file.
        for directory in [&home, &cargo_home, &cargo_bin, &rustup_home] {
            make_traversable(directory)?;
        }
        let rustup_source = self
            .config
            .host
            .brew_root
            .join("opt/rustup/libexec/bin/rustup");
        if !rustup_source.is_file() {
            bail!("missing Homebrew rustup proxy: {}", rustup_source.display());
        }
        // Copying over the previous proxy left it unrunnable: the bytes change
        // but the inode does not, and macOS answers the next exec with SIGKILL
        // because the cached signature verdict describes the old content.
        super::runners::replace_file(&rustup_source, &cargo_bin.join("rustup"))
            .context("installing rustup proxy")?;
        for proxy in [
            "cargo",
            "cargo-clippy",
            "cargo-fmt",
            "clippy-driver",
            "rust-analyzer",
            "rustc",
            "rustdoc",
            "rustfmt",
        ] {
            replace_symlink(Path::new("rustup"), &cargo_bin.join(proxy))?;
        }
        let rustup = cargo_bin.join("rustup");
        let run = |args: &[&str], label: &str| -> Result<()> {
            let mut command = self.process.command(&rustup);
            command
                .env_remove("RUSTUP_TOOLCHAIN")
                .env("CARGO_HOME", &cargo_home)
                .env("RUSTUP_HOME", &rustup_home)
                .args(args);
            self.process.run_command(&mut command, label)
        };
        run(
            &["set", "profile", "minimal"],
            "set Rust installation profile",
        )?;
        // `rust-src` is not optional here. Anything reaching for `-Zbuild-std`
        // needs it, and third-party tools reach for it through the channel
        // names rather than the pinned toolchain: Apple release builds and
        // the sanitizer ask for plain `nightly`, and the documentation
        // build asked for stable. Installing the component only on the pinned
        // nightly left each of them failing on a missing standard library.
        for toolchain in [
            &self.config.pins.stable_toolchain,
            &self.config.pins.msrv_toolchain,
        ] {
            run(
                &["toolchain", "install", toolchain, "--component", "rust-src"],
                "install pinned Rust toolchain",
            )?;
        }
        run(
            &[
                "toolchain",
                "install",
                &self.config.pins.nightly_toolchain,
                "--component",
                "rustfmt,rust-src",
                "--target",
                "wasm32-unknown-unknown",
            ],
            "install pinned nightly with WASM prerequisites",
        )?;
        run(
            &[
                "toolchain",
                "install",
                "nightly",
                "--component",
                "rust-src",
                "--profile",
                "minimal",
            ],
            "install the nightly channel third-party tools resolve",
        )?;
        run(
            &[
                "target",
                "add",
                "wasm32-unknown-unknown",
                "--toolchain",
                "nightly",
            ],
            "install the WASM target on the nightly channel",
        )?;
        run(
            &["default", &self.config.pins.stable_toolchain],
            "select stable Rust",
        )?;
        let mut component_args = vec!["component", "add"];
        component_args.extend(
            crate::consts::MAC_STABLE_COMPONENTS
                .iter()
                .map(|(install_name, _)| *install_name),
        );
        component_args.extend(["--toolchain", self.config.pins.stable_toolchain.as_str()]);
        run(&component_args, "install Rust components")?;
        for target in stable_targets() {
            run(
                &[
                    "target",
                    "add",
                    target,
                    "--toolchain",
                    &self.config.pins.stable_toolchain,
                ],
                "install stable Rust target",
            )?;
        }
        Ok(())
    }

    fn install_cargo_tools(&self) -> Result<()> {
        let home = self.ci_home();
        let cargo = home.join(".cargo/bin/cargo");
        let version = self.config.pins.cargo_tool_version("kache")?;
        let temporary = tempfile::tempdir()?;
        let archive = temporary.path().join("kache.tar.gz");
        download(
            &format!(
                "https://github.com/kunobi-ninja/kache/releases/download/v{version}/kache-aarch64-apple-darwin.tar.gz"
            ),
            &archive,
        )?;
        verify_sha256(&archive, &self.config.pins.kache_macos_arm64_sha256)?;
        let mut extract = self.process.command("/usr/bin/tar");
        extract
            .arg("-xzf")
            .arg(&archive)
            .arg("-C")
            .arg(home.join(".cargo/bin"))
            .args(["kache", "kache-engine", "kache-cl", "kache-clang-cl"]);
        self.process
            .run_command(&mut extract, "install the pinned compiler-cache binaries")?;
        let environment = client_environment(
            self.config
                .host
                .sccache_s3_env_file
                .as_deref()
                .context("tool installation requires scoped RustFS credentials")?,
        )?;
        let host = temporary.path().join("host.toml");
        fs::write(
            &host,
            kache::host_config(
                &environment,
                &self
                    .config
                    .host
                    .host_root
                    .join("cache/bootstrap/macos-aarch64/kache"),
                &self.config.host.sccache_size,
            )?,
        )?;
        let job = KacheJob::prepare(&temporary.path().join("job"), None)?;
        let tools = ToolsConfig::default();
        let mut vars = environment
            .into_iter()
            .map(|(key, value)| (key.into(), value.into()))
            .collect::<std::collections::BTreeMap<_, _>>();
        vars.extend(
            job.environment(&tools)
                .map(|(key, value)| (key.into(), value)),
        );
        vars.insert("KACHE_HOST_CONFIG".into(), host.into_os_string());
        vars.insert(
            "PATH".into(),
            std::env::join_paths(std::iter::once(home.join(".cargo/bin")).chain(
                std::env::split_paths(&self.process.environment_var("PATH").unwrap_or_default()),
            ))?,
        );
        let process = Process::new(self.process.root(), vars);
        let result = (|| {
            job.verify_remote(&process, &tools)?;
            for (package, version) in &self.config.pins.cargo_tools {
                if package == "kache" {
                    continue;
                }
                let mut command = process.command(&cargo);
                command
                    .env("CARGO_HOME", home.join(".cargo"))
                    .env("RUSTUP_HOME", home.join(".rustup"))
                    .args(["install", "--locked", "--version", version, package]);
                process.run_command(&mut command, "install pinned Cargo tool")?;
            }
            Ok(())
        })();
        job.stop(&process, &tools);
        result
    }

    fn install_android(&self) -> Result<()> {
        let root = self.config.host.host_root.join("toolchains");
        let user_home = root.join("android-user");
        let commandline = self.config.host.android_home.join("cmdline-tools/latest");
        let sdkmanager = commandline.join("bin/sdkmanager");
        let archive = root.join(format!(
            "commandlinetools-mac_arm64-{}.zip",
            self.config.pins.android_commandline_tools_version
        ));
        for path in [
            &root,
            &self.config.host.android_home,
            &user_home,
            &user_home.join("avd"),
        ] {
            fs::create_dir_all(path)?;
        }
        if !archive.is_file() {
            let url = format!(
                "https://dl.google.com/android/repository/commandlinetools-mac_arm64-{}_latest.zip",
                self.config.pins.android_commandline_tools_version
            );
            download(&url, &archive)?;
        }
        verify_sha256(&archive, &self.config.pins.android_commandline_tools_sha256)?;
        if !sdkmanager.is_file() {
            let temporary = root.join(format!("android-install.{}", std::process::id()));
            fs::create_dir(&temporary)?;
            let result = (|| {
                self.process.run(
                    "/usr/bin/ditto",
                    &["-x", "-k", path_text(&archive)?, path_text(&temporary)?],
                    "extract Android command-line tools",
                )?;
                fs::create_dir_all(&commandline)?;
                self.process.run(
                    "/usr/bin/ditto",
                    &[
                        path_text(&temporary.join("cmdline-tools"))?,
                        path_text(&commandline)?,
                    ],
                    "install Android command-line tools",
                )
            })();
            let cleanup = fs::remove_dir_all(&temporary)
                .with_context(|| format!("removing {}", temporary.display()));
            result.and(cleanup)?;
        }
        let environment = |command: &mut std::process::Command| {
            command
                .env("ANDROID_HOME", &self.config.host.android_home)
                .env("ANDROID_USER_HOME", &user_home)
                .env("ANDROID_AVD_HOME", user_home.join("avd"))
                .env("JAVA_HOME", self.config.host.java_home());
        };
        let mut licenses = self.process.command(&sdkmanager);
        environment(&mut licenses);
        licenses.arg("--licenses").stdin(Stdio::piped());
        let mut child = licenses
            .spawn()
            .context("starting Android license acceptance")?;
        child
            .stdin
            .take()
            .context("sdkmanager did not open standard input")?
            .write_all("y\n".repeat(32).as_bytes())
            .context("accepting Android licenses")?;
        if !child.wait()?.success() {
            bail!("Android SDK license acceptance failed");
        }
        let platform = self.config.pins.android_platform_version.to_string();
        let packages = [
            format!(
                "build-tools;{}",
                self.config.pins.android_build_tools_version
            ),
            "emulator".to_owned(),
            format!("ndk;{}", self.config.pins.android_ndk_version),
            "platform-tools".to_owned(),
            format!("platforms;android-{platform}"),
            format!("system-images;android-{platform};google_apis;arm64-v8a"),
        ];
        let mut install = self.process.command(&sdkmanager);
        environment(&mut install);
        install.args(&packages);
        self.process
            .run_command(&mut install, "install Android SDK packages")?;
        let avdmanager = commandline.join("bin/avdmanager");
        let current = {
            let mut command = self.process.command(&avdmanager);
            environment(&mut command);
            command.args(["list", "avd"]);
            let output = command
                .output()
                .context("listing Android virtual devices")?;
            if !output.status.success() {
                bail!("avdmanager list failed");
            }
            String::from_utf8(output.stdout).context("AVD list is not UTF-8")?
        };
        if !current
            .lines()
            .any(|line| line.trim() == format!("Name: {}", self.config.pins.android_avd))
        {
            let mut command = self.process.command(&avdmanager);
            environment(&mut command);
            command
                .args([
                    "create",
                    "avd",
                    "--force",
                    "--name",
                    &self.config.pins.android_avd,
                    "--package",
                    &format!("system-images;android-{platform};google_apis;arm64-v8a"),
                    "--device",
                    "pixel_8",
                ])
                .stdin(Stdio::piped());
            let mut child = command.spawn().context("creating Android virtual device")?;
            child
                .stdin
                .take()
                .context("avdmanager did not open standard input")?
                .write_all(b"no\n")?;
            if !child.wait()?.success() {
                bail!("Android virtual device creation failed");
            }
        }
        Ok(())
    }

    fn require_user(&self, expected: &str) -> Result<()> {
        let actual = self
            .process
            .capture("/usr/bin/id", &["-un"], "current user")?;
        if actual != expected {
            bail!("run this command as {expected}, without sudo");
        }
        Ok(())
    }

    fn ci_home(&self) -> PathBuf {
        self.config
            .host
            .host_root
            .join("home")
            .join(&self.config.host.ci_user)
    }
}

fn download(url: &str, destination: &Path) -> Result<()> {
    let client = Client::builder()
        .https_only(true)
        .build()
        .context("building download client")?;
    let mut response = client
        .get(url)
        .send()
        .with_context(|| format!("downloading {url}"))?
        .error_for_status()
        .with_context(|| format!("download failed: {url}"))?;
    let mut file = fs::File::create(destination)
        .with_context(|| format!("creating {}", destination.display()))?;
    std::io::copy(&mut response, &mut file)
        .with_context(|| format!("writing {}", destination.display()))?;
    file.sync_all()
        .with_context(|| format!("syncing {}", destination.display()))
}

fn verify_sha256(path: &Path, expected: &str) -> Result<()> {
    let actual = file_sha256(path)?;
    if actual != expected.to_ascii_lowercase() {
        bail!(
            "SHA-256 mismatch for {}: expected {expected}, found {actual}",
            path.display()
        );
    }
    Ok(())
}

#[cfg(unix)]
fn replace_symlink(source: &Path, target: &Path) -> Result<()> {
    match fs::symlink_metadata(target) {
        Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => {
            bail!(
                "refusing to replace directory with symlink: {}",
                target.display()
            );
        }
        Ok(_) => fs::remove_file(target)
            .with_context(|| format!("removing existing proxy {}", target.display()))?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error).with_context(|| format!("reading {}", target.display())),
    }
    std::os::unix::fs::symlink(source, target)
        .with_context(|| format!("linking {}", target.display()))
}

#[cfg(not(unix))]
fn replace_symlink(_source: &Path, _target: &Path) -> Result<()> {
    bail!("Rust proxy installation requires Unix symlinks")
}

/// Every Apple xcframework slice target, plus the Android and WASM targets
/// the other lanes on this host build.
pub(super) fn stable_targets() -> Vec<&'static str> {
    crate::consts::SLICE_TARGETS
        .iter()
        .flat_map(|(_, targets)| targets.iter().copied())
        .chain([
            "aarch64-linux-android",
            "wasm32-unknown-unknown",
            "x86_64-linux-android",
        ])
        .collect()
}

fn toolchain_matches_pin(toolchain: &str, expected: &str) -> bool {
    !toolchain.is_empty()
        && (toolchain == expected || toolchain.starts_with(&format!("{expected}-")))
}

/// Directories shared into the macOS guest have to stay traversable by an
/// account that is not the one that created them. The guest mounts them and
/// reads them as its own user, and a directory that lost its group and other
/// bits reports every tool inside it as missing rather than as forbidden.
#[cfg(unix)]
fn make_traversable(path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let mut permissions = fs::metadata(path)
        .with_context(|| format!("reading permissions of {}", path.display()))?
        .permissions();
    let mode = permissions.mode();
    let wanted = mode | 0o055;
    if mode == wanted {
        return Ok(());
    }
    permissions.set_mode(wanted);
    fs::set_permissions(path, permissions)
        .with_context(|| format!("making {} traversable by the guest", path.display()))
}

#[cfg(not(unix))]
fn make_traversable(_path: &Path) -> Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stable_targets_cover_every_apple_slice_target() {
        let provisioned = stable_targets();
        for target in crate::consts::SLICE_TARGETS
            .iter()
            .flat_map(|(_, targets)| targets.iter())
        {
            assert!(
                provisioned.contains(target),
                "{target} is built for an Apple slice but the host never installs it"
            );
        }
    }

    #[test]
    fn install_rust_toolchain_selects_pinned_default_components_and_targets() {
        use crate::ci::process::Recording;

        let directory = tempfile::tempdir().unwrap();
        let mut config = crate::ci::config::fixture();
        config.host.host_root = directory.path().join("host");
        config.host.brew_root = directory.path().join("brew");
        let rustup_source = config.host.brew_root.join("opt/rustup/libexec/bin/rustup");
        fs::create_dir_all(rustup_source.parent().unwrap()).unwrap();
        fs::write(&rustup_source, b"#!/bin/sh\n").unwrap();

        let process = Process::recording(directory.path(), Recording::default());
        ToolchainInstaller::new(&config, &process)
            .install_rust_toolchain()
            .unwrap();

        let recorded = process.recorded().unwrap();
        let args_list: Vec<Vec<&str>> = recorded
            .steps()
            .iter()
            .map(|step| step.args.iter().map(String::as_str).collect())
            .collect();
        let nightly = config.pins.nightly_toolchain.as_str();
        assert!(args_list.contains(&vec![
            "toolchain",
            "install",
            nightly,
            "--component",
            "rustfmt,rust-src",
            "--target",
            "wasm32-unknown-unknown"
        ]));
        let stable = config.pins.stable_toolchain.as_str();
        assert!(
            args_list.contains(&vec![
                "toolchain",
                "install",
                stable,
                "--component",
                "rust-src"
            ]),
            "must install pinned stable toolchain {stable}: {args_list:?}"
        );
        assert!(
            args_list.contains(&vec!["default", stable]),
            "must set rustup default to {stable}: {args_list:?}"
        );
        assert!(
            args_list.contains(&vec![
                "component",
                "add",
                "clippy",
                "llvm-tools-preview",
                "rustfmt",
                "rust-src",
                "--toolchain",
                stable,
            ]),
            "must install pinned components explicitly against {stable}: {args_list:?}"
        );
        for target in stable_targets() {
            assert!(
                args_list.contains(&vec!["target", "add", target, "--toolchain", stable]),
                "must install target {target} on {stable}: {args_list:?}"
            );
        }
        assert!(
            recorded
                .steps()
                .iter()
                .all(|step| !step.env.contains_key("RUSTUP_TOOLCHAIN")),
            "rustup setup must clear RUSTUP_TOOLCHAIN so an inherited override cannot redirect it"
        );
    }

    #[cfg(unix)]
    #[test]
    fn provision_repairs_a_missing_target_and_passes_the_preflight_check() {
        use std::{collections::BTreeMap, ffi::OsString};

        let directory = tempfile::tempdir().unwrap();
        let mut config = crate::ci::config::fixture();
        config.host.host_root = directory.path().join("host");
        config.host.brew_root = directory.path().join("brew");
        let state_dir = directory.path().join("rustup-state");
        fs::create_dir_all(&state_dir).unwrap();

        let stable = config.pins.stable_toolchain.clone();
        let nightly = config.pins.nightly_toolchain.clone();
        fs::write(
            state_dir.join("default"),
            format!("{stable}-aarch64-apple-darwin\n"),
        )
        .unwrap();
        fs::write(
            state_dir.join("toolchains"),
            format!("{stable}-aarch64-apple-darwin\n{nightly}-aarch64-apple-darwin\n"),
        )
        .unwrap();
        let initial_components = crate::consts::MAC_STABLE_COMPONENTS
            .iter()
            .map(|(_, prefix)| {
                if *prefix == "rust-src" {
                    (*prefix).to_owned()
                } else {
                    format!("{prefix}-aarch64-apple-darwin")
                }
            })
            .collect::<Vec<_>>()
            .join("\n");
        fs::write(
            state_dir.join("components"),
            format!("{initial_components}\n"),
        )
        .unwrap();
        let missing_android_targets = stable_targets()
            .into_iter()
            .filter(|target| *target != "aarch64-linux-android")
            .collect::<Vec<_>>()
            .join("\n");
        fs::write(
            state_dir.join("targets"),
            format!("{missing_android_targets}\n"),
        )
        .unwrap();

        let rustup_source = config.host.brew_root.join("opt/rustup/libexec/bin/rustup");
        fs::create_dir_all(rustup_source.parent().unwrap()).unwrap();
        let body = format!(
            "#!/bin/sh\n\
             set -eu\n\
             STATE='{state}'\n\
             case \"${{1:-}}:${{2:-}}\" in\n\
               default:)\n\
                 printf '%s (default)\\n' \"$(cat \"$STATE/default\")\"\n\
                 ;;\n\
               default:*)\n\
                 printf '%s-aarch64-apple-darwin\\n' \"$2\" > \"$STATE/default\"\n\
                 ;;\n\
               toolchain:list)\n\
                 cat \"$STATE/toolchains\"\n\
                 ;;\n\
               toolchain:install)\n\
                 printf '%s-aarch64-apple-darwin\\n' \"$3\" >> \"$STATE/toolchains\"\n\
                 ;;\n\
               component:list)\n\
                 cat \"$STATE/components\"\n\
                 ;;\n\
               component:add)\n\
                 ;;\n\
               target:list)\n\
                 cat \"$STATE/targets\"\n\
                 ;;\n\
               target:add)\n\
                 printf '%s\\n' \"$3\" >> \"$STATE/targets\"\n\
                 ;;\n\
               set:profile)\n\
                 ;;\n\
             esac\n",
            state = state_dir.display()
        );
        crate::testing::install_script(&rustup_source, &body);

        let ci_bin = config
            .host
            .host_root
            .join("home")
            .join(&config.host.ci_user)
            .join(".cargo/bin");
        let path = std::env::join_paths([
            ci_bin.as_path(),
            rustup_source.parent().unwrap(),
            Path::new("/usr/bin"),
            Path::new("/bin"),
        ])
        .unwrap();
        let mut vars = BTreeMap::new();
        vars.insert(OsString::from("PATH"), path);
        let process = Process::new(directory.path(), vars);
        let installer = ToolchainInstaller::new(&config, &process);

        let before = installer
            .verify_rust(None)
            .expect_err("a normal job on a host missing a target must fail preflight");
        let message = format!("{before:#}");
        assert!(message.contains("host does not match pins"), "{message}");
        assert!(message.contains("aarch64-linux-android"), "{message}");

        installer.install_rust_toolchain().unwrap();
        installer
            .verify_rust(None)
            .expect("provisioning must repair the missing target and pass the preflight check");
    }

    #[test]
    fn sha256_verification_rejects_modified_content() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("archive");
        fs::write(&path, b"kithara").unwrap();
        assert!(
            verify_sha256(
                &path,
                "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
            )
            .is_err()
        );
    }

    #[test]
    fn verify_rust_rejects_a_missing_nightly_pin() {
        use crate::ci::process::Recording;

        let directory = tempfile::tempdir().unwrap();
        let config = crate::ci::config::fixture();
        let stable = format!("{}-aarch64-apple-darwin", config.pins.stable_toolchain);
        let nightly = format!("{}-aarch64-apple-darwin", config.pins.nightly_toolchain);
        let components = crate::consts::MAC_STABLE_COMPONENTS
            .iter()
            .map(|(_, prefix)| {
                if *prefix == "rust-src" {
                    (*prefix).to_owned()
                } else {
                    format!("{prefix}-aarch64-apple-darwin")
                }
            })
            .collect::<Vec<_>>()
            .join("\n");
        let targets = stable_targets().join("\n");

        let recording = |toolchains: &str| {
            Recording::default()
                .with_reply(&["rustup", "default"], &format!("{stable} (default)\n"))
                .with_reply(&["rustup", "toolchain", "list"], toolchains)
                .with_reply(&["rustup", "component", "list"], &components)
                .with_reply(&["rustup", "target", "list"], &targets)
        };

        let missing_nightly = Process::recording(
            directory.path(),
            recording(&format!("{stable} (default)\n")),
        );
        let error = ToolchainInstaller::new(&config, &missing_nightly)
            .verify_rust(None)
            .expect_err("verify_rust must reject a host missing nightly_toolchain");
        let message = format!("{error:#}");
        assert!(message.contains("host does not match pins"), "{message}");
        assert!(
            message.contains(&config.pins.nightly_toolchain),
            "{message}"
        );

        for (kind, missing) in [
            ("component", "rust-src"),
            ("target", "wasm32-unknown-unknown"),
        ] {
            let partial = Process::recording(
                directory.path(),
                recording(&format!("{stable} (default)\n{nightly}\n")).with_reply(
                    &[
                        "rustup",
                        kind,
                        "list",
                        "--installed",
                        "--toolchain",
                        &config.pins.nightly_toolchain,
                    ],
                    "",
                ),
            );
            let error = ToolchainInstaller::new(&config, &partial)
                .verify_rust(None)
                .expect_err("stable installations cannot satisfy nightly requirements");
            let message = error.to_string();
            assert!(
                message.contains(&config.pins.nightly_toolchain),
                "{message}"
            );
            assert!(message.contains(missing), "{message}");
        }

        let present_nightly = Process::recording(
            directory.path(),
            recording(&format!("{stable} (default)\n{nightly}\n")),
        );
        ToolchainInstaller::new(&config, &present_nightly)
            .verify_rust(None)
            .expect("verify_rust must accept a host with both stable and nightly pins");
    }
}
