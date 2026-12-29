//! Checks seeded action archives are root-only writable and isolated from job mounts.

#[cfg(unix)]
pub(super) use unix::require_trusted_seed;

#[cfg(not(unix))]
pub(super) fn require_trusted_seed(host: &super::profile::LinuxHost) -> anyhow::Result<()> {
    let _ = host;
    anyhow::bail!("this machine cannot verify seeded action archives")
}

#[cfg(unix)]
mod unix {
    use std::{
        fs,
        os::unix::fs::MetadataExt,
        path::{Path, PathBuf},
    };

    use anyhow::{Context, Result, bail};

    use super::super::{
        container::Container,
        profile::{LinuxHost, RunnerTarget},
    };
    use crate::consts;

    /// Call before any provisioning side effect.
    pub(in super::super) fn require_trusted_seed(host: &LinuxHost) -> Result<()> {
        if !reads_seeded_archives(host) {
            return Ok(());
        }
        let seed = Path::new(consts::ACTION_ARCHIVE_ROOT);
        require_trusted_tree(seed)?;
        let mut writable = vec![host.cache_root.clone(), host.compiler_cache_root()];
        for runner in &host.runners {
            writable.extend(
                Container::mounts(host, runner)
                    .into_iter()
                    .filter(|mount| !mount.read_only && Path::new(&mount.source).is_absolute())
                    .map(|mount| PathBuf::from(mount.source)),
            );
        }
        require_separation(seed, &writable)
    }

    pub(super) fn reads_seeded_archives(host: &LinuxHost) -> bool {
        host.runners
            .iter()
            .any(|runner| matches!(runner.target, RunnerTarget::Github { .. }))
    }

    pub(super) fn require_trusted_tree(seed: &Path) -> Result<()> {
        let metadata = fs::symlink_metadata(seed)
            .with_context(|| format!("reading the seeded action archives at {}", seed.display()))?;
        require_trusted_entry(seed, &metadata)?;
        let mut pending = vec![seed.to_path_buf()];
        while let Some(directory) = pending.pop() {
            let entries = fs::read_dir(&directory)
                .with_context(|| format!("reading {}", directory.display()))?;
            for entry in entries {
                let entry = entry.with_context(|| format!("reading {}", directory.display()))?;
                let path = entry.path();
                let metadata = fs::symlink_metadata(&path)
                    .with_context(|| format!("reading {}", path.display()))?;
                require_trusted_entry(&path, &metadata)?;
                if metadata.is_dir() {
                    pending.push(path);
                }
            }
        }
        for ancestor in seed.ancestors().skip(1) {
            let metadata = fs::symlink_metadata(ancestor)
                .with_context(|| format!("reading {}", ancestor.display()))?;
            require_trusted_entry(ancestor, &metadata)?;
        }
        Ok(())
    }

    /// Requires root-owned, non-symlink, regular file/dir readable by jobs.
    pub(super) fn require_trusted_entry(path: &Path, metadata: &fs::Metadata) -> Result<()> {
        let kind = metadata.file_type();
        if !kind.is_file() && !kind.is_dir() {
            bail!("{} is not an ordinary file or directory", path.display());
        }
        require_trusted_access(path, metadata.uid(), metadata.mode(), kind.is_dir())
    }

    pub(super) fn require_trusted_access(
        path: &Path,
        uid: u32,
        mode: u32,
        directory: bool,
    ) -> Result<()> {
        if uid != 0 {
            bail!("{} is owned by uid {uid}, not by root", path.display());
        }
        if (mode & 0o022) != 0 {
            bail!(
                "{} is writable by group or other: {:o}",
                path.display(),
                mode & 0o777
            );
        }
        let (owner, job, what) = if directory {
            (0o100, 0o005, "searchable")
        } else {
            (0o400, 0o004, "readable")
        };
        if (mode & owner) != owner {
            bail!("{} is not {what} by its owner", path.display());
        }
        if (mode & job) != job {
            bail!(
                "{} is not {what} by the job user that mounts it: {:o}",
                path.display(),
                mode & 0o777
            );
        }
        Ok(())
    }

