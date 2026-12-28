use std::{
    io::{BufRead, BufReader},
    path::Path,
    process::{Command, Stdio},
    sync::OnceLock,
};

use anyhow::{Context, Result, bail};

use crate::{Ctx, common::tools::ToolsConfig, git};

/// Project name from `.config/xtask.toml`, falling back to `xtask`.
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

/// Pinned nightly channel, defaulting to `nightly`.
#[must_use]
pub fn nightly_toolchain() -> String {
    std::env::var("KITHARA_NIGHTLY_TOOLCHAIN")
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "nightly".to_owned())
}

/// # Errors
/// Fails if `tool` does not succeed with `args`.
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

/// Refuses destructive autofix on a dirty tree unless `allow_dirty` is true.
///
/// # Errors
/// Fails if git status fails or the tree is dirty.
pub fn ensure_clean_tree(root: &Path, allow_dirty: bool, scope_label: &str) -> Result<()> {
    if allow_dirty {
        return Ok(());
    }
    let output = git::command(root, &ToolsConfig::load(root)?)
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

/// # Errors
/// Fails if `rustup` cannot run or its output is unreadable.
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

#[cfg(test)]
mod tests {
    use std::{fs, io};

    use anyhow::Result;

    use super::ensure_clean_tree;

    #[test]
    fn clean_tree_check_requires_the_configured_git() -> Result<()> {
        let root = tempfile::tempdir()?;
        fs::create_dir(root.path().join(".config"))?;
        fs::write(
            root.path().join(crate::consts::PROJECT_CONFIG_REL),
            "[tools.git]\nprogram = 'bin/missing-git'\n",
        )?;
        ensure_clean_tree(root.path(), true, "test")?;
        let error = ensure_clean_tree(root.path(), false, "test").unwrap_err();
        assert_eq!(
            error.downcast_ref::<io::Error>().map(io::Error::kind),
            Some(io::ErrorKind::NotFound)
        );
        Ok(())
    }
}
