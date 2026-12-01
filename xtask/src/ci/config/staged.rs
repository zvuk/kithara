use std::{
    fs,
    io::Write as _,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result};

pub(crate) struct StagedToml {
    file: tempfile::NamedTempFile,
    label: &'static str,
    pub(crate) target: PathBuf,
}

impl StagedToml {
    pub(crate) fn path(&self) -> &Path {
        self.file.path()
    }

    pub(crate) fn persist(self) -> Result<()> {
        self.file
            .persist(&self.target)
            .map_err(|error| error.error)
            .with_context(|| format!("publishing {} {}", self.label, self.target.display()))?;
        Ok(())
    }
}

pub(crate) fn stage_toml(target: &Path, label: &'static str, text: &str) -> Result<StagedToml> {
    let parent = target
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .with_context(|| format!("{label} path has no parent directory: {}", target.display()))?;
    let file_name = target
        .file_name()
        .and_then(|name| name.to_str())
        .with_context(|| format!("{label} path has no UTF-8 file name: {}", target.display()))?;
    let mut file = tempfile::Builder::new()
        .prefix(&format!(".{file_name}."))
        .suffix(".tmp")
        .tempfile_in(parent)
        .with_context(|| format!("staging {label} in {}", parent.display()))?;
    file.write_all(text.as_bytes())
        .and_then(|()| file.as_file().sync_all())
        .with_context(|| format!("writing staged {label} {}", file.path().display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        fs::set_permissions(file.path(), fs::Permissions::from_mode(0o644)).with_context(|| {
            format!(
                "setting permissions on staged {label} {}",
                file.path().display()
            )
        })?;
    }
    Ok(StagedToml {
        file,
        label,
        target: target.to_path_buf(),
    })
}
