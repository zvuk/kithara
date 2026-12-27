use std::{collections::BTreeSet, path::Path};

use anyhow::{Context, Result, bail};
use kithara_devtools::common::git::workspace_command;

/// The tree of a clean three-way merge, without checking out or running the head.
pub(crate) fn merge_tree(root: &Path, base: &str, head: &str) -> Result<Option<String>> {
    let output = workspace_command()?
        .current_dir(root)
        .args(["merge-tree", "--write-tree", base, head])
        .output()
        .context("run git merge-tree --write-tree")?;
    let stdout =
        String::from_utf8(output.stdout).context("git merge-tree returned non-UTF-8 output")?;
    let tree = stdout.lines().next().unwrap_or("");
    let valid_tree = tree.len() == 40 && tree.bytes().all(|byte| byte.is_ascii_hexdigit());
    if valid_tree && output.status.success() && stdout.trim_end() == tree {
        return Ok(Some(tree.to_owned()));
    }
    if valid_tree && output.status.code() == Some(1) {
        return Ok(None);
    }
    bail!(
        "git merge-tree could not verify the merge: {}",
        String::from_utf8_lossy(&output.stderr).trim_end()
    )
}

pub(super) enum BaseSource<'a> {
    Local,
    GithubBranch,
    GitlabBranch,
    GitlabMergeRequest(Option<&'a str>),
    GitlabQuarantine(Option<&'a str>),
}

pub(super) enum Comparison {
    Full(String),
    Changes {
        base: String,
        paths: BTreeSet<String>,
    },
}

pub(super) fn changes(
    root: &Path,
    source: BaseSource<'_>,
    base_override: Option<&str>,
) -> Result<Comparison> {
    let local = matches!(source, BaseSource::Local);
    let (label, revision, use_merge_base) = match (base_override, source) {
        (Some(revision), _) => ("explicit base", Some(revision), false),
        (None, BaseSource::Local | BaseSource::GithubBranch) => (
            "production main",
            Some("refs/remotes/production/main"),
            true,
        ),
        (None, BaseSource::GitlabBranch) => {
            ("GitLab develop", Some("refs/remotes/origin/develop"), true)
        }
        (None, BaseSource::GitlabMergeRequest(base)) => {
            ("CI_MERGE_REQUEST_DIFF_BASE_SHA", base, false)
        }
        (None, BaseSource::GitlabQuarantine(base)) => ("KITHARA_QUARANTINE_BASE_SHA", base, false),
    };
    let Some(revision) = revision.filter(|revision| !revision.is_empty()) else {
        return Ok(Comparison::Full(format!("{label} is missing")));
    };
    let commit = format!("{revision}^{{commit}}");
    let Some(base) = git(
        root,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            "--end-of-options",
            &commit,
        ],
        Some(1),
    )?
    else {
        return unavailable(root, label, revision, "could not be resolved");
    };
    let base = base.trim_end();
    let base = if use_merge_base {
        git(root, &["merge-base", base, "HEAD"], Some(1))?
    } else if git(
        root,
        &["merge-base", "--is-ancestor", base, "HEAD"],
        Some(1),
    )?
    .is_some()
    {
        Some(base.to_owned())
    } else {
        None
    };
    let Some(base) = base else {
        return unavailable(root, label, revision, "is not an ancestor of HEAD");
    };
    let base = base.trim_end().to_owned();
    let mut paths = BTreeSet::new();
    record_paths(&mut paths, &diff(root, &["--merge-base", &base, "HEAD"])?);
    if local {
        record_paths(&mut paths, &diff(root, &["--cached", "HEAD"])?);
        record_paths(&mut paths, &diff(root, &[])?);
        record_paths(
            &mut paths,
            &required_git(root, &["ls-files", "--others", "--exclude-standard", "-z"])?,
        );
    }
    if !local && paths.is_empty() {
        return Ok(Comparison::Full(format!("empty CI diff from {base}")));
    }
    Ok(Comparison::Changes { base, paths })
}

fn unavailable(root: &Path, label: &str, revision: &str, detail: &str) -> Result<Comparison> {
    let shallow = required_git(root, &["rev-parse", "--is-shallow-repository"])?;
    let context = if shallow.trim_end() == "true" {
        " in this shallow checkout"
    } else {
        ""
    };
    Ok(Comparison::Full(format!(
        "{label} {revision} {detail}{context}"
    )))
}