    pub(super) fn require_separation(seed: &Path, writable: &[PathBuf]) -> Result<()> {
        let seed =
            fs::canonicalize(seed).with_context(|| format!("resolving {}", seed.display()))?;
        for source in writable {
            let resolved = Container::resolve_mutable(source)?;
            if resolved.starts_with(&seed) || seed.starts_with(&resolved) {
                bail!(
                    "the job mount {} resolves to {}, which overlaps the trusted action archives at {}",
                    source.display(),
                    resolved.display(),
                    seed.display()
                );
            }
        }
        Ok(())
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::{fs, os::unix::fs::symlink, path::Path};

    use super::{super::container::Container, unix::*};
    use crate::ci::host::linux::profile::tests::{gitlab_fixture, host_fixture};

    #[test]
    fn a_seed_a_job_could_write_or_could_not_read_is_refused() {
        let archive = Path::new("/etc/kithara-ci/action-archives/owner_repo/sha.tar.gz");
        assert!(require_trusted_access(archive, 0, 0o644, false).is_ok());
        assert!(require_trusted_access(archive, 0, 0o600, false).is_err());
        assert!(require_trusted_access(archive, 0, 0o640, false).is_err());
        assert!(require_trusted_access(archive, 1000, 0o644, false).is_err());
        assert!(require_trusted_access(archive, 0, 0o664, false).is_err());
        assert!(require_trusted_access(archive, 0, 0o646, false).is_err());
        assert!(require_trusted_access(archive, 0, 0o244, false).is_err());

        let root = Path::new("/etc/kithara-ci/action-archives");
        assert!(require_trusted_access(root, 0, 0o755, true).is_ok());
        assert!(require_trusted_access(root, 0, 0o700, true).is_err());
        assert!(require_trusted_access(root, 0, 0o750, true).is_err());
        assert!(require_trusted_access(root, 0, 0o655, true).is_err());
        assert!(require_trusted_access(root, 0, 0o775, true).is_err());
    }

    #[test]
    fn a_symlink_in_the_seed_tree_is_refused() {
        let directory = tempfile::tempdir().expect("a temporary tree");
        let seed = directory.path().join("action-archives");
        fs::create_dir(&seed).expect("a seed root");
        let alias = seed.join("alias");
        symlink(seed.join("owner_repo"), &alias).expect("an alias");
        let metadata = fs::symlink_metadata(&alias).expect("the alias's own metadata");

        let error = require_trusted_entry(&alias, &metadata).expect_err("an alias is refused");
        assert!(
            format!("{error:#}").contains("ordinary"),
            "{error:#} says nothing of what it is"
        );
    }

    #[test]
    fn a_seed_that_was_never_seeded_is_refused() {
        let directory = tempfile::tempdir().expect("a temporary tree");
        let missing = directory.path().join("action-archives");

        let error = require_trusted_tree(&missing).expect_err("an absent seed is refused");
        assert!(
            format!("{error:#}").contains("seeded action archives"),
            "{error:#} says nothing of what it wanted"
        );
    }

    #[test]
    fn a_job_mount_that_reaches_into_the_seed_is_refused() {
        let directory = tempfile::tempdir().expect("a temporary tree");
        let seed = directory.path().join("action-archives");
        fs::create_dir_all(seed.join("owner_repo")).expect("a seeded repository");
        let around = directory.path().to_path_buf();
        let sibling = directory.path().join("cache");
        fs::create_dir_all(&sibling).expect("a cache root");

        assert!(
            require_separation(&seed, &[seed.join("owner_repo/cache")]).is_err(),
            "a mutable mount nested in the seed is refused"
        );
        assert!(
            require_separation(&seed, &[around]).is_err(),
            "a mutable mount containing the seed is refused"
        );
        assert!(
            require_separation(&seed, &[sibling]).is_ok(),
            "a mount beside the seed is not an overlap"
        );
    }

    #[test]
    fn a_job_mount_that_aliases_the_seed_is_resolved_before_it_is_compared() {
        let directory = tempfile::tempdir().expect("a temporary tree");
        let seed = directory.path().join("action-archives");
        fs::create_dir_all(&seed).expect("a seed root");
        let alias = directory.path().join("alias");
        symlink(&seed, &alias).expect("an alias");
        let dangling = directory.path().join("dangling");
        symlink(directory.path().join("nowhere"), &dangling).expect("a dangling alias");

        assert!(
            require_separation(&seed, &[alias.join("cache")]).is_err(),
            "an alias into the seed is the same overlap"
        );
        let error =
            Container::resolve_mutable(&dangling.join("cache")).expect_err("an unresolved alias");
        assert!(
            format!("{error:#}").contains("alias"),
            "{error:#} says nothing of what it could not resolve"
        );
        assert!(
            Container::resolve_mutable(Path::new("/var/lib/kithara-ci/../kithara-ci")).is_err(),
            "a mount that walks above its own root is refused"
        );
    }

    #[test]
    fn a_machine_without_a_github_runner_needs_no_seed() {
        let gitlab = gitlab_fixture();
        assert!(
            !reads_seeded_archives(&gitlab),
            "the fixture is GitLab-only"
        );

        assert!(
            require_trusted_seed(&gitlab).is_ok(),
            "a GitLab-only machine is not asked for a seed it never reads"
        );
    }

    #[test]
    fn a_machine_with_a_github_runner_is_asked_for_its_seed() {
        let host = host_fixture();
        assert!(
            reads_seeded_archives(&host),
            "the fixture runs the official runner"
        );
    }
}
