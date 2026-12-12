use std::path::Path;

use anyhow::{Context, Result};

/// Give `path` the mode a Unix machine would enforce.
///
/// Off Unix there is no mode to give: the provisioning this serves never runs
/// there, and a file the check-only lane never creates has nothing to protect.
pub(super) fn set_mode(path: &Path, mode: u32) -> Result<()> {
    platform::apply(path, mode).with_context(|| format!("restricting {}", path.display()))
}

#[cfg(unix)]
mod platform {
    use std::{fs, os::unix::fs::PermissionsExt, path::Path};

    use anyhow::Result;

    pub(super) fn apply(path: &Path, mode: u32) -> Result<()> {
        fs::set_permissions(path, fs::Permissions::from_mode(mode))?;
        Ok(())
    }
}

#[cfg(not(unix))]
mod platform {
    use std::path::Path;

    use anyhow::Result;

    pub(super) fn apply(_path: &Path, _mode: u32) -> Result<()> {
        Ok(())
    }
}