fn record_paths(paths: &mut BTreeSet<String>, output: &str) {
    paths.extend(output.split_terminator('\0').map(str::to_owned));
}

fn diff(root: &Path, range: &[&str]) -> Result<String> {
    let mut args = vec![
        "diff",
        "--name-only",
        "--no-renames",
        "--no-ext-diff",
        "--no-textconv",
        "--ignore-submodules=none",
        "-z",
    ];
    args.extend(range);
    args.push("--");
    required_git(root, &args)
}

pub(super) fn required_git(root: &Path, args: &[&str]) -> Result<String> {
    git(root, args, None)?.context("git unexpectedly returned no output")
}

fn git(root: &Path, args: &[&str], absent: Option<i32>) -> Result<Option<String>> {
    let output = workspace_command()?
        .current_dir(root)
        .args(args)
        .output()
        .with_context(|| format!("run git {}", args.join(" ")))?;
    if output.status.success() {
        return String::from_utf8(output.stdout)
            .map(Some)
            .with_context(|| format!("git {} returned non-UTF-8 output", args[0]));
    }
    if absent.is_some() && output.status.code() == absent {
        return Ok(None);
    }
    bail!(
        "git {}: {}",
        args.join(" "),
        String::from_utf8_lossy(&output.stderr).trim_end()
    )
}

#[cfg(test)]
mod tests {
    use std::{fs, path::Path};

    use tempfile::TempDir;

    use super::*;

    struct Repo {
        dir: TempDir,
        base: String,
    }

    impl Repo {
        fn new() -> Self {
            let dir = TempDir::new().unwrap();
            let path = dir.path();
            command(path, &["init", "--quiet"]);
            command(path, &["config", "user.name", "Affected Test"]);
            command(path, &["config", "user.email", "affected@example.com"]);
            fs::write(path.join("old.rs"), "pub fn old() {}\n").unwrap();
            command(path, &["add", "old.rs"]);
            command(path, &["commit", "--quiet", "-m", "base"]);
            let base = command(path, &["rev-parse", "HEAD"]).trim().to_owned();
            for name in [
                "refs/remotes/production/main",
                "refs/remotes/origin/develop",
            ] {
                command(path, &["update-ref", name, &base]);
            }
            command(path, &["mv", "old.rs", "new.rs"]);
            command(path, &["commit", "--quiet", "-m", "rename"]);
            Self { dir, base }
        }

        fn path(&self) -> &Path {
            self.dir.path()
        }
    }

    fn command(root: &Path, args: &[&str]) -> String {
        required_git(root, args).unwrap()
    }

    fn paths(
        root: &Path,
        source: BaseSource<'_>,
        override_: Option<&str>,
    ) -> (String, BTreeSet<String>) {
        match changes(root, source, override_).unwrap() {
            Comparison::Changes { base, paths } => (base, paths),
            Comparison::Full(reason) => panic!("unexpected full comparison: {reason}"),
        }
    }

    fn full(root: &Path, source: BaseSource<'_>, override_: Option<&str>) -> String {
        match changes(root, source, override_).unwrap() {
            Comparison::Full(reason) => reason,
            Comparison::Changes { base, paths } => {
                panic!("unexpected comparison: {base}: {paths:?}")
            }
        }
    }

    #[test]
    fn merge_tree_distinguishes_clean_conflicted_and_unreadable_merges() {
        let repo = Repo::new();
        let root = repo.path();
        let head = command(root, &["rev-parse", "HEAD"]).trim().to_owned();
        command(root, &["checkout", "--quiet", &repo.base]);
        fs::write(root.join("advance.rs"), "// independent\n").unwrap();
        command(root, &["add", "."]);
        command(root, &["commit", "--quiet", "-m", "disjoint advance"]);
        let base = command(root, &["rev-parse", "HEAD"]).trim().to_owned();
        let tree = merge_tree(root, &base, &head).unwrap().unwrap();
        assert_eq!(command(root, &["cat-file", "-t", &tree]).trim(), "tree");
        assert!(merge_tree(root, "missing-revision", &head).is_err());

        command(root, &["checkout", "--quiet", &repo.base]);
        fs::write(root.join("old.rs"), "// base side\n").unwrap();
        command(root, &["add", "."]);
        command(root, &["commit", "--quiet", "-m", "base change"]);
        let base = command(root, &["rev-parse", "HEAD"]).trim().to_owned();
        command(root, &["checkout", "--quiet", &repo.base]);
        fs::write(root.join("old.rs"), "// head side\n").unwrap();
        command(root, &["add", "."]);
        command(root, &["commit", "--quiet", "-m", "head change"]);
        let head = command(root, &["rev-parse", "HEAD"]).trim().to_owned();
        assert_eq!(merge_tree(root, &base, &head).unwrap(), None);
    }

