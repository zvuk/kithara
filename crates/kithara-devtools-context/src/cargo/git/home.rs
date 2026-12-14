use std::{
    fs::{self, OpenOptions},
    hash::{Hash, Hasher},
    io,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
};

use anyhow::{Context, Result, ensure};
use rustc_stable_hash::StableSipHasher128;
use tempfile::Builder;
use url::{Position, Url};

use crate::lock::FileLock;

/// A temporary Cargo home with private Git writes and independent local object files.
pub struct GitHome {
    directory: tempfile::TempDir,
}

impl GitHome {
    /// Path passed to Cargo through `CARGO_HOME`.
    #[must_use]
    pub fn path(&self) -> &Path {
        self.directory.path()
    }

    /// Seed a pinned source from an available checkout before starting Cargo.
    /// The manifest URL and revision stay unchanged; an unavailable revision is a cache miss.
    ///
    /// # Errors
    /// Returns an error for an invalid URL, unreadable repository, or failed private clone.
    pub fn seed_source(&self, url: &Url, revision: &str, source: &Path) -> Result<()> {
        let Some(revision) = commit(source, revision)? else {
            return Ok(());
        };
        let name = source_ident(url)?;
        ensure!(
            !self.path().join("git/checkouts").join(&name).exists(),
            "Git source seeding requires an unused private source"
        );
        let target = self.path().join("git/db").join(&name);
        let cached = if target.try_exists()? {
            let directory = tempfile::tempdir_in(self.path())?;
            fs::rename(&target, directory.path().join("db"))?;
            Some(directory)
        } else {
            None
        };
        let reference = cached.as_ref().map(|directory| directory.path().join("db"));
        clone_source(source, &target, reference.as_deref())?;
        if commit(&target, &revision)?.is_none() {
            require_git(
                git()
                    .args([
                        "-c",
                        "protocol.allow=never",
                        "-c",
                        "protocol.file.allow=always",
                        "-c",
                        "protocol.version=2",
                    ])
                    .arg("-C")
                    .arg(&target)
                    .args([
                        "fetch",
                        "--quiet",
                        "--no-tags",
                        "--no-auto-maintenance",
                        "--update-shallow",
                    ])
                    .arg(std::path::absolute(source)?)
                    .arg(format!("{revision}:refs/commit/{revision}"))
                    .output()?,
            )?;
            ensure!(
                commit(&target, &revision)?.is_some(),
                "local Git source did not supply pin {revision}"
            );
        }
        Ok(())
    }
}

#[cfg(unix)]
mod share {
    use std::path::Path;

    use anyhow::{Context, Result};

    pub(super) fn link_input(source: &Path, target: &Path, name: &str) -> Result<()> {
        std::os::unix::fs::symlink(source, target)
            .with_context(|| format!("share Cargo home input {name}"))
    }
}

#[cfg(windows)]
mod share {
    use std::path::Path;

    use anyhow::{Context, Result};

    pub(super) fn link_input(source: &Path, target: &Path, name: &str) -> Result<()> {
        if name == "registry" {
            std::os::windows::fs::symlink_dir(source, target)
                .with_context(|| format!("share Cargo home input {name}"))
        } else {
            std::os::windows::fs::symlink_file(source, target)
                .with_context(|| format!("share Cargo home input {name}"))
        }
    }
}

/// Create a Cargo home with private Git repositories and shared registry/configuration data.
/// Cached object files are cloned under Cargo's mutation and download locks; automatic
/// cleaning must stay disabled because usage metadata is private. The home stays beside `shared`
/// to preserve relative configuration anchors. `check` permits cancellable lock waits.
///
/// # Errors
/// Returns an error when the home, locks, links, or private Git source seeds cannot be created.
pub fn isolated_git_home<F>(shared: &Path, mut check: F) -> Result<GitHome>
where
    F: FnMut() -> io::Result<()>,
{
    let shared = std::path::absolute(shared).context("resolve Cargo home")?;
    let parent = shared.parent().context("Cargo home has no parent")?;
    fs::create_dir_all(shared.join("registry")).context("create shared Cargo registry")?;
    let directory = Builder::new()
        .prefix(".kithara-cargo-")
        .tempdir_in(parent)
        .context("create temporary Cargo home beside shared home")?;
    for name in [
        "registry",
        ".package-cache",
        ".package-cache-mutate",
        "config.toml",
        "config",
        "credentials.toml",
        "credentials",
    ] {
        let source = shared.join(name);
        if name.starts_with(".package-cache") {
            OpenOptions::new()
                .create(true)
                .truncate(false)
                .read(true)
                .write(true)
                .open(&source)?;
        } else if !source.try_exists()? {
            continue;
        }
        let target = directory.path().join(name);
        share::link_input(&source, &target, name)?;
    }
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(shared.join(".package-cache-mutate"))?;
    let _mutation = FileLock::shared_with_check(file, "copy Cargo Git sources", &mut check)?;
    let databases = shared.join("git/db");
    if !directories(&databases)?.is_empty() {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(shared.join(".package-cache"))?;
        let _download = FileLock::shared_with_check(file, "read Cargo Git sources", &mut check)?;
        for source in directories(&databases)? {
            check()?;
            if is_database(&source) {
                clone_source(
                    &source,
                    &directory
                        .path()
                        .join("git/db")
                        .join(source.file_name().context("Git source name")?),
                    None,
                )?;
            }
        }
    }
    Ok(GitHome { directory })
}

fn clone_source(source: &Path, target: &Path, reference: Option<&Path>) -> Result<()> {
    let source = std::path::absolute(source).context("resolve local Git source")?;
    fs::create_dir_all(target.parent().context("private Git database directory")?)?;
    let mut command = git();
    command.args([
        "-c",
        "protocol.allow=never",
        "-c",
        "protocol.file.allow=always",
        "-c",
        "clone.rejectShallow=false",
        "clone",
        "--quiet",
        "--mirror",
        "--no-local",
        "--dissociate",
    ]);
    if let Some(reference) = reference.filter(|path| !path.join("shallow").is_file()) {
        command.arg("--reference").arg(reference);
    }
    require_git(command.arg(&source).arg(target).output()?)?;
    Ok(())
}

fn commit(repository: &Path, revision: &str) -> Result<Option<String>> {
    let output = git()
        .arg("-C")
        .arg(repository)
        .args(["rev-parse", "--verify", "--quiet", "--end-of-options"])
        .arg(format!("{revision}^{{commit}}"))
        .output()?;
    if output.status.code() == Some(1) {
        return Ok(None);
    }
    let output = require_git(output)?;
    Ok(Some(String::from_utf8(output.stdout)?.trim().to_owned()))
}

pub(super) fn git() -> Command {
    let mut command = Command::new("git");
    command
        .stdin(Stdio::null())
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_NO_LAZY_FETCH", "1");
    for name in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_COMMON_DIR",
        "GIT_INDEX_FILE",
        "GIT_OBJECT_DIRECTORY",
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        "GIT_SHALLOW_FILE",
    ] {
        command.env_remove(name);
    }
    command
}

