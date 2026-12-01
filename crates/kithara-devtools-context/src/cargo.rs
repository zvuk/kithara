//! Compiler selection and loader paths for native Cargo executables.

use std::{
    env,
    ffi::{OsStr, OsString},
    path::{Path, PathBuf},
    process::Command,
};

use anyhow::{Context, Result, ensure};

/// Cargo's directory layout for a built executable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExecutableLayout<'a> {
    /// Legacy flat layout (`<profile>/deps/<bin>`, `<profile>/examples/<bin>`,
    /// or `<profile>/<bin>`).
    Legacy {
        /// Owning `<target>/<profile>` directory.
        profile_dir: &'a Path,
    },
    /// Cargo 1.100+ unit-dir layout (`<profile>/build/<pkg>/<hash>/out/<bin>`).
    UnitDir {
        /// Owning `<target>/<profile>` directory.
        profile_dir: &'a Path,
        /// Unit directory `<profile>/build/<pkg>/<hash>` holding `fingerprint/` and `out/`.
        unit_dir: &'a Path,
    },
}

impl<'a> ExecutableLayout<'a> {
    /// Returns the owning Cargo profile directory (`<target>/<profile>`).
    #[must_use]
    pub const fn profile_dir(self) -> &'a Path {
        match self {
            Self::Legacy { profile_dir } | Self::UnitDir { profile_dir, .. } => profile_dir,
        }
    }
}

/// Inspect the Cargo layout owning `executable`.
///
/// Handles both legacy (`<profile>/deps/<bin>`, `<profile>/examples/<bin>`,
/// `<profile>/<bin>`) and Cargo 1.100+ unit-dir
/// (`<profile>/build/<pkg>/<hash>/out/<bin>`) layouts.
///
/// # Errors
/// Returns an error when `executable` is relative or lacks a parent profile
/// directory.
pub fn executable_layout(executable: &Path) -> Result<ExecutableLayout<'_>> {
    ensure!(
        executable.is_absolute(),
        "Cargo executable path must be absolute"
    );
    let directory = executable.parent().context("Cargo executable directory")?;
    match directory.file_name().and_then(OsStr::to_str) {
        Some("deps" | "examples") => {
            let profile_dir = directory.parent().context("Cargo profile directory")?;
            Ok(ExecutableLayout::Legacy { profile_dir })
        }
        Some("out") => {
            if let Some(unit_dir) = directory.parent()
                && let Some(profile_dir) = directory
                    .ancestors()
                    .nth(3)
                    .filter(|ancestor| ancestor.file_name() == Some(OsStr::new("build")))
                    .and_then(Path::parent)
            {
                return Ok(ExecutableLayout::UnitDir {
                    profile_dir,
                    unit_dir,
                });
            }
            Ok(ExecutableLayout::Legacy {
                profile_dir: directory,
            })
        }
        _ => Ok(ExecutableLayout::Legacy {
            profile_dir: directory,
        }),
    }
}

/// Resolve the Cargo profile directory (`<target>/<profile>`) owning `executable`.
///
/// # Errors
/// Returns an error when `executable` is relative or lacks a parent profile
/// directory.
pub fn profile_dir(executable: &Path) -> Result<&Path> {
    executable_layout(executable).map(ExecutableLayout::profile_dir)
}

/// Build the loader environment entry for a Cargo executable.
///
/// `target_libdir` is its compiler's `rustc --print target-libdir` result.
/// Existing search paths are retained.
///
/// # Errors
/// Returns an error for relative artifact or sysroot paths, a missing profile
/// directory, or paths that cannot be joined into an environment variable.
pub fn library_path(executable: &Path, target_libdir: &Path) -> Result<(&'static str, OsString)> {
    ensure!(
        target_libdir.is_absolute(),
        "rustc target library directory must be absolute"
    );
    let profile = profile_dir(executable)?;
    let variable = if cfg!(target_os = "macos") {
        "DYLD_FALLBACK_LIBRARY_PATH"
    } else if cfg!(windows) {
        "PATH"
    } else {
        "LD_LIBRARY_PATH"
    };
    let mut paths = vec![
        profile.join("deps"),
        profile.to_path_buf(),
        target_libdir.into(),
    ];
    if let Some(existing) = env::var_os(variable) {
        paths.extend(env::split_paths(&existing));
    } else if cfg!(target_os = "macos") {
        if let Some(home) = env::var_os("HOME") {
            paths.push(PathBuf::from(home).join("lib"));
        }
        paths.extend([PathBuf::from("/usr/local/lib"), PathBuf::from("/usr/lib")]);
    }
    Ok((variable, env::join_paths(paths)?))
}

