use std::{
    ffi::OsStr,
    fs::{self, File},
    io::ErrorKind,
    path::{Component, Path, PathBuf},
    process,
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use fs4::TryLockError;
use tracing::{info, warn};

use super::{BuildTree, Claim};
use crate::{build_cache::lock_beside, lease::Lease, lock::FileLock};

#[derive(Debug)]
pub struct BuildDir {
    tree: &'static BuildTree,
    path: PathBuf,
    sources: Option<Claim>,
    _apple_derived_data_lease: Option<Lease>,
    _lease: Lease,
    _slot: FileLock,
}

impl BuildDir {
    /// # Errors
    /// Returns an error if the slot, lease, alias, or reports are unavailable.
    pub fn acquire(
        tree: &'static BuildTree,
        alias: &Path,
        slots: &Path,
        lane: &str,
        window: Duration,
    ) -> Result<Self> {
        ensure!(
            alias.file_name() == Some(OsStr::new(tree.cache.build_alias)),
            "{} names no build alias: an executor names `<root>/{}` and the lane builds behind it",
            alias.display(),
            tree.cache.build_alias
        );
        validate(lane)?;
        let (path, slot) = take(slots, lane)?;
        let lease = tree
            .cache
            .protocol
            .hold(&path)
            .with_context(|| format!("leasing build {}", path.display()))?;
        let apple_derived_data_lease = hold_existing_apple_derived_data(tree, &path)?;
        point(tree, alias, &path)?;
        if let Err(error) = tree.collect(&path, window) {
            warn!(
                "{error:#}; build {} keeps every unit it holds",
                path.display()
            );
        }
        tree.clear(&path)?;
        Ok(Self {
            tree,
            path,
            sources: None,
            _apple_derived_data_lease: apple_derived_data_lease,
            _lease: lease,
            _slot: slot,
        })
    }

    /// # Errors
    /// Returns an error on a repeated claim or a failed restore or claim.
    pub fn claim_after<T, F: FnOnce() -> Result<T>>(
        &mut self,
        checkout: &Path,
        restore: F,
    ) -> Result<T> {
        ensure!(
            self.sources.is_none(),
            "the build already claims its checkout"
        );
        (self.tree.recover)(&self.path)?;
        let restored = restore()?;
        self.sources = Some(self.tree.claim(checkout, &self.path)?);
        Ok(restored)
    }

    /// # Errors
    /// Returns an error if reports cannot be read or copied.
    pub fn copy_timings(&self, to: &Path) -> Result<bool> {
        self.tree.copy(&self.path, to)
    }

    #[must_use]
    pub fn path(&self) -> &Path {
        self.path.as_path()
    }
}

fn hold_existing_apple_derived_data(tree: &BuildTree, slot: &Path) -> Result<Option<Lease>> {
    let Some(derived) = tree.cache.apple_derived_data_beside(slot) else {
        return Ok(None);
    };
    match fs::symlink_metadata(&derived) {
        Ok(metadata) if metadata.file_type().is_dir() => tree
            .cache
            .protocol
            .hold(&derived)
            .with_context(|| format!("leasing sibling DerivedData {}", derived.display()))
            .map(Some),
        Ok(_) => Ok(None),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => {
            Err(error).with_context(|| format!("reading sibling DerivedData {}", derived.display()))
        }
    }
}

fn validate(lane: &str) -> Result<()> {
    let plain = matches!(
        Path::new(lane).components().collect::<Vec<_>>().as_slice(),
        [Component::Normal(name)] if *name == OsStr::new(lane)
    );
    ensure!(
        plain && !lane.starts_with('.'),
        "`{lane}` is not a lane: one plain name, not hidden"
    );
    Ok(())
}

fn take(slots: &Path, lane: &str) -> Result<(PathBuf, FileLock)> {
    fs::create_dir_all(slots)
        .with_context(|| format!("creating lane slots in {}", slots.display()))?;
    for index in 0..usize::MAX {
        let slot = slots.join(format!("{lane}-{index}"));
        let lock = lock_beside(&slot);
        let file = File::options()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&lock)
            .with_context(|| format!("opening lane slot lock {}", lock.display()))?;
        match FileLock::try_exclusive(file) {
            Ok(held) => {
                info!("building in lane slot {}", slot.display());
                return Ok((slot, held));
            }
            Err(TryLockError::WouldBlock) => {}
            Err(TryLockError::Error(error)) => {
                return Err(error).with_context(|| format!("locking lane slot {}", slot.display()));
            }
        }
    }
    bail!("every slot of lane {lane} in {} is held", slots.display())
}

fn point(tree: &BuildTree, alias: &Path, build: &Path) -> Result<()> {
    match fs::symlink_metadata(alias) {
        Ok(metadata) if metadata.file_type().is_symlink() => {}
        Ok(_) => {
            let aside = tree.cache.aside(alias)?;
            fs::rename(alias, &aside)
                .with_context(|| format!("moving the build at {} aside", alias.display()))?;
            warn!(
                "{} was a build, not a link; moved aside to {} for the build cache to remove",
                alias.display(),
                aside.display()
            );
        }
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => {
            return Err(error).with_context(|| format!("reading {}", alias.display()));
        }
    }
    let staged = alias.with_file_name(format!(".{}-{}", tree.cache.build_alias, process::id()));
    match fs::remove_file(&staged) {
        Ok(()) => {}
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => {
            return Err(error).with_context(|| format!("removing {}", staged.display()));
        }
    }
    link_platform::link(build, &staged).with_context(|| format!("linking {}", staged.display()))?;
    fs::rename(&staged, alias)
        .with_context(|| format!("pointing {} at {}", alias.display(), build.display()))
}

#[cfg(unix)]
mod link_platform {
    use std::{io, path::Path};

    pub(super) fn link(target: &Path, at: &Path) -> io::Result<()> {
        std::os::unix::fs::symlink(target, at)
    }
}

#[cfg(windows)]
mod link_platform {
    use std::{io, path::Path};

    pub(super) fn link(target: &Path, at: &Path) -> io::Result<()> {
        std::os::windows::fs::symlink_dir(target, at)
    }
}