    #[test]
    fn providers_use_their_own_revisions_and_a_rename_keeps_both_names() {
        let repo = Repo::new();
        for source in [
            BaseSource::GithubBranch,
            BaseSource::GitlabBranch,
            BaseSource::GitlabMergeRequest(Some(&repo.base)),
            BaseSource::GitlabQuarantine(Some(&repo.base)),
        ] {
            let (base, paths) = paths(repo.path(), source, None);
            assert_eq!(base, repo.base);
            assert_eq!(paths, BTreeSet::from(["new.rs".into(), "old.rs".into()]));
        }
    }

    #[test]
    fn local_changes_include_index_worktree_and_untracked_paths() {
        let repo = Repo::new();
        let path = repo.path();
        fs::write(path.join("staged.rs"), "pub fn staged() {}\n").unwrap();
        command(path, &["add", "staged.rs"]);
        fs::write(path.join("new.rs"), "pub fn changed() {}\n").unwrap();
        fs::write(path.join("untracked.rs"), "pub fn untracked() {}\n").unwrap();
        let (base, local) = paths(path, BaseSource::Local, Some("HEAD"));
        assert_eq!(base, command(path, &["rev-parse", "HEAD"]).trim());
        assert_eq!(
            local,
            BTreeSet::from(["new.rs".into(), "staged.rs".into(), "untracked.rs".into()])
        );
        assert!(full(path, BaseSource::GithubBranch, Some("HEAD")).contains("empty CI diff"));
    }

    #[test]
    fn an_empty_ci_diff_runs_full_but_an_empty_local_diff_does_not() {
        let repo = Repo::new();
        let head = command(repo.path(), &["rev-parse", "HEAD"]);
        let head = head.trim_end();
        for source in [
            BaseSource::GithubBranch,
            BaseSource::GitlabBranch,
            BaseSource::GitlabMergeRequest(Some(head)),
            BaseSource::GitlabQuarantine(Some(head)),
        ] {
            assert!(full(repo.path(), source, Some(head)).contains("empty CI diff"));
        }
        assert!(
            paths(repo.path(), BaseSource::Local, Some(head))
                .1
                .is_empty()
        );
    }

    #[test]
    fn unavailable_and_non_ancestor_bases_are_explained() {
        let repo = Repo::new();
        let path = repo.path();
        assert!(full(path, BaseSource::GitlabMergeRequest(None), None).contains("is missing"));
        assert!(full(path, BaseSource::Local, Some("absent")).contains("could not be resolved"));
        let tree = command(path, &["rev-parse", "HEAD^{tree}"]);
        let sibling = command(
            path,
            &[
                "commit-tree",
                tree.trim(),
                "-p",
                &repo.base,
                "-m",
                "sibling",
            ],
        );
        assert!(
            full(
                path,
                BaseSource::GitlabQuarantine(Some(sibling.trim())),
                None
            )
            .contains("not an ancestor")
        );
    }

    #[test]
    fn a_shallow_checkout_explains_why_the_base_is_unreachable() {
        let repo = Repo::new();
        let dir = TempDir::new().unwrap();
        let source = format!("file://{}", repo.path().display());
        command(dir.path(), &["clone", "--quiet", "--depth=1", &source, "."]);
        let reason = full(
            dir.path(),
            BaseSource::GitlabMergeRequest(Some(&repo.base)),
            None,
        );
        assert!(reason.contains("shallow checkout"), "{reason}");
    }
}
