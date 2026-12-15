use std::{
    io::{BufRead, BufReader},
    path::{Component, Path, PathBuf},
    process::{Command, Stdio},
    sync::OnceLock,
};

use anyhow::{Context, Result, bail};

use crate::Ctx;

/// Project name from `.config/xtask.toml` (`[project] name`), used to namespace
/// scratch / cache / temp dirs so the reusable xtask carries no project-name
/// literals. Resolved once from the Cargo workspace; falls back to `xtask`
/// when unreadable.
pub fn project_name() -> &'static str {
    static NAME: OnceLock<String> = OnceLock::new();
    NAME.get_or_init(|| {
        let resolved = Ctx::load()
            .map(|ctx| ctx.config.project.name)
            .unwrap_or_default();
        if resolved.is_empty() {
            "xtask".to_string()
        } else {
            resolved
        }
    })
    .as_str()
}

/// The nightly channel the repository pins. CI exports it from
/// `.config/ci-pins.toml`; a plain `nightly` is the local-development default.
#[must_use]
pub fn nightly_toolchain() -> String {
    std::env::var("KITHARA_NIGHTLY_TOOLCHAIN")
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "nightly".to_owned())
}

/// Check that an external tool is available.
///
/// # Errors
///
/// Returns an error if `tool` cannot be executed successfully with `args`.
pub fn check_tool(tool: &str, args: &[&str], install_hint: &str) -> Result<()> {
    let ok = Command::new(tool)
        .args(args)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success());
    if !ok {
        bail!("{tool} not found. Install with: {install_hint}");
    }
    Ok(())
}

/// Refuse to proceed with destructive autofix when there are uncommitted
/// changes in the working tree at `root`. Mirrors `cargo fmt` / `cargo fix` UX:
/// the user can override with `--allow-dirty` once they understand that
/// our edits will mix with their own.
///
/// `scope_label` identifies the caller in the error message (e.g. "typos").
///
/// # Errors
///
/// Returns an error if the git status command fails or the worktree is dirty
/// while `allow_dirty` is false.
pub fn ensure_clean_tree(root: &Path, allow_dirty: bool, scope_label: &str) -> Result<()> {
    if allow_dirty {
        return Ok(());
    }
    let output = Command::new("git")
        .args(["status", "--porcelain"])
        .current_dir(root)
        .output()
        .context("failed to run `git status --porcelain`")?;
    if !output.status.success() {
        bail!(
            "`git status --porcelain` failed (exit {:?}); cannot verify working tree is clean",
            output.status.code()
        );
    }
    if !output.stdout.is_empty() {
        let preview: String = String::from_utf8_lossy(&output.stdout)
            .lines()
            .take(5)
            .collect::<Vec<_>>()
            .join("\n");
        bail!(
            "{scope_label} --fix refuses to run on a dirty working tree.\n\
             Commit or stash your changes first, or pass --allow-dirty to mix our edits in.\n\
             First few uncommitted entries:\n{preview}"
        );
    }
    Ok(())
}

/// Check whether a Rust target is installed (via `rustup`).
///
/// # Errors
///
/// Returns an error if `rustup target list --installed` cannot be executed or
/// its output cannot be read.
pub fn check_rust_target(target: &str) -> Result<bool> {
    let output = Command::new("rustup")
        .args(["target", "list", "--installed"])
        .output()
        .context("failed to run rustup target list --installed")?;
    let reader = BufReader::new(output.stdout.as_slice());
    for line in reader.lines() {
        if line.context("reading rustup output")? == target {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Resolves `.` and `..` lexically without touching the filesystem.
///
/// `Component::RootDir` and `Prefix` are kept as ordinary components so a path
/// that climbs within an absolute root stays absolute, while a leading relative
/// `..` with nothing to pop is dropped.
#[must_use]
pub fn normalize_lexical_path(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::normalize_lexical_path;

    #[test]
    fn drops_current_directory_components() {
        assert_eq!(
            normalize_lexical_path(Path::new("a/./b/.")),
            Path::new("a/b")
        );
    }

    #[test]
    fn resolves_parent_directory_components() {
        assert_eq!(
            normalize_lexical_path(Path::new("a/b/../c")),
            Path::new("a/c")
        );
    }

    #[test]
    fn keeps_absolute_root_when_clamping_inside_it() {
        assert_eq!(
            normalize_lexical_path(Path::new("/a/../b")),
            Path::new("/b")
        );
    }

    #[test]
    fn drops_leading_relative_parent_when_nothing_remains() {
        assert_eq!(
            normalize_lexical_path(Path::new("../foo")),
            Path::new("foo")
        );
    }
}
