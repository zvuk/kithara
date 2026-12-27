use std::{fs, io::ErrorKind, path::Path};

use anyhow::{Context, Result};

use super::BuildTree;

impl BuildTree {
    pub(super) fn clear(&self, dir: &Path) -> Result<()> {
        for target in self.targets(dir)? {
            let reports = target.join(self.timings_dir);
            match fs::remove_dir_all(&reports) {
                Ok(()) => {}
                Err(error) if error.kind() == ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(error).with_context(|| format!("removing {}", reports.display()));
                }
            }
        }
        Ok(())
    }

    pub(super) fn copy(&self, dir: &Path, to: &Path) -> Result<bool> {
        match fs::remove_dir_all(to) {
            Ok(()) => {}
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => return Err(error).with_context(|| format!("removing {}", to.display())),
        }
        let mut copied = false;
        for target in self.targets(dir)? {
            let report = target.join(self.timings_dir).join(self.timing_file);
            match fs::metadata(&report) {
                Ok(metadata) if metadata.is_file() => {
                    let relative = target.strip_prefix(dir).with_context(|| {
                        format!("making {} relative to {}", target.display(), dir.display())
                    })?;
                    let destination = to.join(relative).join(self.timings_dir);
                    fs::create_dir_all(&destination)
                        .with_context(|| format!("creating {}", destination.display()))?;
                    let destination = destination.join(self.timing_file);
                    fs::copy(&report, &destination).with_context(|| {
                        format!("copying {} to {}", report.display(), destination.display())
                    })?;
                    copied = true;
                }
                Ok(_) => {}
                Err(error) if error.kind() == ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(error).with_context(|| format!("reading {}", report.display()));
                }
            }
        }
        Ok(copied)
    }
}
