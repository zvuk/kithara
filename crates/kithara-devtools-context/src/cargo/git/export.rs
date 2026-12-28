use std::{
    collections::BTreeSet,
    fs,
    path::Path,
    process::{Command, Output},
};

use anyhow::{Context, Result, ensure};

use super::home::{GitHome, directories, git, require_git};

impl GitHome {
    /// Retain checked-out Git sources and make their object stores self-contained for export.
    /// `execute` owns process supervision and cancellation for the local Git commands.
    ///
    /// # Errors
    /// Returns an error when source discovery, Git materialization, or private cleanup fails.
    pub fn materialize<F>(&self, mut execute: F) -> Result<()>
    where
        F: FnMut(&mut Command) -> Result<Output>,
    {
        let groups = directories(&self.path().join("git/checkouts"))?;
        if groups.is_empty() {
            let git = self.path().join("git");
            if git.exists() {
                fs::remove_dir_all(git)?;
            }
            return Ok(());
        }
        let used: BTreeSet<_> = groups
            .iter()
            .filter_map(|path| path.file_name().map(ToOwned::to_owned))
            .collect();
        let databases = self.path().join("git/db");
        for database in directories(&databases)? {
            if !database.file_name().is_some_and(|name| used.contains(name)) {
                fs::remove_dir_all(database)?;
            }
        }
        let mut repositories = Vec::new();
        for group in groups {
            let database = databases.join(group.file_name().context("Git source name")?);
            let mut revisions = BTreeSet::new();
            for checkout in directories(&group)? {
                let output = require_git(execute(
                    git()?.arg("-C").arg(&checkout).args(["rev-parse", "HEAD"]),
                )?)?;
                let revision = String::from_utf8(output.stdout)?;
                let revision = revision.trim().to_owned();
                revisions.insert(revision.clone());
                repositories.push((checkout, BTreeSet::from([revision])));
            }
            repositories.push((database, revisions));
        }
        for (repository, revisions) in repositories {
            materialize_source(self.path(), &repository, &revisions, &mut execute)?;
        }
        Ok(())
    }
}

fn materialize_source<F>(
    home: &Path,
    repository: &Path,
    revisions: &BTreeSet<String>,
    execute: &mut F,
) -> Result<()>
where
    F: FnMut(&mut Command) -> Result<Output>,
{
    for section in local_remote_sections(repository, execute)? {
        require_git(execute(
            git()?
                .arg("-C")
                .arg(repository)
                .args(["config", "--local", "--remove-section"])
                .arg(section),
        )?)?;
    }
    let head = revisions
        .first()
        .context("Git source has no locked revisions")?;
    require_git(execute(git()?.arg("-C").arg(repository).args([
        "update-ref",
        "--no-deref",
        "HEAD",
        head,
    ]))?)?;
    let mut locked = BTreeSet::new();
    for revision in revisions {
        let name = format!("refs/commit/{revision}");
        require_git(execute(git()?.arg("-C").arg(repository).args([
            "update-ref",
            "--no-deref",
            &name,
            revision,
        ]))?)?;
        locked.insert(name);
    }
    let output = require_git(execute(
        git()?
            .arg("-C")
            .arg(repository)
            .args(["for-each-ref", "--format=%(refname)"]),
    )?)?;
    for name in String::from_utf8(output.stdout)?.lines() {
        if !locked.contains(name) {
            require_git(execute(git()?.arg("-C").arg(repository).args([
                "update-ref",
                "--no-deref",
                "-d",
                name,
            ]))?)?;
        }
    }
    let output = require_git(execute(git()?.arg("-C").arg(repository).args([
        "rev-parse",
        "--git-path",
        "objects/info/alternates",
    ]))?)?;
    let alternates = repository.join(String::from_utf8(output.stdout)?.trim());
    if alternates.try_exists()? {
        ensure!(
            alternates
                .parent()
                .context("Git object directory")?
                .canonicalize()?
                .starts_with(home.canonicalize()?),
            "Git object references must belong to the private Cargo home"
        );
    }
    require_git(execute(
        git()?
            .arg("-C")
            .arg(repository)
            .args(["repack", "-a", "-d"]),
    )?)?;
    if alternates.try_exists()? {
        fs::remove_file(alternates).context("detach private Git object references")?;
    }
    Ok(())
}

fn local_remote_sections<F>(repository: &Path, execute: &mut F) -> Result<BTreeSet<String>>
where
    F: FnMut(&mut Command) -> Result<Output>,
{
    let output = execute(git()?.arg("-C").arg(repository).args([
        "config",
        "--local",
        "--name-only",
        "--get-regexp",
        r"^remote\..+\.",
    ]))?;
    if output.status.code() == Some(1) {
        return Ok(BTreeSet::new());
    }
    let output = require_git(output)?;
    Ok(String::from_utf8(output.stdout)?
        .lines()
        .filter_map(|key| key.rsplit_once('.').map(|(section, _)| section.to_owned()))
        .collect())
}