pub(super) fn require_git(output: Output) -> Result<Output> {
    ensure!(
        output.status.success(),
        "Git source cache: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(output)
}

pub(super) fn directories(root: &Path) -> Result<Vec<PathBuf>> {
    if !root.try_exists()? {
        return Ok(Vec::new());
    }
    let mut result = fs::read_dir(root)?
        .map(|entry| entry.map(|entry| entry.path()))
        .collect::<io::Result<Vec<_>>>()?;
    result.retain(|path| path.is_dir());
    result.sort();
    Ok(result)
}

fn is_database(path: &Path) -> bool {
    path.join("HEAD").is_file() && path.join("objects").is_dir()
}

/// Cargo's stable Git cache identity uses its canonical URL and a little-endian `SipHash`.
fn source_ident(url: &Url) -> Result<String> {
    let mut canonical = url.clone();
    ensure!(
        !canonical.cannot_be_a_base(),
        "Git cache URL must be hierarchical"
    );
    if canonical.path().ends_with('/') {
        canonical
            .path_segments_mut()
            .map_err(|()| anyhow::anyhow!("Git URL path"))?
            .pop_if_empty();
    }
    if canonical.host_str() == Some("github.com") {
        canonical = format!("https{}", &canonical[Position::AfterScheme..]).parse()?;
        canonical.set_path(&canonical.path().to_lowercase());
    }
    if canonical.path().ends_with(".git") {
        let last = canonical
            .path_segments()
            .and_then(Iterator::last)
            .context("Git URL repository")?;
        let name = last.strip_suffix(".git").context("Git suffix")?.to_owned();
        canonical
            .path_segments_mut()
            .map_err(|()| anyhow::anyhow!("Git URL path"))?
            .pop()
            .push(&name);
    }
    let name = canonical
        .path_segments()
        .and_then(Iterator::last)
        .filter(|name| !name.is_empty())
        .unwrap_or("_empty");
    let mut hasher = StableSipHasher128::new();
    canonical.as_str().hash(&mut hasher);
    Ok(format!(
        "{name}-{:016x}",
        Hasher::finish(&hasher).swap_bytes()
    ))
}

#[cfg(test)]
mod tests {
    use std::{collections::BTreeMap, time::SystemTime};

    use super::*;

    fn run_git(root: &Path, arguments: &[&str]) -> Result<String> {
        let output = require_git(git().arg("-C").arg(root).args(arguments).output()?)?;
        Ok(String::from_utf8(output.stdout)?.trim().to_owned())
    }

    fn source_fixture(root: &Path) -> Result<PathBuf> {
        let source = root.join("source");
        fs::create_dir(&source)?;
        fs::write(
            source.join("Cargo.toml"),
            "[package]\nname='cached-git-fixture'\nversion='0.1.0'\nedition='2021'\n[lib]\npath='lib.rs'\n",
        )?;
        fs::write(source.join("lib.rs"), "pub fn source() {}\n")?;
        run_git(&source, &["init", "--quiet"])?;
        run_git(&source, &["add", "."])?;
        run_git(
            &source,
            &[
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.invalid",
                "commit",
                "--quiet",
                "-m",
                "source",
            ],
        )?;
        fs::write(source.join("second"), "second revision")?;
        run_git(&source, &["add", "."])?;
        run_git(
            &source,
            &[
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.invalid",
                "commit",
                "--quiet",
                "-m",
                "second",
            ],
        )?;
        Ok(source)
    }

    fn source_consumer(root: &Path, url: &Url, revision: &str) -> Result<PathBuf> {
        let project = root.join("consumer");
        fs::create_dir(&project)?;
        fs::write(project.join("lib.rs"), "")?;
        fs::write(
            project.join("Cargo.toml"),
            format!(
                "[package]\nname='git-consumer'\nversion='0.0.0'\nedition='2021'\n[lib]\npath='lib.rs'\n[dependencies]\ncached-git-fixture={{git='{url}',rev='{revision}'}}\n"
            ),
        )?;
        Ok(project)
    }

    fn commit_fixture(source: &Path, message: &str) -> Result<String> {
        run_git(source, &["add", "."])?;
        run_git(
            source,
            &[
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.invalid",
                "commit",
                "--quiet",
                "-m",
                message,
            ],
        )?;
        run_git(source, &["rev-parse", "HEAD"])
    }

    fn cache_source(source: &Path, shared: &Path, url: &Url) -> Result<PathBuf> {
        let cached = shared.join("git/db").join(source_ident(url)?);
        fs::create_dir_all(cached.parent().context("cache directory")?)?;
        require_git(
            git()
                .args(["clone", "--quiet", "--mirror", "--no-local"])
                .arg(source)
                .arg(&cached)
                .output()?,
        )?;
        Ok(cached)
    }

    fn cache_lock(shared: &Path, name: &str) -> Result<fs::File> {
        Ok(OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(shared.join(name))?)
    }

    #[test]
    fn cache_identity_matches_cargo_and_canonical_github_urls() -> Result<()> {
        assert_eq!(
            source_ident(&Url::parse("https://example.invalid/reference.git")?)?,
            "reference-aff6c482fefbfd60"
        );
        let expected = source_ident(&Url::parse("https://github.com/Owner/Repository")?)?;
        for url in [
            "https://github.com/owner/repository.git",
            "git://github.com/OWNER/Repository/",
            "https://github.com/Owner/Repository.git/",
        ] {
            assert_eq!(source_ident(&Url::parse(url)?)?, expected);
        }
        Ok(())
    }

    fn checkout_layout(root: &Path, original: &Path, layout: &str) -> Result<PathBuf> {
        let source = root.join("checkout with spaces");
        match layout {
            "full" => {
                require_git(
                    git()
                        .args(["clone", "--quiet"])
                        .arg(original)
                        .arg(&source)
                        .output()?,
                )?;
            }
            "shallow" | "shallow-detached" => {
                let url =
                    Url::from_file_path(original).map_err(|()| anyhow::anyhow!("source URL"))?;
                require_git(
                    git()
                        .args(["clone", "--quiet", "--depth", "1"])
                        .arg(url.as_str())
                        .arg(&source)
                        .output()?,
                )?;
                assert!(source.join(".git/shallow").is_file());
                if layout == "shallow-detached" {
                    run_git(&source, &["checkout", "--quiet", "--detach"])?;
                    fs::write(source.join("detached"), "unadvertised shallow commit")?;
                    commit_fixture(&source, "detached shallow pin")?;
                }
            }
            "worktree" => {
                run_git(
                    original,
                    &[
                        "worktree",
                        "add",
                        "--detach",
                        source.to_str().context("checkout path")?,
                        "HEAD",
                    ],
                )?;
                fs::write(source.join("worktree-only"), "detached commit")?;
                run_git(&source, &["add", "."])?;
                run_git(
                    &source,
                    &[
                        "-c",
                        "user.name=Fixture",
                        "-c",
                        "user.email=fixture@example.invalid",
                        "commit",
                        "--quiet",
                        "-m",
                        "detached",
                    ],
                )?;
                assert!(source.join(".git").is_file());
            }
            "separate" => {
                fs::rename(original, &source)?;
                let gitdir = root.join("external gitdir");
                run_git(
                    &source,
                    &[
                        "init",
                        "--quiet",
                        "--separate-git-dir",
                        gitdir.to_str().context("Git directory")?,
                    ],
                )?;
                assert!(source.join(".git").is_file());
            }
            "submodule" => {
                let parent = root.join("parent");
                fs::create_dir(&parent)?;
                run_git(&parent, &["init", "--quiet"])?;
                run_git(
                    &parent,
                    &[
                        "-c",
                        "protocol.file.allow=always",
                        "submodule",
                        "add",
                        "--quiet",
                        original.to_str().context("source path")?,
                        "module",
                    ],
                )?;
                return Ok(parent.join("module"));
            }
            _ => anyhow::bail!("unknown fixture layout"),
        }
        Ok(source)
    }

    #[test]
    fn checkout_object_seeds_support_native_git_layouts_without_transfer() -> Result<()> {
        for layout in [
            "full",
            "shallow",
            "shallow-detached",
            "worktree",
            "separate",
            "submodule",
        ] {
            let root = tempfile::tempdir()?;
            let original = source_fixture(root.path())?;
            let source = checkout_layout(root.path(), &original, layout)?;
            let revision = run_git(&source, &["rev-parse", "HEAD"])?;
            fs::write(source.join("lib.rs"), "uncommitted working tree")?;
            let common = source.join(run_git(&source, &["rev-parse", "--git-common-dir"])?);
            let before = git_snapshot(&common)?;
            let url = Url::parse("https://example.invalid/reference.git")?;
            let project = source_consumer(root.path(), &url, &revision)?;
            let home = isolated_git_home(&root.path().join("shared"), || Ok(()))?;
            home.seed_source(&url, &revision, &source)?;
            let output = lock_git_fixture(&project, home.path(), true)?;
            assert!(
                output.status.success(),
                "{layout}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            assert_eq!(git_snapshot(&common)?, before);
            let lock = fs::read_to_string(project.join("Cargo.lock"))?;
            assert!(lock.contains("git+https://example.invalid/reference.git"));
            assert!(lock.contains(&revision));
            let group = directories(&home.path().join("git/checkouts"))?
                .pop()
                .context("checkout group")?;
            let checkout = directories(&group)?.pop().context("checkout revision")?;
            assert_eq!(
                fs::read_to_string(checkout.join("lib.rs"))?,
                "pub fn source() {}\n"
            );
        }
        Ok(())
    }

    #[test]
    fn private_homes_release_cache_locks_after_seeding() -> Result<()> {
        let root = tempfile::tempdir()?;
        let shared = root.path().join("shared");
        let source = source_fixture(root.path())?;
        let url = Url::parse("https://example.invalid/reference.git")?;
        cache_source(&source, &shared, &url)?;
        let _home = isolated_git_home(&shared, || Ok(()))?;
        let _mutation = FileLock::try_exclusive(cache_lock(&shared, ".package-cache-mutate")?)?;
        let _download = FileLock::try_exclusive(cache_lock(&shared, ".package-cache")?)?;
        Ok(())
    }

    #[test]
    fn cached_source_seeding_waits_for_download_writers_and_can_be_cancelled() -> Result<()> {
        let root = tempfile::tempdir()?;
        let source = source_fixture(root.path())?;
        let shared = root.path().join("shared");
        let url = Url::parse("https://example.invalid/reference.git")?;
        cache_source(&source, &shared, &url)?;
        let _writer = FileLock::try_exclusive(cache_lock(&shared, ".package-cache")?)?;
        let mut checkpoints = 0;
        let result = isolated_git_home(&shared, || {
            checkpoints += 1;
            if checkpoints >= 3 {
                Err(io::Error::from(io::ErrorKind::Interrupted))
            } else {
                Ok(())
            }
        });
        let error = result
            .err()
            .context("download writer must prevent seeding")?;
        assert_eq!(
            error
                .downcast_ref::<io::Error>()
                .context("cancellation")?
                .kind(),
            io::ErrorKind::Interrupted
        );
        assert_eq!(fs::read_dir(root.path())?.count(), 2);
        let _mutation = FileLock::try_exclusive(cache_lock(&shared, ".package-cache-mutate")?)?;
        Ok(())
    }

    #[test]
    fn an_empty_git_cache_does_not_wait_for_download_writers() -> Result<()> {
        let root = tempfile::tempdir()?;
        let shared = root.path().join("shared");
        fs::create_dir_all(shared.join("git/db"))?;
        let _writer = FileLock::try_exclusive(cache_lock(&shared, ".package-cache")?)?;
        let _home = isolated_git_home(&shared, || Ok(()))?;
        Ok(())
    }

    #[test]
    fn private_objects_survive_shared_git_garbage_collection() -> Result<()> {
        let root = tempfile::tempdir()?;
        let source = source_fixture(root.path())?;
        let revision = run_git(&source, &["rev-parse", "HEAD"])?;
        let ancestor = run_git(&source, &["rev-parse", "HEAD~1"])?;
        let shared = root.path().join("shared");
        let url = Url::parse("https://example.invalid/reference.git")?;
        let cached = cache_source(&source, &shared, &url)?;
        let before = git_snapshot(&shared.join("git"))?;
        let home = isolated_git_home(&shared, || Ok(()))?;
        assert_eq!(git_snapshot(&shared.join("git"))?, before);
        let branch = run_git(&cached, &["symbolic-ref", "HEAD"])?;
        run_git(&cached, &["update-ref", &branch, &ancestor])?;
        run_git(&cached, &["reflog", "expire", "--expire=now", "--all"])?;
        run_git(&cached, &["gc", "--prune=now"])?;
        assert!(
            !git()
                .arg("-C")
                .arg(&cached)
                .args(["cat-file", "-e"])
                .arg(&revision)
                .output()?
                .status
                .success()
        );
        let project = source_consumer(root.path(), &url, &revision)?;
        let output = lock_git_fixture(&project, home.path(), true)?;
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(())
    }

    #[test]
    fn warm_source_references_retain_unadvertised_pins_without_external_objects() -> Result<()> {
        let root = tempfile::tempdir()?;
        let source = source_fixture(root.path())?;
        let ancestor = run_git(&source, &["rev-parse", "HEAD"])?;
        let shared = root.path().join("shared");
        let url = Url::parse("https://example.invalid/reference.git")?;
        cache_source(&source, &shared, &url)?;
        let home = isolated_git_home(&shared, || Ok(()))?;
        fs::write(
            source.join("unadvertised"),
            "local pin outside advertised refs",
        )?;
        let revision = commit_fixture(&source, "unadvertised pin")?;
        run_git(&source, &["update-ref", "HEAD", &ancestor])?;
        let borrower = root.path().join("borrower");
        require_git(
            git()
                .args(["clone", "--quiet", "--shared"])
                .arg(&source)
                .arg(&borrower)
                .output()?,
        )?;
        let before = git_snapshot(&shared.join("git"))?;
        home.seed_source(&url, &revision, &borrower)?;
        assert_eq!(git_snapshot(&shared.join("git"))?, before);
        fs::remove_dir_all(&source)?;
        fs::remove_dir_all(&borrower)?;
        fs::remove_dir_all(shared.join("git"))?;
        let project = source_consumer(root.path(), &url, &revision)?;
        let output = lock_git_fixture(&project, home.path(), true)?;
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(())
    }

    #[test]
    fn warm_shallow_databases_can_be_seeded_from_available_checkouts() -> Result<()> {
        for shared_cache in [false, true] {
            let root = tempfile::tempdir()?;
            let source = source_fixture(root.path())?;
            let shallow = checkout_layout(root.path(), &source, "shallow")?;
            let revision = run_git(&source, &["rev-parse", "HEAD"])?;
            let shared = root.path().join("shared");
            let url = Url::parse("https://example.invalid/reference.git")?;
            if shared_cache {
                cache_source(&shallow, &shared, &url)?;
            }
            let home = isolated_git_home(&shared, || Ok(()))?;
            if !shared_cache {
                home.seed_source(&url, &revision, &shallow)?;
            }
            let database = home.path().join("git/db").join(source_ident(&url)?);
            assert!(database.join("shallow").is_file());
            home.seed_source(&url, &revision, &source)?;
            let project = source_consumer(root.path(), &url, &revision)?;
            let output = lock_git_fixture(&project, home.path(), true)?;
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        Ok(())
    }

    fn assert_unadvertised_shallow_root_seed(with_ref: bool) -> Result<()> {
        let root = tempfile::tempdir()?;
        let original = source_fixture(root.path())?;
        let revision = run_git(&original, &["rev-parse", "HEAD"])?;
        let source = root.path().join("checkout");
        fs::create_dir(&source)?;
        run_git(&source, &["init", "--quiet"])?;
        let source_url =
            Url::from_file_path(&original).map_err(|()| anyhow::anyhow!("source URL"))?;
        let unrelated = if with_ref {
            let tree = run_git(&original, &["rev-parse", "HEAD^{tree}"])?;
            let unrelated = run_git(
                &original,
                &[
                    "-c",
                    "user.name=Fixture",
                    "-c",
                    "user.email=fixture@example.invalid",
                    "commit-tree",
                    &tree,
                    "-m",
                    "unrelated shallow root",
                ],
            )?;
            run_git(
                &original,
                &["update-ref", "refs/heads/unrelated", &unrelated],
            )?;
            run_git(
                &source,
                &[
                    "fetch",
                    "--quiet",
                    "--depth=1",
                    source_url.as_str(),
                    &format!("{unrelated}:refs/heads/unrelated"),
                ],
            )?;
            Some(unrelated)
        } else {
            None
        };
        run_git(
            &source,
            &[
                "fetch",
                "--quiet",
                "--depth=1",
                source_url.as_str(),
                &revision,
            ],
        )?;
        run_git(&source, &["checkout", "--quiet", "--detach", "FETCH_HEAD"])?;
        assert_eq!(
            run_git(&source, &["for-each-ref", "--format=%(refname)"])?,
            if with_ref { "refs/heads/unrelated" } else { "" }
        );
        assert!(
            fs::read_to_string(source.join(".git/shallow"))?
                .lines()
                .any(|line| line == revision)
        );

        let url = Url::parse("https://example.invalid/reference.git")?;
        let home = isolated_git_home(&root.path().join("shared"), || Ok(()))?;
        home.seed_source(&url, &revision, &source)?;
        let database = home.path().join("git/db").join(source_ident(&url)?);
        let boundaries = fs::read_to_string(database.join("shallow"))?;
        assert!(boundaries.lines().any(|line| line == revision));
        if let Some(unrelated) = unrelated {
            assert!(boundaries.lines().any(|line| line == unrelated));
            assert_eq!(
                run_git(&database, &["rev-parse", "refs/heads/unrelated"])?,
                unrelated
            );
        }
        let project = source_consumer(root.path(), &url, &revision)?;
        let output = lock_git_fixture(&project, home.path(), true)?;
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(())
    }

    #[test]
    fn unadvertised_shallow_root_without_refs_can_be_seeded() -> Result<()> {
        assert_unadvertised_shallow_root_seed(false)
    }

    #[test]
    fn unadvertised_shallow_root_alongside_another_ref_can_be_seeded() -> Result<()> {
        assert_unadvertised_shallow_root_seed(true)
    }

    #[test]
    fn omitted_shallow_pin_is_fetched_with_its_boundary() -> Result<()> {
        let root = tempfile::tempdir()?;
        let original = source_fixture(root.path())?;
        let revision = run_git(&original, &["rev-parse", "HEAD"])?;
        let tree = run_git(&original, &["rev-parse", "HEAD^{tree}"])?;
        let other = run_git(
            &original,
            &[
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.invalid",
                "commit-tree",
                &tree,
                "-m",
                "advertised shallow root",
            ],
        )?;
        run_git(&original, &["update-ref", "refs/heads/advertised", &other])?;
        let source = root.path().join("checkout");
        fs::create_dir(&source)?;
        run_git(&source, &["init", "--quiet"])?;
        let source_url =
            Url::from_file_path(&original).map_err(|()| anyhow::anyhow!("source URL"))?;
        run_git(
            &source,
            &[
                "fetch",
                "--quiet",
                "--depth=1",
                source_url.as_str(),
                &revision,
            ],
        )?;
        run_git(
            &source,
            &[
                "fetch",
                "--quiet",
                "--depth=1",
                source_url.as_str(),
                &format!("{other}:refs/heads/advertised"),
            ],
        )?;
        run_git(&source, &["checkout", "--quiet", "--detach", "FETCH_HEAD"])?;
        let mirror = root.path().join("advertised-mirror");
        clone_source(&source, &mirror, None)?;
        assert!(
            commit(&mirror, &revision)?.is_none(),
            "clone must omit the requested pin"
        );
        assert!(
            !fs::read_to_string(mirror.join("shallow"))?
                .lines()
                .any(|line| line == revision)
        );

        let url = Url::parse("https://example.invalid/reference.git")?;
        let home = isolated_git_home(&root.path().join("shared"), || Ok(()))?;
        home.seed_source(&url, &revision, &source)?;
        let database = home.path().join("git/db").join(source_ident(&url)?);
        assert!(
            fs::read_to_string(database.join("shallow"))?
                .lines()
                .any(|line| line == revision)
        );
        assert_eq!(
            run_git(
                &database,
                &["rev-parse", &format!("refs/commit/{revision}")]
            )?,
            revision
        );
        let project = source_consumer(root.path(), &url, &revision)?;
        let output = lock_git_fixture(&project, home.path(), true)?;
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(())
    }

    #[cfg(unix)]
    mod native {
        use super::*;

        fn linked_repository(
            root: &Path,
            source: &Path,
            kind: &str,
        ) -> Result<(PathBuf, Vec<PathBuf>)> {
            fs::create_dir_all(root)?;
            let git_dir = PathBuf::from(run_git(source, &["rev-parse", "--absolute-git-dir"])?);
            let mut stores = vec![git_dir.clone()];
            let mut access = source.to_path_buf();
            match kind {
                "objects" | "object-entry" => {
                    let objects = git_dir.join("objects");
                    let entry = if kind == "objects" {
                        objects
                    } else {
                        run_git(source, &["repack", "-a", "-d"])?;
                        objects.join("pack")
                    };
                    let moved = root.join("object-store");
                    fs::rename(&entry, &moved)?;
                    std::os::unix::fs::symlink(&moved, &entry)?;
                    stores.push(moved);
                }
                "checkout" => {
                    access = root.join("linked-checkout");
                    std::os::unix::fs::symlink(source, &access)?;
                }
                "git" => {
                    let moved = root.join("git-metadata");
                    fs::rename(&git_dir, &moved)?;
                    std::os::unix::fs::symlink(&moved, &git_dir)?;
                    stores[0] = moved;
                }
                _ => anyhow::bail!("unknown repository link layout"),
            }
            Ok((access, stores))
        }

        fn assert_linked_source_seed(
            source_kind: &str,
            reference_kind: Option<&str>,
        ) -> Result<()> {
            let root = tempfile::tempdir()?;
            let source = source_fixture(root.path())?;
            let revision = run_git(&source, &["rev-parse", "HEAD"])?;
            let (source, mut stores) =
                linked_repository(&root.path().join("source-links"), &source, source_kind)?;
            let reference = if let Some(kind) = reference_kind {
                let reference = root.path().join("reference");
                require_git(
                    git()
                        .args(["clone", "--quiet", "--no-local"])
                        .arg(&source)
                        .arg(&reference)
                        .output()?,
                )?;
                let (reference, reference_stores) =
                    linked_repository(&root.path().join("reference-links"), &reference, kind)?;
                stores.extend(reference_stores);
                Some(reference)
            } else {
                None
            };
            let before = stores
                .iter()
                .map(|path| git_snapshot(path))
                .collect::<Result<Vec<_>>>()?;
            let url = Url::parse("https://example.invalid/reference.git")?;
            let home = isolated_git_home(&root.path().join("shared"), || Ok(()))?;
            let database = home.path().join("git/db").join(source_ident(&url)?);
            clone_source(&source, &database, reference.as_deref())?;
            assert_eq!(
                stores
                    .iter()
                    .map(|path| git_snapshot(path))
                    .collect::<Result<Vec<_>>>()?,
                before
            );
            for path in stores {
                fs::remove_dir_all(path)?;
            }
            let project = source_consumer(root.path(), &url, &revision)?;
            let output = lock_git_fixture(&project, home.path(), true)?;
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            Ok(())
        }

        #[test]
        fn symlinked_source_layouts_seed_offline() -> Result<()> {
            for kind in ["objects", "object-entry", "checkout", "git"] {
                assert_linked_source_seed(kind, None)?;
            }
            Ok(())
        }

        #[test]
        fn symlinked_reference_combinations_seed_offline() -> Result<()> {
            for (source, reference) in [
                ("objects", "objects"),
                ("object-entry", "object-entry"),
                ("git", "checkout"),
                ("checkout", "git"),
            ] {
                assert_linked_source_seed(source, Some(reference))?;
            }
            Ok(())
        }

        #[test]
        fn symlinked_shared_databases_do_not_block_other_sources() -> Result<()> {
            let root = tempfile::tempdir()?;
            let source = source_fixture(root.path())?;
            let revision = run_git(&source, &["rev-parse", "HEAD"])?;
            let shared = root.path().join("shared");
            let cached = cache_source(
                &source,
                &shared,
                &Url::parse("https://example.invalid/unrelated.git")?,
            )?;
            let physical = root.path().join("cached-database");
            fs::rename(&cached, &physical)?;
            std::os::unix::fs::symlink(&physical, &cached)?;
            let (_, stores) =
                linked_repository(&root.path().join("cached-links"), &physical, "objects")?;
            let before = git_snapshot(&shared.join("git"))?;
            let store_before = stores
                .iter()
                .map(|path| git_snapshot(path))
                .collect::<Result<Vec<_>>>()?;
            let home = isolated_git_home(&shared, || Ok(()))?;
            let url = Url::parse("https://example.invalid/reference.git")?;
            home.seed_source(&url, &revision, &source)?;
            let project = source_consumer(root.path(), &url, &revision)?;
            let output = lock_git_fixture(&project, home.path(), true)?;
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            assert_eq!(git_snapshot(&shared.join("git"))?, before);
            assert_eq!(
                stores
                    .iter()
                    .map(|path| git_snapshot(path))
                    .collect::<Result<Vec<_>>>()?,
                store_before
            );
            Ok(())
        }

        fn cargo_target_directory(project: &Path, home: &Path) -> Result<PathBuf> {
            Ok(cargo_metadata::MetadataCommand::new()
                .current_dir(project)
                .env("CARGO_HOME", home.as_os_str())
                .env("CARGO_CACHE_AUTO_CLEAN_FREQUENCY", "never")
                .env_remove("CARGO_TARGET_DIR")
                .env_remove("CARGO_BUILD_TARGET_DIR")
                .other_options(vec!["--offline".to_owned()])
                .no_deps()
                .exec()?
                .target_directory
                .into_std_path_buf())
        }

        #[test]
        fn isolated_git_homes_preserve_config_anchors_and_workspace_precedence() -> Result<()> {
            for name in ["config.toml", "config"] {
                for symbolic in [false, true] {
                    let root = tempfile::tempdir()?;
                    let physical = root.path().join("physical/home");
                    fs::create_dir_all(&physical)?;
                    let shared = if symbolic {
                        let logical = root.path().join("logical/home");
                        fs::create_dir_all(logical.parent().context("logical home parent")?)?;
                        std::os::unix::fs::symlink(&physical, &logical)?;
                        logical
                    } else {
                        physical
                    };
                    fs::write(
                        shared.join(name),
                        "[build]\ntarget-dir = 'relative-target'\n",
                    )?;
                    let project = root.path().join("project");
                    fs::create_dir(&project)?;
                    fs::write(
                        project.join("Cargo.toml"),
                        "[package]\nname = 'home-anchor'\nversion = '0.1.0'\nedition = '2021'\n[lib]\npath = 'lib.rs'\n",
                    )?;
                    fs::write(project.join("lib.rs"), "")?;
                    let private = isolated_git_home(&shared, || Ok(()))?;
                    let baseline = cargo_target_directory(&project, &shared)?;
                    assert!(baseline.ends_with("relative-target"));
                    assert_eq!(cargo_target_directory(&project, private.path())?, baseline);

                    fs::create_dir(project.join(".cargo"))?;
                    fs::write(
                        project.join(".cargo/config.toml"),
                        "[build]\ntarget-dir = 'workspace-target'\n",
                    )?;
                    let baseline = cargo_target_directory(&project, &shared)?;
                    assert!(baseline.ends_with("workspace-target"));
                    assert_eq!(cargo_target_directory(&project, private.path())?, baseline);
                }
            }
            Ok(())
        }
    }

    #[test]
    fn repeated_seeds_support_full_shallow_full_transitions() -> Result<()> {
        let root = tempfile::tempdir()?;
        let source = source_fixture(root.path())?;
        let shallow = checkout_layout(root.path(), &source, "shallow")?;
        let revision = run_git(&source, &["rev-parse", "HEAD"])?;
        let url = Url::parse("https://example.invalid/reference.git")?;
        let home = isolated_git_home(&root.path().join("shared"), || Ok(()))?;
        for (checkout, is_shallow) in [(&source, false), (&shallow, true), (&source, false)] {
            assert_eq!(
                run_git(checkout, &["rev-parse", "--is-shallow-repository"])?,
                is_shallow.to_string()
            );
            home.seed_source(&url, &revision, checkout)?;
            let database = home.path().join("git/db").join(source_ident(&url)?);
            if !is_shallow {
                assert_eq!(
                    run_git(&database, &["rev-parse", "--is-shallow-repository"])?,
                    "false"
                );
            }
            run_git(&database, &["fsck", "--full", "--no-reflogs"])?;
            assert_eq!(
                run_git(&database, &["show", &format!("{revision}:lib.rs")])?,
                "pub fn source() {}"
            );
            assert_eq!(
                commit(&database, &revision)?.as_deref(),
                Some(revision.as_str())
            );
        }
        let project = source_consumer(root.path(), &url, &revision)?;
        let output = lock_git_fixture(&project, home.path(), true)?;
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(())
    }

    fn export_state(home: &GitHome) -> Result<BTreeMap<PathBuf, Vec<String>>> {
        let mut repositories = directories(&home.path().join("git/db"))?;
        for group in directories(&home.path().join("git/checkouts"))? {
            repositories.extend(directories(&group)?);
        }
        let queries: [&[&str]; 4] = [
            &["rev-parse", "HEAD"],
            &["for-each-ref", "--format=%(refname) %(objectname)"],
            &["config", "--local", "--list"],
            &["ls-tree", "-r", "HEAD"],
        ];
        repositories
            .into_iter()
            .map(|repository| {
                let values = queries
                    .iter()
                    .map(|args| run_git(&repository, args))
                    .collect::<Result<Vec<_>>>()?;
                Ok((repository.strip_prefix(home.path())?.to_path_buf(), values))
            })
            .collect()
    }

    #[test]
    fn repeated_warm_preparation_and_export_are_idempotent() -> Result<()> {
        let root = tempfile::tempdir()?;
        let source = source_fixture(root.path())?;
        let revision = run_git(&source, &["rev-parse", "HEAD"])?;
        let shared = root.path().join("shared");
        let url = Url::parse("https://example.invalid/reference.git")?;
        cache_source(&source, &shared, &url)?;
        let before = git_snapshot(&shared.join("git"))?;
        let mut previous = None;
        for index in 0..2 {
            let worker = root.path().join(format!("preparation-{index}"));
            fs::create_dir(&worker)?;
            let home = isolated_git_home(&shared, || Ok(()))?;
            home.seed_source(&url, &revision, &source)?;
            let project = source_consumer(&worker, &url, &revision)?;
            let output = lock_git_fixture(&project, home.path(), true)?;
            ensure!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            home.materialize(|command| Ok(command.output()?))?;
            let first = export_state(&home)?;
            home.materialize(|command| Ok(command.output()?))?;
            assert_eq!(export_state(&home)?, first);
            if let Some(previous) = previous {
                assert_eq!(first, previous);
            }
            previous = Some(first);
        }
        assert_eq!(git_snapshot(&shared.join("git"))?, before);
        Ok(())
    }

    #[test]
    fn simultaneous_preparations_share_only_immutable_cache_inputs() -> Result<()> {
        let root = tempfile::tempdir()?;
        let source = source_fixture(root.path())?;
        let revision = run_git(&source, &["rev-parse", "HEAD"])?;
        let shared = root.path().join("shared");
        let url = Url::parse("https://example.invalid/reference.git")?;
        cache_source(&source, &shared, &url)?;
        let before = git_snapshot(&shared.join("git"))?;
        let workers = (0..4)
            .map(|index| {
                let directory = root.path().join(format!("worker-{index}"));
                fs::create_dir(&directory)?;
                Ok(directory)
            })
            .collect::<Result<Vec<_>>>()?;
        let start = std::sync::Barrier::new(workers.len());
        std::thread::scope(|scope| -> Result<()> {
            let mut handles = Vec::new();
            for worker in &workers {
                handles.push(scope.spawn(|| -> Result<()> {
                    start.wait();
                    let home = isolated_git_home(&shared, || Ok(()))?;
                    home.seed_source(&url, &revision, &source)?;
                    let project = source_consumer(worker, &url, &revision)?;
                    let output = lock_git_fixture(&project, home.path(), true)?;
                    ensure!(
                        output.status.success(),
                        "{}",
                        String::from_utf8_lossy(&output.stderr)
                    );
                    home.materialize(|command| Ok(command.output()?))?;
                    let states = export_state(&home)?;
                    assert!(!states.is_empty());
                    Ok(())
                }));
            }
            for handle in handles {
                handle.join().expect("preparation worker panicked")?;
            }
            Ok(())
        })?;
        assert_eq!(git_snapshot(&shared.join("git"))?, before);
        Ok(())
    }

    #[test]
    #[ignore = "invoked by the local fetch protocol parent"]
    fn local_fetch_protocol_child() -> Result<()> {
        warm_source_references_retain_unadvertised_pins_without_external_objects()
    }

    #[test]
    fn local_pin_fetches_override_legacy_protocol_configuration() -> Result<()> {
        for version in ["0", "1"] {
            let output = Command::new(std::env::current_exe()?)
                .args(crate::common::child_test_args(
                    module_path!(),
                    "local_fetch_protocol_child",
                ))
                .env("GIT_CONFIG_COUNT", "1")
                .env("GIT_CONFIG_KEY_0", "protocol.version")
                .env("GIT_CONFIG_VALUE_0", version)
                .output()?;
            assert!(
                output.status.success(),
                "protocol {version}: {}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        }
        Ok(())
    }

    #[test]
    #[ignore = "invoked by the materialization config scope parent"]
    fn materialization_config_scope_child() -> Result<()> {
        let root = tempfile::tempdir()?;
        let source = source_fixture(root.path())?;
        let revision = run_git(&source, &["rev-parse", "HEAD"])?;
        let url = Url::from_file_path(&source).map_err(|()| anyhow::anyhow!("source URL"))?;
        let home = isolated_git_home(&root.path().join("shared"), || Ok(()))?;
        home.seed_source(&url, &revision, &source)?;
        let project = source_consumer(root.path(), &url, &revision)?;
        let output = lock_git_fixture(&project, home.path(), true)?;
        ensure!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let mut repositories = directories(&home.path().join("git/db"))?;
        for group in directories(&home.path().join("git/checkouts"))? {
            repositories.extend(directories(&group)?);
        }
        for repository in &repositories {
            for (key, value) in [
                ("remote.local.with.dots.url", "/runner/local"),
                ("remote.local.with.dots.fetch", "+refs/*:refs/*"),
                ("remote.local.with.dots.mirror", "true"),
                ("remote.pushDefault", "local.with.dots"),
            ] {
                run_git(repository, &["config", "--local", key, value])?;
            }
        }
        home.materialize(|command| Ok(command.output()?))?;
        for repository in &repositories {
            let output = git()
                .arg("-C")
                .arg(repository)
                .args([
                    "config",
                    "--local",
                    "--name-only",
                    "--get-regexp",
                    r"^remote\..+\.",
                ])
                .output()?;
            assert_eq!(output.status.code(), Some(1));
            assert_eq!(
                run_git(repository, &["config", "--get", "remote.env.with.dots.url"])?,
                "https://example.invalid/nonlocal.git"
            );
            assert_eq!(
                run_git(
                    repository,
                    &["config", "--local", "--get", "remote.pushDefault"]
                )?,
                "local.with.dots"
            );
        }
        Ok(())
    }

    #[test]
    fn materialization_removes_only_local_remote_sections() -> Result<()> {
        let output = Command::new(std::env::current_exe()?)
            .args(crate::common::child_test_args(
                module_path!(),
                "materialization_config_scope_child",
            ))
            .env("GIT_CONFIG_COUNT", "1")
            .env("GIT_CONFIG_KEY_0", "remote.env.with.dots.url")
            .env("GIT_CONFIG_VALUE_0", "https://example.invalid/nonlocal.git")
            .output()?;
        assert!(
            output.status.success(),
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(())
    }

    #[test]
    fn unavailable_source_pins_leave_cold_and_warm_caches_unchanged() -> Result<()> {
        for warm in [false, true] {
            let root = tempfile::tempdir()?;
            let source = source_fixture(root.path())?;
            let shared = root.path().join("shared");
            let url = Url::parse("https://example.invalid/reference.git")?;
            if warm {
                cache_source(&source, &shared, &url)?;
            }
            let home = isolated_git_home(&shared, || Ok(()))?;
            let cache = home.path().join("git");
            let before = cache
                .try_exists()?
                .then(|| git_snapshot(&cache))
                .transpose()?;
            home.seed_source(&url, "ffffffffffffffffffffffffffffffffffffffff", &source)?;
            assert_eq!(
                cache
                    .try_exists()?
                    .then(|| git_snapshot(&cache))
                    .transpose()?,
                before
            );
        }
        Ok(())
    }

    #[test]
    #[ignore = "invoked by the shallow source configuration parent"]
    fn shallow_source_configuration_child() -> Result<()> {
        let root = tempfile::tempdir()?;
        let original = source_fixture(root.path())?;
        let source = checkout_layout(root.path(), &original, "shallow-detached")?;
        let revision = run_git(&source, &["rev-parse", "HEAD"])?;
        let url = Url::parse("https://example.invalid/reference.git")?;
        let home = isolated_git_home(&root.path().join("shared"), || Ok(()))?;
        home.seed_source(&url, &revision, &source)?;
        let project = source_consumer(root.path(), &url, &revision)?;
        let output = lock_git_fixture(&project, home.path(), true)?;
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(())
    }

    #[test]
    fn shallow_source_seeding_overrides_reject_shallow_configuration() -> Result<()> {
        let output = Command::new(std::env::current_exe()?)
            .args(crate::common::child_test_args(
                module_path!(),
                "shallow_source_configuration_child",
            ))
            .env("GIT_CONFIG_COUNT", "1")
            .env("GIT_CONFIG_KEY_0", "clone.rejectShallow")
            .env("GIT_CONFIG_VALUE_0", "true")
            .output()?;
        assert!(
            output.status.success(),
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(())
    }

    #[test]
    fn new_git_objects_are_fetched_only_into_the_private_home() -> Result<()> {
        let root = tempfile::tempdir()?;
        let source = source_fixture(root.path())?;
        let url = Url::from_file_path(&source).map_err(|()| anyhow::anyhow!("source URL"))?;
        let revision = run_git(&source, &["rev-parse", "HEAD"])?;
        let project = source_consumer(root.path(), &url, &revision)?;
        let shared = root.path().join("shared");
        let output = lock_git_fixture(&project, &shared, false)?;
        ensure!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        fs::write(source.join("new-object"), "private fetch")?;
        run_git(&source, &["add", "."])?;
        run_git(
            &source,
            &[
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.invalid",
                "commit",
                "--quiet",
                "-m",
                "new source",
            ],
        )?;
        let next = run_git(&source, &["rev-parse", "HEAD"])?;
        let manifest = fs::read_to_string(project.join("Cargo.toml"))?.replace(&revision, &next);
        fs::write(project.join("Cargo.toml"), manifest)?;
        fs::remove_file(project.join("Cargo.lock"))?;
        let before = git_snapshot(&shared.join("git"))?;
        let home = isolated_git_home(&shared, || Ok(()))?;
        let output = lock_git_fixture(&project, home.path(), false)?;
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(git_snapshot(&shared.join("git"))?, before);
        assert!(fs::read_to_string(project.join("Cargo.lock"))?.contains(&next));
        Ok(())
    }

    #[test]
    fn cancelled_source_borrow_removes_its_private_home() -> Result<()> {
        let root = tempfile::tempdir()?;
        let shared = root.path().join("shared");
        fs::create_dir(&shared)?;
        let _writer = FileLock::try_exclusive(
            OpenOptions::new()
                .create(true)
                .truncate(false)
                .read(true)
                .write(true)
                .open(shared.join(".package-cache-mutate"))?,
        )?;
        let error = isolated_git_home(&shared, || Err(io::Error::from(io::ErrorKind::Interrupted)))
            .err()
            .context("cancelled borrow")?;
        assert_eq!(
            error
                .downcast_ref::<io::Error>()
                .context("cancellation error")?
                .kind(),
            io::ErrorKind::Interrupted
        );
        assert_eq!(fs::read_dir(root.path())?.count(), 1);
        Ok(())
    }

    #[test]
    fn exported_sources_remain_portable_after_borrowed_objects_disappear() -> Result<()> {
        let root = tempfile::tempdir()?;
        let source = source_fixture(root.path())?;
        let revision = run_git(&source, &["rev-parse", "HEAD"])?;
        let url = Url::from_file_path(&source).map_err(|()| anyhow::anyhow!("source URL"))?;
        let project = source_consumer(root.path(), &url, &revision)?;
        let shared = root.path().join("shared");
        let output = lock_git_fixture(&project, &shared, false)?;
        ensure!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        clone_source(&source, &shared.join("git/db/unused"), None)?;
        let cached = shared.join("git/db").join(source_ident(&url)?);
        run_git(
            &cached,
            &["update-ref", "refs/heads/runner-local", &revision],
        )?;
        run_git(
            &cached,
            &["update-ref", "refs/tags/runner-local", &revision],
        )?;
        let before = git_snapshot(&shared.join("git"))?;
        let home = isolated_git_home(&shared, || Ok(()))?;
        let output = lock_git_fixture(&project, home.path(), true)?;
        ensure!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        home.materialize(|command| Ok(command.output()?))?;
        assert!(!home.path().join("git/db/unused").exists());
        for database in directories(&home.path().join("git/db"))? {
            assert_eq!(
                run_git(&database, &["for-each-ref", "--format=%(refname)"])?,
                format!("refs/commit/{revision}")
            );
            assert!(run_git(&database, &["remote"])?.is_empty());
            assert_eq!(run_git(&database, &["rev-parse", "HEAD"])?, revision);
        }
        for group in directories(&home.path().join("git/checkouts"))? {
            for checkout in directories(&group)? {
                assert_eq!(
                    run_git(&checkout, &["for-each-ref", "--format=%(refname)"])?,
                    format!("refs/commit/{revision}")
                );
                assert!(run_git(&checkout, &["remote"])?.is_empty());
            }
        }
        assert_eq!(git_snapshot(&shared.join("git"))?, before);
        let moved = root.path().join("moved");
        fs::create_dir(&moved)?;
        fs::rename(home.path().join("git"), moved.join("git"))?;
        fs::remove_dir_all(shared.join("git"))?;
        fs::remove_dir_all(&source)?;
        fs::remove_file(project.join("Cargo.lock"))?;
        let output = lock_git_fixture(&project, &moved, true)?;
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(())
    }

    type GitSnapshot = BTreeMap<PathBuf, (fs::FileType, Vec<u8>, SystemTime)>;

    fn git_snapshot(root: &Path) -> Result<GitSnapshot> {
        let mut files = BTreeMap::new();
        let mut directories = vec![root.to_path_buf()];
        while let Some(directory) = directories.pop() {
            for entry in fs::read_dir(directory)? {
                let entry = entry?;
                let kind = entry.file_type()?;
                if kind.is_dir() {
                    directories.push(entry.path());
                } else {
                    let bytes = if kind.is_symlink() {
                        fs::read_link(entry.path())?
                            .as_os_str()
                            .as_encoded_bytes()
                            .to_vec()
                    } else {
                        fs::read(entry.path())?
                    };
                    files.insert(
                        entry.path().strip_prefix(root)?.to_path_buf(),
                        (kind, bytes, entry.metadata()?.modified()?),
                    );
                }
            }
        }
        Ok(files)
    }

    fn lock_git_fixture(project: &Path, home: &Path, offline: bool) -> Result<Output> {
        Ok(Command::new("cargo")
            .arg("generate-lockfile")
            .current_dir(project)
            .env("CARGO_HOME", home)
            .env("CARGO_CACHE_AUTO_CLEAN_FREQUENCY", "never")
            .env("CARGO_NET_GIT_FETCH_WITH_CLI", "true")
            .env("CARGO_NET_OFFLINE", offline.to_string())
            .output()?)
    }

    #[test]
    fn isolated_git_homes_reuse_cached_objects_without_mutating_shared_git() -> Result<()> {
        let root = tempfile::tempdir()?;
        let source = root.path().join("source");
        fs::create_dir(&source)?;
        fs::write(
            source.join("Cargo.toml"),
            "[package]\nname='cached-git-fixture'\nversion='0.1.0'\nedition='2021'\n[lib]\npath='lib.rs'\n",
        )?;
        fs::write(source.join("lib.rs"), "pub fn source() {}\n")?;
        for arguments in [
            vec!["init", "--quiet"],
            vec!["add", "."],
            vec![
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.invalid",
                "commit",
                "--quiet",
                "-m",
                "source",
            ],
        ] {
            let output = Command::new("git")
                .arg("-C")
                .arg(&source)
                .args(arguments)
                .env_remove("GIT_DIR")
                .env_remove("GIT_WORK_TREE")
                .output()?;
            ensure!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        let revision = Command::new("git")
            .arg("-C")
            .arg(&source)
            .args(["rev-parse", "HEAD"])
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .output()?;
        ensure!(revision.status.success());
        let revision = String::from_utf8(revision.stdout)?;
        let url = Url::from_file_path(&source).map_err(|()| anyhow::anyhow!("fixture URL"))?;
        let project = root.path().join("consumer");
        fs::create_dir(&project)?;
        fs::write(project.join("lib.rs"), "")?;
        fs::write(
            project.join("Cargo.toml"),
            format!(
                "[package]\nname='git-consumer'\nversion='0.0.0'\nedition='2021'\n[lib]\npath='lib.rs'\n[dependencies]\ncached-git-fixture={{git='{url}',rev='{}'}}\n",
                revision.trim()
            ),
        )?;
        let shared = root.path().join("shared");
        let prepared = lock_git_fixture(&project, &shared, false)?;
        ensure!(
            prepared.status.success(),
            "{}",
            String::from_utf8_lossy(&prepared.stderr)
        );
        fs::remove_dir_all(&source)?;
        fs::remove_file(project.join("Cargo.lock"))?;
        let before = git_snapshot(&shared.join("git"))?;
        let private = isolated_git_home(&shared, || Ok(()))?;
        let output = lock_git_fixture(&project, private.path(), true)?;
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(git_snapshot(&shared.join("git"))?, before);
        assert!(fs::read_to_string(project.join("Cargo.lock"))?.contains("git+file://"));
        assert!(private.path().join("git/checkouts").is_dir());
        Ok(())
    }

    #[test]
    fn isolated_git_homes_share_registry_and_locks_but_drop_private_state() -> Result<()> {
        let root = tempfile::tempdir()?;
        let shared = root.path().join("shared");
        fs::create_dir_all(shared.join("registry/cache"))?;
        fs::write(shared.join("registry/cache/kept.crate"), "cached source")?;
        fs::write(shared.join("config.toml"), "[net]\noffline = true\n")?;
        fs::write(shared.join("credentials.toml"), "private credentials")?;
        fs::write(shared.join(".global-cache"), "shared usage metadata")?;

        let private = isolated_git_home(&shared, || Ok(()))?;
        let private_path = private.path().to_path_buf();
        assert_eq!(private.path().parent(), shared.parent());
        for name in ["registry", "config.toml", "credentials.toml"] {
            assert!(same_file::is_same_file(
                shared.join(name),
                private.path().join(name)
            )?);
        }
        for name in [".package-cache", ".package-cache-mutate"] {
            let _reader = FileLock::try_shared(
                OpenOptions::new()
                    .read(true)
                    .write(true)
                    .open(shared.join(name))?,
            )?;
            assert!(matches!(
                FileLock::try_exclusive(
                    OpenOptions::new()
                        .read(true)
                        .write(true)
                        .open(private.path().join(name))?
                ),
                Err(fs4::TryLockError::WouldBlock)
            ));
        }
        assert!(!private.path().join(".global-cache").exists());
        fs::create_dir_all(private.path().join("git/checkouts/ephemeral"))?;
        fs::write(
            private.path().join(".global-cache"),
            "private usage metadata",
        )?;
        drop(private);

        assert!(!private_path.exists());
        assert!(!shared.join("git").exists());
        assert_eq!(
            fs::read_to_string(shared.join(".global-cache"))?,
            "shared usage metadata"
        );
        assert_eq!(
            fs::read_to_string(shared.join("registry/cache/kept.crate"))?,
            "cached source"
        );
        Ok(())
    }
}
