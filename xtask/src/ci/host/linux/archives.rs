//! What a machine must prove before its runners may read seeded action archives.
//!
//! The archives are content a job executes, so the trust they carry is access
//! policy: root owns the tree, nobody but root may write it, and no mutable job
//! mount reaches it. That is checked before the command that asks for it
//! changes anything — a seed a job can already write is not made safe by a
//! `chown` afterwards, and provisioning that has already handed a directory to
//! the job user cannot take it back.

#[cfg(unix)]
pub(super) use unix::require_trusted_seed;

/// Off Unix there is no ownership or mode to read, and the provisioning this
/// serves never runs there. A machine that cannot prove a seed is trusted
/// serves none rather than trusting it unchecked.
#[cfg(not(unix))]
pub(super) fn require_trusted_seed(host: &super::profile::LinuxHost) -> anyhow::Result<()> {
    let _ = host;
    anyhow::bail!("this machine cannot verify seeded action archives")
}

#[cfg(unix)]
mod unix {
    use std::{
        fs,
        io::ErrorKind,
        os::unix::fs::MetadataExt,
        path::{Component, Path, PathBuf},
    };

    use anyhow::{Context, Result, bail};

    use super::super::{
        container::Container,
        profile::{LinuxHost, RunnerTarget},
    };
    use crate::consts;

    /// Refuse a machine whose seeded archives a job could change, or whose job
    /// mounts reach into them.
    ///
    /// Call this before the first side effect of a provisioning command: before
    /// bootstrap creates or hands over a directory, before a registration is
    /// pruned or minted, before a service is installed, and before a Compose
    /// command mints, slices, reloads or writes.
    pub(in super::super) fn require_trusted_seed(host: &LinuxHost) -> Result<()> {
        if !reads_seeded_archives(host) {
            // A machine that runs no official runner reads no archive: asking
            // it for a seed would fail every GitLab-only host that was never
            // seeded.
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

    /// Whether any runner on this machine reads the seeded archives at all.
    pub(super) fn reads_seeded_archives(host: &LinuxHost) -> bool {
        host.runners
            .iter()
            .any(|runner| matches!(runner.target, RunnerTarget::Github { .. }))
    }

    /// Every entry of the seed tree, and every directory above it, is root's
    /// own and writable by root alone.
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
        // An ancestor a job could write through is a way into the tree that no
        // entry of the tree shows.
        for ancestor in seed.ancestors().skip(1) {
            let metadata = fs::symlink_metadata(ancestor)
                .with_context(|| format!("reading {}", ancestor.display()))?;
            require_trusted_entry(ancestor, &metadata)?;
        }
        Ok(())
    }

    /// What one trusted entry is: root's own, writable by root alone, an
    /// ordinary file or directory, and readable by the job user that mounts
    /// it. A symlink is refused rather than followed, so the entry a job
    /// reaches is the entry that was checked.
    pub(super) fn require_trusted_entry(path: &Path, metadata: &fs::Metadata) -> Result<()> {
        let kind = metadata.file_type();
        if !kind.is_file() && !kind.is_dir() {
            bail!("{} is not an ordinary file or directory", path.display());
        }
        require_trusted_access(path, metadata.uid(), metadata.mode(), kind.is_dir())
    }

    /// The access policy alone, kept free of the filesystem so a lane that
    /// cannot own a root-owned file still proves what it refuses.
    ///
    /// A job mounts the tree read-only and runs as the image's own user, which
    /// is not root: an entry only root can read is an archive no runner can
    /// consume.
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

    /// No mutable job mount may reach the seed, and the seed may not sit
    /// inside one: either way a job writes the content its own workflow
    /// executes.
    pub(super) fn require_separation(seed: &Path, writable: &[PathBuf]) -> Result<()> {
        let seed =
            fs::canonicalize(seed).with_context(|| format!("resolving {}", seed.display()))?;
        for source in writable {
            let resolved = resolve_mutable(source)?;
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

    /// Where a mutable mount points once everything that exists is resolved.
    ///
    /// Leaves a job creates later are not there yet, so the deepest ancestor
    /// that exists stands in for them. An alias is resolved, because a mount
    /// that reaches the seed through one is the same overlap; an alias that
    /// resolves nowhere, or a path that walks above its own root, is refused.
    pub(super) fn resolve_mutable(source: &Path) -> Result<PathBuf> {
        if source
            .components()
            .any(|component| matches!(component, Component::ParentDir))
        {
            bail!(
                "the job mount {} walks above its own root",
                source.display()
            );
        }
        let mut resolved = PathBuf::new();
        let components: Vec<Component> = source.components().collect();
        for (index, component) in components.iter().enumerate() {
            resolved.push(component);
            match fs::symlink_metadata(&resolved) {
                Ok(metadata) if metadata.file_type().is_symlink() => {
                    resolved = fs::canonicalize(&resolved).with_context(|| {
                        format!(
                            "resolving the alias the job mount {} reaches",
                            source.display()
                        )
                    })?;
                }
                Ok(_) => {}
                Err(error) if error.kind() == ErrorKind::NotFound => {
                    // Leaves a job creates later are not there yet; the
                    // deepest ancestor that exists already says where they
                    // will live.
                    resolved.extend(&components[index + 1..]);
                    break;
                }
                Err(error) => {
                    return Err(error).with_context(|| format!("reading {}", resolved.display()));
                }
            }
        }
        Ok(resolved)
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::{fs, os::unix::fs::symlink, path::Path};

    use super::unix::*;
    use crate::ci::host::linux::profile::tests::{gitlab_fixture, host_fixture};

    /// What a seeded tree must be, proven on values a lane can hold without
    /// owning a root-owned file.
    #[test]
    fn a_seed_a_job_could_write_or_could_not_read_is_refused() {
        let archive = Path::new("/etc/kithara-ci/action-archives/owner_repo/sha.tar.gz");
        assert!(require_trusted_access(archive, 0, 0o644, false).is_ok());
        // The job mounts the tree and is not root: an entry only root can read
        // is an archive no runner can consume.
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
        let error = resolve_mutable(&dangling.join("cache")).expect_err("an unresolved alias");
        assert!(
            format!("{error:#}").contains("alias"),
            "{error:#} says nothing of what it could not resolve"
        );
        assert!(
            resolve_mutable(Path::new("/var/lib/kithara-ci/../kithara-ci")).is_err(),
            "a mount that walks above its own root is refused"
        );
    }

    /// A machine that runs no official runner reads no archive, so it needs
    /// none seeded: refusing it would fail every GitLab-only host.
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
