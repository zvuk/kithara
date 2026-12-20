use std::{
    env,
    ffi::OsStr,
    fs::{self, OpenOptions},
    io,
    path::{Path, PathBuf},
    process::Command,
    time::Instant,
};

use anyhow::{Context, Result, bail};
use cargo_metadata::semver::Version;
use kithara_devtools::lock::{FileLock, Wait};

use crate::ci::{config::CiPins, environment::CacheTrust, process::Process};

/// Complete a review pin before Cargo-backed CI commands use it.
pub(crate) fn ensure_nightly(process: &Process, toolchain: &str) -> Result<()> {
    // `rustup` refuses the query for a nightly it does not have, and that
    // nightly is incomplete too. The installer reports any other failure.
    let complete = process
        .capture(
            "rustup",
            &["component", "list", "--installed", "--toolchain", toolchain],
            "list installed Rust components",
        )
        .is_ok_and(|installed| {
            crate::consts::NIGHTLY_PARTS
                .iter()
                .all(|part| installed.lines().any(|line| line.starts_with(*part)))
        });
    if !complete {
        process.run(
            "rustup",
            &[
                "toolchain",
                "install",
                toolchain,
                "--profile",
                "minimal",
                "--component",
                "rustfmt",
                "--component",
                "clippy",
                "--component",
                "rust-src",
                "--target",
                "wasm32-unknown-unknown",
                "--no-self-update",
            ],
            "complete the pinned nightly toolchain",
        )?;
    }
    Ok(())
}

#[derive(Clone, Copy, Debug)]
pub(super) enum Tool {
    Nextest,
    Critcmp,
    Samply,
}

impl Tool {
    const fn cache_label(self) -> &'static str {
        match self {
            Self::Nextest => "nextest tool",
            Self::Critcmp => "critcmp tool",
            Self::Samply => "samply tool",
        }
    }

    pub(super) const fn name(self) -> &'static str {
        match self {
            Self::Nextest => "cargo-nextest",
            Self::Critcmp => "critcmp",
            Self::Samply => "samply",
        }
    }

    const fn version_args(self) -> &'static [&'static str] {
        match self {
            Self::Nextest => &["nextest", "--version"],
            Self::Critcmp | Self::Samply => &["--version"],
        }
    }
}

pub(super) fn prepare(
    process: &Process,
    pins: &CiPins,
    cargo: &str,
    tool: Tool,
) -> Result<Option<PathBuf>> {
    if process.is_recording() {
        return Ok(None);
    }
    let started = Instant::now();
    let name = tool.name();
    let label = name.trim_start_matches("cargo-");
    let version = pins.cargo_tool_version(name)?;
    Version::parse(version)
        .with_context(|| format!("{label} pin must be an exact semantic version"))?;
    let cache = cache_directory(process, label)?;
    let root = cache.join(version);
    let bin = root.join("bin");
    let executable = bin.join(format!("{name}{}", env::consts::EXE_SUFFIX));
    let installed = {
        let _lock = lock_installation(&cache, label, version)?;
        let installed = !present(&executable)?;
        if installed {
            let temp = process
                .environment_path("TMPDIR")
                .unwrap_or_else(env::temp_dir);
            let build = tempfile::tempdir_in(temp)
                .with_context(|| format!("create temporary {label} build directory"))?;
            process.run_command(
                process
                    .command(cargo)
                    .args(["install", "--locked", "--version", version, "--root"])
                    .arg(&root)
                    .arg(name)
                    .current_dir(build.path())
                    .env("CARGO_TARGET_DIR", build.path())
                    .env_remove("RUSTFLAGS")
                    .env_remove("CARGO_ENCODED_RUSTFLAGS")
                    .env_remove("RUSTDOCFLAGS")
                    .env_remove("CARGO_BUILD_TARGET"),
                &format!("install pinned {label}"),
            )?;
        }
        let actual = process.transcript(
            process.command(&executable).args(tool.version_args()),
            &format!("read cached {label} version"),
        )?;
        require_version(&actual, name, version)?;
        installed
    };
    process.note_cache(
        tool.cache_label(),
        if installed { "installed" } else { "reused" },
        format!(
            "{version} at {} in {:.1} s",
            bin.display(),
            started.elapsed().as_secs_f64()
        ),
    );
    Ok(Some(bin))
}

pub(super) fn cache_directory(process: &Process, label: &str) -> Result<PathBuf> {
    Ok(process
        .cargo_home()
        .with_context(|| format!("CI {label} needs the executor's Cargo home"))?
        .join(format!("kithara-{label}"))
        .join(CacheTrust::read(&|name| process.environment_var(name))?.as_str())
        .join(format!("{}-{}", env::consts::OS, env::consts::ARCH)))
}

pub(super) fn lock_installation(cache: &Path, label: &str, key: &str) -> Result<FileLock> {
    fs::create_dir_all(cache).with_context(|| format!("create the pinned {label} cache"))?;
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(cache.join(format!("{key}.lock")))?;
    let holder = format!("{label} {key}, pid {}", std::process::id());
    FileLock::exclusive(
        file,
        &Wait {
            subject: &format!("pinned {label} installation"),
            holder: &holder,
        },
    )
    .with_context(|| format!("lock pinned {label} installation"))
}

pub(super) fn present(executable: &Path) -> Result<bool> {
    match fs::symlink_metadata(executable) {
        Ok(metadata) if metadata.is_file() => Ok(true),
        Ok(_) => bail!(
            "job-tool cache artifact {} is not a regular file",
            executable.display()
        ),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => {
            Err(error).with_context(|| format!("inspect job-tool cache {}", executable.display()))
        }
    }
}

