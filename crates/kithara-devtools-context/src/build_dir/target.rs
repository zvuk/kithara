use std::{fs, path::Path};

use anyhow::{Context, Result, bail};

/// # Errors
/// Returns an error if the checkout target cannot be replaced.
pub fn expose_build_target(checkout: &Path, build: &Path) -> Result<()> {
    let target = checkout.join("target");
    match fs::symlink_metadata(&target) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            fs::remove_file(&target)
                .with_context(|| format!("replacing stale CI target link {}", target.display()))?;
        }
        Ok(metadata) if metadata.is_dir() => {
            fs::remove_dir_all(&target)
                .with_context(|| format!("removing legacy checkout target {}", target.display()))?;
        }
        Ok(_) => bail!("CI target path is not a directory: {}", target.display()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(error)
                .with_context(|| format!("reading CI target link {}", target.display()));
        }
    }
    target_link::create(build, &target)
}

#[cfg(unix)]
mod target_link {
    use std::path::Path;

    use anyhow::{Context, Result};

    pub(super) fn create(backing: &Path, target: &Path) -> Result<()> {
        std::os::unix::fs::symlink(backing, target).with_context(|| {
            format!(
                "linking stable CI target {} to {}",
                target.display(),
                backing.display()
            )
        })
    }
}

#[cfg(not(unix))]
mod target_link {
    use std::path::Path;

    use anyhow::Result;

    pub(super) fn create(_backing: &Path, _target: &Path) -> Result<()> {
        unreachable!("Windows keeps its build target in the checkout")
    }
}
