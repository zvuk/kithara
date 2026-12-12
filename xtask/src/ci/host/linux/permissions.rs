use std::path::Path;

use anyhow::{Context, Result};

/// Give `path` the mode a Unix machine would enforce.
///
/// Off Unix there is no mode to give: the provisioning this serves never runs
/// there, and a file the check-only lane never creates has nothing to protect.
pub(super) fn set_mode(path: &Path, mode: u32) -> Result<()> {
    apply(path, mode).with_context(|| format!("restricting {}", path.display()))
}

#[cfg(unix)]
fn apply(path: &Path, mode: u32) -> Result<()> {
    use std::{fs, os::unix::fs::PermissionsExt};

    fs::set_permissions(path, fs::Permissions::from_mode(mode))?;
    Ok(())
}

#[cfg(not(unix))]
fn apply(_path: &Path, _mode: u32) -> Result<()> {
    Ok(())
}