fn require_version(actual: &str, name: &str, version: &str) -> Result<()> {
    let mut words = actual.split_whitespace();
    if words.next() != Some(name) || words.next() != Some(version) {
        bail!(
            "{} version mismatch: expected {version}, got {actual}",
            name.trim_start_matches("cargo-")
        );
    }
    Ok(())
}

pub(super) fn prepend(command: &mut Command, bin: &Path) -> Result<()> {
    let path = command
        .get_envs()
        .find_map(|(name, value)| (name == "PATH").then(|| value.map(OsStr::to_os_string)))
        .unwrap_or_else(|| env::var_os("PATH"));
    let mut paths = vec![bin.to_path_buf()];
    if let Some(path) = path {
        paths.extend(env::split_paths(&path));
    }
    command.env(
        "PATH",
        env::join_paths(paths).context("scope the pinned job-tool PATH")?,
    );
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::{
        ci::config::fixture,
        testing::{install_copy, install_double},
    };

    #[test]
    fn pinned_job_tools_reuse_the_versioned_installation_without_cargo_install() {
        for tool in [Tool::Critcmp, Tool::Samply] {
            let name = tool.name();
            let temp = tempfile::tempdir().unwrap();
            let cargo_home = temp.path().join("cargo");
            let pins = fixture().pins;
            let version = pins.cargo_tool_version(name).unwrap();
            let bin = cargo_home
                .join(format!("kithara-{name}"))
                .join("review")
                .join(format!("{}-{}", env::consts::OS, env::consts::ARCH))
                .join(version)
                .join("bin");
            fs::create_dir_all(&bin).unwrap();
            let fake = install_double(&temp.path().join("double"), name);
            let installed = bin.join(format!("{name}{}", env::consts::EXE_SUFFIX));
            install_copy(&fake, &installed);
            let trace = temp.path().join("trace");
            let process = Process::new(
                temp.path(),
                BTreeMap::from([
                    ("CARGO_HOME".into(), cargo_home.into_os_string()),
                    ("KITHARA_CACHE_TRUST".into(), "review".into()),
                    (
                        "KITHARA_TEST_STDOUT".into(),
                        format!("{name} {version}\n").into(),
                    ),
                    ("KITHARA_TEST_TRACE".into(), trace.clone().into_os_string()),
                ]),
            );
            for _ in 0..2 {
                assert_eq!(
                    prepare(&process, &pins, "missing-cargo", tool).unwrap(),
                    Some(bin.clone())
                );
            }
            assert_eq!(fs::read_to_string(trace).unwrap(), "--version\n--version\n");
            assert!(installed.is_file());
            assert!(require_version(&format!("{name} 99"), name, version).is_err());
        }
    }
}

#[cfg(test)]
mod nightly_tests {
    use super::*;
    use crate::ci::process::Recording;

    fn nightly_query(reply: &str) -> Recording {
        Recording::default().with_reply(
            &["rustup", "component", "list", "--installed", "--toolchain"],
            reply,
        )
    }

    /// A provisioned host must not reach the installer: the query is read-only,
    /// and the installer needs the network.
    #[test]
    fn a_complete_nightly_costs_one_read_only_query() {
        /// What `rustup component list --installed` prints for a nightly that
        /// rebuilds `std` for WASM.
        const COMPLETE_NIGHTLY: &str = "rustfmt-aarch64-apple-darwin\nclippy-aarch64-apple-darwin\nrust-src\nrust-std-wasm32-unknown-unknown\n";

        let process = Process::recording(Path::new("checkout"), nightly_query(COMPLETE_NIGHTLY));

        ensure_nightly(&process, "nightly-2026-09-30").unwrap();

        let recording = process.recorded().unwrap();
        let steps = recording.steps();
        assert_eq!(steps.len(), 1, "{steps:?}");
        assert_eq!(steps[0].program, "rustup");
        assert_eq!(
            steps[0].args,
            [
                "component",
                "list",
                "--installed",
                "--toolchain",
                "nightly-2026-09-30",
            ]
        );
    }

    /// A host meets a new pin with a bare nightly, or with none. The lane
    /// completes the nightly itself: a host is provisioned from the default
    /// branch, so a review ref cannot wait for that.
    #[test]
    fn a_nightly_without_the_wasm_parts_is_completed() {
        for installed in [
            "",
            "rustc-aarch64-apple-darwin\nrust-src\n",
            "rustc-aarch64-apple-darwin\nrust-std-wasm32-unknown-unknown\n",
            "rust-src\nrust-std-wasm32-unknown-unknown\n",
            "rustfmt-aarch64-apple-darwin\nclippy-aarch64-apple-darwin\nrust-src\n",
        ] {
            let process = Process::recording(Path::new("checkout"), nightly_query(installed));

            ensure_nightly(&process, "nightly-2026-09-30").unwrap();

            let recording = process.recorded().unwrap();
            let steps = recording.steps();
            assert_eq!(steps.len(), 2, "installed: {installed:?}");
            assert_eq!(steps[0].program, "rustup");
            assert_eq!(
                steps[0].args,
                [
                    "component",
                    "list",
                    "--installed",
                    "--toolchain",
                    "nightly-2026-09-30"
                ]
            );
            assert_eq!(steps[1].program, "rustup");
            assert_eq!(
                steps[1].args,
                [
                    "toolchain",
                    "install",
                    "nightly-2026-09-30",
                    "--profile",
                    "minimal",
                    "--component",
                    "rustfmt",
                    "--component",
                    "clippy",
                    "--component",
                    "rust-src",
                    "--target",
                    "wasm32-unknown-unknown",
                    "--no-self-update",
                ]
            );
        }
    }
}
