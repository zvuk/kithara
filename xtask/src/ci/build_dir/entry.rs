use std::{
    ffi::OsStr,
    fs::{self, File},
    io,
    path::{Component, Path, PathBuf},
    process,
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use fs4::TryLockError;
use kithara_devtools::{
    lease::{self, Lease},
    lock::FileLock,
};
use tracing::{info, warn};

use super::{
    sources::{Claim, claim},
    timings,
};
use crate::{ci::build_cache, consts};

/// A job's hold on its build directory: a taken, leased lane slot with the
/// alias and checkout claim. The claim settles before the lease drops, and the
/// lease drops before the slot.
#[derive(Debug, fieldwork::Fieldwork)]
#[fieldwork(opt_in, get, deref = false)]
pub(crate) struct BuildDir {
    #[field(get, vis = "pub(crate)")]
    path: PathBuf,
    _sources: Claim,
    _apple_derived_data_lease: Option<Lease>,
    _lease: Lease,
    _slot: FileLock,
}

impl BuildDir {
    /// Enters a build of `lane` under `slots`. Takes the first free slot,
    /// leases it, and points `alias` at it. Cleans old units with `window`
    /// (see [`super::garbage`]), removes old timing reports, and claims
    /// `checkout` (see [`super::sources`]).
    ///
    /// # Errors
    ///
    /// Fails if `alias` is not `build`, or `lane` is hidden or nested. Also
    /// fails if creating the slot, lease, link, claim, or report cleanup fails.
    /// Garbage pass errors are logged only.
    pub(crate) fn enter(
        checkout: &Path,
        alias: &Path,
        slots: &Path,
        lane: &str,
        window: Duration,
    ) -> Result<Self> {
        ensure!(
            alias.file_name() == Some(OsStr::new(consts::BUILD_ALIAS)),
            "{} names no build alias: an executor names `<root>/{}` and the lane builds behind it",
            alias.display(),
            consts::BUILD_ALIAS
        );
        validate(lane)?;
        let (path, slot) = take(slots, lane)?;
        let lease =
            lease::hold(&path).with_context(|| format!("leasing build {}", path.display()))?;
        let apple_derived_data_lease = hold_existing_apple_derived_data(&path)?;
        point(alias, &path)?;
        if let Err(error) = super::garbage::collect(&path, window) {
            warn!(
                "{error:#}; build {} keeps every unit it holds",
                path.display()
            );
        }
        timings::clear(&path)?;
        let sources = claim(checkout, &path)?;
        Ok(Self {
            path,
            _sources: sources,
            _apple_derived_data_lease: apple_derived_data_lease,
            _lease: lease,
            _slot: slot,
        })
    }

    /// Copies this job's timing reports out of its held slot, returning
    /// whether it wrote any.
    ///
    /// # Errors
    ///
    /// When the destination cannot be removed, the slot's targets cannot be
    /// listed, or a report cannot be read or copied.
    pub(crate) fn copy_timings(&self, to: &Path) -> Result<bool> {
        timings::copy(&self.path, to)
    }
}

fn hold_existing_apple_derived_data(slot: &Path) -> Result<Option<Lease>> {
    let Some(derived) = build_cache::apple_derived_data_beside(slot) else {
        return Ok(None);
    };
    match fs::symlink_metadata(&derived) {
        Ok(metadata) if metadata.file_type().is_dir() => lease::hold(&derived)
            .with_context(|| format!("leasing sibling DerivedData {}", derived.display()))
            .map(Some),
        Ok(_) => Ok(None),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => {
            Err(error).with_context(|| format!("reading sibling DerivedData {}", derived.display()))
        }
    }
}

/// A lane is one plain name, not hidden: an eviction in progress and a staged
/// link are.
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

/// The first slot of `lane` under `slots` no job holds, with the lock beside
/// it held. Slot `n` is `<lane>-<n>`, and its lock is never removed, so no job
/// locks a file the budget already deleted. When every slot is held, the next
/// number is a new slot: a job never waits for another's build.
fn take(slots: &Path, lane: &str) -> Result<(PathBuf, FileLock)> {
    fs::create_dir_all(slots)
        .with_context(|| format!("creating lane slots in {}", slots.display()))?;
    for index in 0..usize::MAX {
        let slot = slots.join(format!("{lane}-{index}"));
        let lock = build_cache::lock_beside(&slot);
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

/// Points `alias` at `build`. The new link is staged under a hidden name and
/// renamed over the old one, so a reader sees one link or the other.
fn point(alias: &Path, build: &Path) -> Result<()> {
    match fs::symlink_metadata(alias) {
        Ok(metadata) if metadata.file_type().is_symlink() => {}
        // Cargo made a build here for a job that named the alias as its
        // directory without entering one. The root's directories are the
        // build cache's, so it leaves the way an evicted build does.
        Ok(_) => build_cache::retire_alias(alias)?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(error).with_context(|| format!("reading {}", alias.display()));
        }
    }
    let staged = alias.with_file_name(format!(".{}-{}", consts::BUILD_ALIAS, process::id()));
    match fs::remove_file(&staged) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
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

#[cfg(test)]
mod tests {
    use std::{
        fs,
        path::{Path, PathBuf},
    };

    use kithara_devtools::lease;
    use tempfile::TempDir;

    use super::{BuildDir, point};
    use crate::{
        ci::{build_cache, build_dir::fixture::git_checkout},
        consts,
    };

    fn alias(root: &Path) -> PathBuf {
        root.join("build")
    }

    /// Enters `lane`'s build through `alias`, in a slot under `slots`, for a
    /// checkout of its own.
    fn enter_in(alias: &Path, slots: &Path, lane: &str) -> anyhow::Result<(BuildDir, TempDir)> {
        let checkout = git_checkout(&[]);
        BuildDir::enter(checkout.path(), alias, slots, lane, consts::GARBAGE_WINDOW)
            .map(|build| (build, checkout))
    }

    /// Enters `lane`'s build in a slot beside `alias`.
    fn enter(alias: &Path, lane: &str) -> anyhow::Result<(BuildDir, TempDir)> {
        enter_in(alias, alias.parent().unwrap(), lane)
    }

    #[test]
    fn entering_points_the_alias_at_the_build_directory() {
        let root = tempfile::tempdir().unwrap();

        let (build, _checkout) = enter(&alias(root.path()), "lint").unwrap();

        assert_eq!(build.path(), &root.path().join("lint-0"));
        assert_eq!(fs::read_link(alias(root.path())).unwrap(), *build.path());
        assert!(build.path().join(lease::FILE).is_file());
    }

    /// Slot entry removes earlier reports so only this job's can be uploaded,
    /// while keeping build files for reuse.
    #[test]
    fn entering_a_slot_removes_the_timing_reports_an_earlier_job_left() {
        let root = tempfile::tempdir().unwrap();
        let slot = root.path().join("lint-0");
        let timings = slot.join("cargo-timings");
        let nested_timings = slot.join("nested/cargo-timings");
        fs::create_dir_all(&timings).unwrap();
        fs::create_dir_all(&nested_timings).unwrap();
        fs::write(timings.join("cargo-timing.html"), "earlier report").unwrap();
        fs::write(
            nested_timings.join("cargo-timing.html"),
            "earlier nested report",
        )
        .unwrap();
        fs::create_dir_all(slot.join("debug")).unwrap();
        let keep = slot.join("debug/keep");
        fs::write(&keep, "build file").unwrap();

        let (_build, _checkout) = enter(&alias(root.path()), "lint").unwrap();

        assert!(
            !timings.exists(),
            "the earlier job's timing directory must go"
        );
        assert!(
            !nested_timings.exists(),
            "the earlier job's nested timing directory must go"
        );
        assert!(keep.is_file(), "slot entry must keep the build file");
    }

    #[test]
    fn the_next_build_re_points_the_alias_and_keeps_the_last_one() {
        let root = tempfile::tempdir().unwrap();
        fs::create_dir_all(root.path().join("lint-0/debug")).unwrap();
        drop(enter(&alias(root.path()), "lint").unwrap());

        let (usdt, _checkout) = enter(&alias(root.path()), "usdt").unwrap();

        assert_eq!(fs::read_link(alias(root.path())).unwrap(), *usdt.path());
        assert!(root.path().join("lint-0/debug").is_dir());
    }

    /// Runners sharing one lane build directory each use their own alias. If
    /// one job holds a slot, the next takes another slot without waiting. A
    /// released slot is reused first.
    #[test]
    fn a_held_slot_sends_the_next_job_of_the_lane_to_the_next_slot() {
        let slots = tempfile::tempdir().unwrap();
        let [first, second, third] = [(); 3].map(|()| tempfile::tempdir().unwrap());

        let (held, _checkout) = enter_in(&alias(first.path()), slots.path(), "lint").unwrap();
        let (beside, _beside) = enter_in(&alias(second.path()), slots.path(), "lint").unwrap();

        assert_eq!(held.path(), &slots.path().join("lint-0"));
        assert_eq!(beside.path(), &slots.path().join("lint-1"));
        assert_eq!(fs::read_link(alias(first.path())).unwrap(), *held.path());
        assert_eq!(fs::read_link(alias(second.path())).unwrap(), *beside.path());

        drop(held);
        let (again, _again) = enter_in(&alias(third.path()), slots.path(), "lint").unwrap();
        assert_eq!(again.path(), &slots.path().join("lint-0"));
    }

    #[test]
    fn an_entered_build_directory_is_leased() {
        let root = tempfile::tempdir().unwrap();

        let (build, _checkout) = enter(&alias(root.path()), "lint").unwrap();

        assert!(lease::evict(build.path()).unwrap().is_none());
    }

    /// A directory at the alias path came from Cargo running without entering
    /// a build. It is evicted like a cached build, so the next lane enters its
    /// own slot.
    #[test]
    fn a_directory_at_the_alias_is_moved_aside_for_the_build_cache_to_remove() {
        let root = tempfile::tempdir().unwrap();
        fs::create_dir_all(alias(root.path()).join("debug")).unwrap();

        let (build, _checkout) = enter(&alias(root.path()), "lint").unwrap();

        assert_eq!(fs::read_link(alias(root.path())).unwrap(), *build.path());
        let moved: Vec<_> = fs::read_dir(root.path())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.join("debug").is_dir())
            .collect();
        let [moved] = moved.as_slice() else {
            panic!("the build at the alias is moved, not copied or lost: {moved:?}");
        };
        assert!(
            fs::symlink_metadata(moved.join(lease::FILE))
                .unwrap()
                .file_type()
                .is_file(),
            "the moved directory holds a regular lease"
        );
        drop(build);
        build_cache::enforce_budget(&[root.path().to_path_buf()], u64::MAX).unwrap();
        assert!(!moved.exists(), "{} is left behind", moved.display());
    }

    /// A held alias lease blocks pointing and entering. The directory and its
    /// files stay.
    #[test]
    fn a_held_alias_lease_blocks_point_and_enter_and_keeps_its_artifacts() {
        let root = tempfile::tempdir().unwrap();
        let alias = alias(root.path());
        let artifact = alias.join("debug/artifact");
        fs::create_dir_all(artifact.parent().unwrap()).unwrap();
        fs::write(&artifact, b"kept").unwrap();
        let held = lease::hold(&alias).unwrap();
        let build = root.path().join("lint-0");
        fs::create_dir_all(&build).unwrap();

        assert!(point(&alias, &build).is_err());
        assert!(enter(&alias, "lint").is_err());

        assert!(fs::symlink_metadata(&alias).unwrap().file_type().is_dir());
        assert_eq!(fs::read(&artifact).unwrap(), b"kept");
        drop(held);
    }

    #[test]
    fn a_lane_is_one_plain_name_that_is_not_hidden() {
        let root = tempfile::tempdir().unwrap();
        for lane in ["", ".evicting-lint", "lint/flash-off", ".."] {
            assert!(
                enter(&alias(root.path()), lane).is_err(),
                "`{lane}` is not a lane"
            );
        }
    }

    #[test]
    fn an_alias_is_named_build() {
        let root = tempfile::tempdir().unwrap();

        let error = enter(&root.path().join("target"), "lint").unwrap_err();

        assert!(format!("{error:#}").contains("build"), "{error:#}");
    }

    #[test]
    fn entering_a_slot_leases_its_existing_apple_derived_data_sibling() {
        let root = tempfile::tempdir().unwrap();
        let slot = root.path().join("apple-ios-0");
        let derived = build_cache::apple_derived_data_beside(&slot).unwrap();
        fs::create_dir_all(derived.join("ModuleCache.noindex")).unwrap();
        fs::write(derived.join("ModuleCache.noindex/cache.pcm"), b"warm").unwrap();

        let (build, _checkout) = enter(&alias(root.path()), "apple-ios").unwrap();
        assert_eq!(build.path(), &slot);
        assert!(lease::evict(&derived).unwrap().is_none());

        build_cache::enforce_budget(&[root.path().to_path_buf()], 0).unwrap();
        assert!(derived.join("ModuleCache.noindex/cache.pcm").is_file());

        drop(build);
        build_cache::enforce_budget(&[root.path().to_path_buf()], 0).unwrap();
        assert!(!derived.exists());
    }

    #[cfg(unix)]
    mod unix {
        use std::os::unix::fs::symlink;

        use super::*;

        #[test]
        fn entering_a_slot_does_not_create_or_follow_symlinked_apple_derived_data() {
            let root = tempfile::tempdir().unwrap();
            let slot = root.path().join("lint-0");
            let derived = build_cache::apple_derived_data_beside(&slot).unwrap();

            let (build, _checkout) = enter(&alias(root.path()), "lint").unwrap();
            assert!(!derived.exists());
            drop(build);

            let outside = root.path().join("external");
            fs::create_dir_all(&outside).unwrap();
            symlink(&outside, &derived).unwrap();
            let (build, _checkout) = enter(&alias(root.path()), "lint").unwrap();
            assert!(!outside.join(lease::FILE).exists());
            drop(build);
        }

        /// A lease that is a symlink is rejected. The external sentinel stays.
        #[test]
        fn a_symlinked_alias_lease_is_rejected_and_keeps_the_external_sentinel() {
            let root = tempfile::tempdir().unwrap();
            let alias = alias(root.path());
            let artifact = alias.join("debug/artifact");
            fs::create_dir_all(artifact.parent().unwrap()).unwrap();
            fs::write(&artifact, b"kept").unwrap();
            let sentinel = root.path().join("sentinel");
            fs::write(&sentinel, b"external").unwrap();
            symlink(&sentinel, alias.join(lease::FILE)).unwrap();
            let build = root.path().join("lint-0");
            fs::create_dir_all(&build).unwrap();

            assert!(point(&alias, &build).is_err());

            assert_eq!(fs::read(&sentinel).unwrap(), b"external");
            assert!(
                fs::symlink_metadata(alias.join(lease::FILE))
                    .unwrap()
                    .file_type()
                    .is_symlink()
            );
            assert_eq!(fs::read(&artifact).unwrap(), b"kept");
            assert!(fs::symlink_metadata(&alias).unwrap().file_type().is_dir());
        }
    }
}