/// Build a command for Cargo's selected Rust compiler.
///
/// `RUSTC` takes precedence over `CARGO_BUILD_RUSTC`, then `configured` supplies
/// the compiler program when neither environment override is present.
#[must_use]
pub fn rustc<P: AsRef<OsStr>>(configured: P) -> Command {
    let program = env::var_os("RUSTC")
        .or_else(|| env::var_os("CARGO_BUILD_RUSTC"))
        .unwrap_or_else(|| configured.as_ref().to_os_string());
    Command::new(program)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "invoked by the compiler precedence parent"]
    fn selected_compiler_child() {
        assert_eq!(
            rustc("configured-rustc").get_program(),
            env::var_os("KITHARA_TEST_EXPECTED_RUSTC").expect("expected compiler")
        );
    }

    #[test]
    fn compiler_selection_obeys_cargo_environment_precedence() -> Result<()> {
        for (rustc, build_rustc, expected) in [
            (None, None, "configured-rustc"),
            (Some("explicit-rustc"), None, "explicit-rustc"),
            (None, Some("build-rustc"), "build-rustc"),
            (
                Some("explicit-rustc"),
                Some("build-rustc"),
                "explicit-rustc",
            ),
        ] {
            let mut command = Command::new(env::current_exe()?);
            command
                .args(crate::common::child_test_args(
                    module_path!(),
                    "selected_compiler_child",
                ))
                .env_remove("RUSTC")
                .env_remove("CARGO_BUILD_RUSTC")
                .env("KITHARA_TEST_EXPECTED_RUSTC", expected);
            if let Some(program) = rustc {
                command.env("RUSTC", program);
            }
            if let Some(program) = build_rustc {
                command.env("CARGO_BUILD_RUSTC", program);
            }
            let output = command.output()?;
            assert!(
                output.status.success(),
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        }
        Ok(())
    }

    #[test]
    fn loader_path_uses_the_artifact_profile_and_preserves_inherited_paths() -> Result<()> {
        let root = tempfile::tempdir()?;
        let profile = root.path().join("target/custom profile");
        let libdir = root.path().join("toolchain/lib");
        for relative in [
            "program",
            "deps/program-hash",
            "examples/program",
            "build/pkg/hash/out/program-hash",
        ] {
            let (variable, libraries) = library_path(&profile.join(relative), &libdir)?;
            let paths = env::split_paths(&libraries).collect::<Vec<_>>();
            assert_eq!(
                &paths[..3],
                &[profile.join("deps"), profile.clone(), libdir.clone()]
            );
            if let Some(existing) = env::var_os(variable) {
                assert_eq!(&paths[3..], env::split_paths(&existing).collect::<Vec<_>>());
            } else if cfg!(target_os = "macos") {
                assert!(
                    paths.ends_with(&[PathBuf::from("/usr/local/lib"), PathBuf::from("/usr/lib")])
                );
            }
        }
        Ok(())
    }

    #[test]
    fn profile_dir_resolves_legacy_and_unit_dir_layouts() -> Result<()> {
        let root = tempfile::tempdir()?;
        let profile = root.path().join("target/test-release");
        for relative in [
            "fake-tool",
            "deps/xtask-0123456789abcdef",
            "examples/demo",
            "build/xtask/7580ee8a71fcc33e/out/xtask-7580ee8a71fcc33e",
        ] {
            assert_eq!(profile_dir(&profile.join(relative))?, profile.as_path());
        }
        assert!(profile_dir(Path::new("relative/deps/xtask")).is_err());
        Ok(())
    }

    #[test]
    fn loader_path_rejects_relative_artifact_and_sysroot_paths() -> Result<()> {
        let root = tempfile::tempdir()?;
        assert!(library_path(Path::new("program"), root.path()).is_err());
        assert!(library_path(&root.path().join("program"), Path::new("")).is_err());
        Ok(())
    }
}
