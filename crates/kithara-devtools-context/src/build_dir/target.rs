use std::path::Path;

use anyhow::{Result, bail};

/// # Errors
/// Returns an error if the checkout target cannot be replaced.
#[cfg(unix)]
pub fn expose_build_target(checkout: &Path, build: &Path) -> Result<()> {
    use std::{fs, os::unix::fs::symlink};

    use anyhow::Context;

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
    symlink(build, &target).with_context(|| {
        format!(
            "linking stable CI target {} to {}",
            target.display(),
            build.display()
        )
    })
}

/// # Errors
/// Returns an error without changing the checkout on unsupported platforms.
#[cfg(not(unix))]
pub fn expose_build_target(_checkout: &Path, _build: &Path) -> Result<()> {
    bail!("CI target links require Unix")
}

#[cfg(all(test, not(unix)))]
mod tests {
    use std::fs;

    #[test]
    fn unsupported_links_preserve_the_checkout_target() {
        let root = tempfile::tempdir().unwrap();
        let target = root.path().join("target");
        fs::create_dir(&target).unwrap();
        let file = target.join("artifact");
        fs::write(&file, b"saved").unwrap();
        assert!(super::expose_build_target(root.path(), &root.path().join("build")).is_err());
        assert_eq!(fs::read(file).unwrap(), b"saved");
    }
}
