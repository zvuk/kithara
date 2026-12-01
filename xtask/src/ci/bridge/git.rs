use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::Write,
    num::NonZeroU64,
    path::{Path, PathBuf},
    process::{Command, Output},
};

use anyhow::{Context, Result, bail};
use glob::Pattern;
use tempfile::NamedTempFile;

use super::{
    api::{Github, Gitlab},
    command::BridgeConfig,
    control::{ControlChange, classify},
    intersection::{Member, Workspace},
};
use crate::{config::KitharaExt, consts};

pub(super) struct GitRepo {
    root: PathBuf,
    config: BridgeConfig,
}

/// What came of preparing a verification commit.
///
/// A branch that will not merge cannot be verified, and the bridge has no
/// standing to guess what the author meant by a conflict. It says so and stops
/// there, which is a verdict the author can act on — unlike a green run of a
/// pipeline the default branch stopped using.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) enum Judged {
    Commit(String),
    Conflict,
}

impl GitRepo {
    pub(super) fn new(state_dir: &Path, config: &BridgeConfig) -> Result<Self> {
        let root = state_dir.join("repository.git");
        if !root.exists() {
            fs::create_dir_all(state_dir)
                .with_context(|| format!("creating bridge state {}", state_dir.display()))?;
            let output = Command::new("git")
                .current_dir(state_dir)
                .args(["init", "--bare"])
                .arg(&root)
                .output()
                .context("initializing bridge bare repository")?;
            checked(output, "git init --bare")?;
        }
        Ok(Self {
            root,
            config: config.clone(),
        })
    }

    pub(super) fn fetch(&self, github: &Github, gitlab: &Gitlab) -> Result<()> {
        let github_url = format!("https://github.com/{}.git", self.config.github_repo);
        self.run(
            &[
                "fetch",
                "--no-tags",
                "--force",
                &github_url,
                &format!(
                    "+refs/heads/{}:refs/heads/bridge/github",
                    self.config.github_branch
                ),
            ],
            Some(github.git_header()),
        )?;

        let gitlab_url = format!(
            "{}/{}.git",
            self.config.gitlab_origin(),
            self.config.gitlab_project_path
        );
        self.run(
            &[
                "fetch",
                "--no-tags",
                "--force",
                &gitlab_url,
                &format!(
                    "+refs/heads/{}:refs/heads/bridge/gitlab",
                    self.config.gitlab_branch
                ),
            ],
            Some(gitlab.git_header()),
        )?;
        Ok(())
    }

    pub(super) fn is_ancestor(&self, older: &str, newer: &str) -> Result<bool> {
        let output = Command::new("git")
            .current_dir(&self.root)
            .args(["merge-base", "--is-ancestor", older, newer])
            .output()
            .context("running git merge-base --is-ancestor")?;
        match output.status.code() {
            Some(0) => Ok(true),
            Some(1) => Ok(false),
            code => bail!(
                "git merge-base failed with exit code {}: {}",
                code.unwrap_or(-1),
                String::from_utf8_lossy(&output.stderr).trim()
            ),
        }
    }

    pub(super) fn fetch_pull_head(
        &self,
        github: &Github,
        pull_number: u64,
        expected_sha: &str,
    ) -> Result<()> {
        let github_url = format!("https://github.com/{}.git", self.config.github_repo);
        let reference = format!("refs/heads/bridge/pull/{pull_number}");
        self.run(
            &[
                "fetch",
                "--no-tags",
                "--force",
                &github_url,
                &format!("+refs/pull/{pull_number}/head:{reference}"),
            ],
            Some(github.git_header()),
        )?;
        let fetched = self.rev_parse(&reference)?;
        if fetched != expected_sha {
            bail!(
                "GitHub PR #{pull_number} API head {expected_sha} does not match fetched head {fetched}"
            );
        }
        Ok(())
    }

    pub(super) fn review_size(&self, target: &str, head: &str) -> Result<(u64, NonZeroU64)> {
        let text = self
            .file_at(target, ".config/xtask.toml")?
            .context("PR target has no readable .config/xtask.toml")?;
        let document: toml::Value =
            toml::from_str(&text).context("parse PR target xtask config")?;
        let ci = document
            .get("ext")
            .and_then(|ext| ext.get("ci"))
            .context("PR target xtask config has no [ext.ci]")?;
        let limit: NonZeroU64 = ci
            .get("pr_review_line_limit")
            .context("PR target must set ext.ci.pr_review_line_limit")?
            .clone()
            .try_into()
            .context("parse PR target ext.ci.pr_review_line_limit")?;
        Ok((self.review_lines(target, head)?, limit))
    }

    /// Added text lines in the pull request, excluding unchanged moves.
    pub(super) fn review_lines(&self, base: &str, head: &str) -> Result<u64> {
        let numstat = self.run(
            &[
                "diff",
                "--numstat",
                "-z",
                "--no-ext-diff",
                "--no-textconv",
                "--find-renames",
                "-l0",
                "--merge-base",
                base,
                head,
                "--",
            ],
            None,
        )?;
        added_lines(&numstat)
    }

    /// What the pull request itself changed, measured from where it forked.
    ///
    /// `--merge-base` and not a plain two-dot diff: a branch that has not
    /// caught up with the default branch differs from it by everything merged
    /// since, so a two-dot diff reads those merges as the branch deleting them.
    /// Every open pull request would be accused of rewriting the judge the
    /// moment anything lands, and the accusation would name files its author
    /// never opened.
    pub(super) fn changed_control_paths(&self, base: &str, head: &str) -> Result<Vec<String>> {
        self.diff_names(
            &["--merge-base", base, head],
            consts::CONTROL_PATHS
                .iter()
                .map(|path| path.trim_end_matches('/')),
        )
    }

    /// What the default branch changed from `from` to `to`.
    pub(super) fn moved_paths(&self, from: &str, to: &str) -> Result<Vec<String>> {
        self.diff_names(&[from, to], [])
    }

    /// What `head` changed since it forked from `base`, for the reason
    /// [`Self::changed_control_paths`] gives.
    pub(super) fn pull_paths(&self, base: &str, head: &str) -> Result<Vec<String>> {
        self.diff_names(&["--merge-base", base, head], [])
    }

    fn diff_names<'a>(
        &self,
        range: &[&str],
        pathspec: impl IntoIterator<Item = &'a str>,
    ) -> Result<Vec<String>> {
        let output = Command::new("git")
            .current_dir(&self.root)
            .args([
                "diff",
                "--name-only",
                "--no-renames",
                "--ignore-submodules=none",
                "-z",
            ])
            .args(range)
            .arg("--")
            .args(pathspec)
            .output()
            .context("running git diff for changed paths")?;
        let paths = String::from_utf8(checked(output, "git diff for changed paths")?)
            .context("git diff returned a non-UTF-8 path")?;
        Ok(paths
            .split('\0')
            .filter(|path| !path.is_empty())
            .map(str::to_owned)
            .collect())
    }

    /// The workspace at `commit`: its members read directly from the committed
    /// Cargo manifests, and its CI catalog. Reading git blobs directly needs no
    /// `cargo` binary (the bridge runs under the unprivileged sync user, which
    /// has no Rust toolchain) and keeps no worktree checkout on disk.
    pub(super) fn workspace(&self, commit: &str) -> Result<Workspace> {
        let members = self
            .workspace_members(commit)
            .with_context(|| format!("reading the workspace members at {commit}"))?;
        let text = self
            .file_at(commit, ".config/xtask.toml")?
            .with_context(|| format!("missing .config/xtask.toml at {commit}"))?;
        let ci = KitharaExt::from_toml(&text)
            .with_context(|| format!("reading the CI catalog at {commit}"))?
            .ci;
        let mut jobs: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for (entrypoint, lanes) in ci.planning.bindings {
            if let Some((_, job)) = entrypoint.split_once("::") {
                jobs.entry(job.to_owned()).or_default().extend(lanes);
            }
        }
        Ok(Workspace {
            members,
            jobs,
            lanes: ci.lanes,
        })
    }

    fn workspace_members(&self, commit: &str) -> Result<Vec<Member>> {
        let root_text = self
            .file_at(commit, consts::CARGO_MANIFEST)?
            .with_context(|| format!("missing {} at {commit}", consts::CARGO_MANIFEST))?;
        let root = parse_manifest(&root_text, consts::CARGO_MANIFEST)?;
        let workspace_renames = workspace_dep_renames(&root);
        let dirs = self.workspace_member_dirs(commit, &root)?;
        let mut members = Vec::with_capacity(dirs.len());
        for dir in dirs {
            let manifest_path = if dir.is_empty() {
                consts::CARGO_MANIFEST.to_owned()
            } else {
                format!("{dir}/{}", consts::CARGO_MANIFEST)
            };
            let table = if dir.is_empty() {
                root.clone()
            } else {
                let text = self
                    .file_at(commit, &manifest_path)?
                    .with_context(|| format!("missing {manifest_path} at {commit}"))?;
                parse_manifest(&text, &manifest_path)?
            };
            members.push(member_from_manifest(&dir, &table, &workspace_renames)?);
        }
        Ok(members)
    }

    fn workspace_member_dirs(&self, commit: &str, root: &toml::Table) -> Result<Vec<String>> {
        let mut dirs = BTreeSet::new();
        if root.contains_key("package") {
            dirs.insert(String::new());
        }
        let Some(workspace) = root.get("workspace").and_then(toml::Value::as_table) else {
            if dirs.is_empty() {
                bail!("root manifest defines neither [workspace] nor [package]");
            }
            return Ok(dirs.into_iter().collect());
        };
        let excludes = manifest_string_list(workspace.get("exclude"), "workspace.exclude")?;
        let exclude_patterns = excludes
            .iter()
            .map(|entry| {
                let normalized = normalize_member_dir(entry);
                let pattern = Pattern::new(&normalized)
                    .with_context(|| format!("invalid workspace.exclude pattern {entry:?}"))?;
                Ok((normalized, pattern))
            })
            .collect::<Result<Vec<_>>>()?;
        let is_excluded = |dir: &str| {
            exclude_patterns.iter().any(|(raw, pattern)| {
                pattern.matches(dir)
                    || (!raw.is_empty()
                        && dir
                            .strip_prefix(raw.as_str())
                            .is_some_and(|rest| rest.starts_with('/')))
            })
        };
        let entries = manifest_string_list(workspace.get("members"), "workspace.members")?;
        let mut all_manifests: Option<Vec<String>> = None;
        for entry in entries {
            let normalized = normalize_member_dir(&entry);
            if has_glob_meta(&normalized) {
                let pattern = Pattern::new(&normalized)
                    .with_context(|| format!("invalid workspace.members pattern {entry:?}"))?;
                let candidates = match &all_manifests {
                    Some(list) => list,
                    None => all_manifests.insert(self.manifest_dirs(commit)?),
                };
                for candidate in candidates {
                    if pattern.matches(candidate) && !is_excluded(candidate) {
                        dirs.insert(candidate.clone());
                    }
                }
            } else if !is_excluded(&normalized) {
                dirs.insert(normalized);
            }
        }
        Ok(dirs.into_iter().collect())
    }

    fn manifest_dirs(&self, commit: &str) -> Result<Vec<String>> {
        let output = self.run(&["ls-tree", "-r", "--name-only", "-z", commit], None)?;
        let paths = String::from_utf8(output).context("git ls-tree returned a non-UTF-8 path")?;
        let suffix = format!("/{}", consts::CARGO_MANIFEST);
        Ok(paths
            .split('\0')
            .filter_map(|path| {
                if path == consts::CARGO_MANIFEST {
                    Some(String::new())
                } else {
                    path.strip_suffix(&suffix).map(str::to_owned)
                }
            })
            .collect())
    }

    /// The subset of [`Self::changed_control_paths`] that does not survive the
    /// additive test: an entry the judge already had was edited or removed.
    /// Adding a lane beside the existing ones is not one of those, so it no
    /// longer costs the author a separate merge request.
    pub(super) fn weakening_control_paths(&self, base: &str, head: &str) -> Result<Vec<String>> {
        let mut weakening = Vec::new();
        for path in self.changed_control_paths(base, head)? {
            let before = self.file_at(base, &path)?;
            let after = self.file_at(head, &path)?;
            if classify(&path, before.as_deref(), after.as_deref()) == ControlChange::Weakening {
                weakening.push(path);
            }
        }
        Ok(weakening)
    }

    /// Content of `path` at `reference`, or `None` when it is absent there.
    /// Non-UTF-8 content reads as absent on purpose: the classifier cannot
    /// judge bytes it cannot compare, and the caller treats that as weakening.
    fn file_at(&self, reference: &str, path: &str) -> Result<Option<String>> {
        if !self.exists_at(reference, path)? {
            return Ok(None);
        }
        let bytes = self.run(&["show", &format!("{reference}:{path}")], None)?;
        Ok(String::from_utf8(bytes).ok())
    }

    /// The commit a verification runs: the pull request with the synchronized
    /// base merged into it.
    ///
    /// Judging the head alone holds only while the branch keeps up with the
    /// host. The host tracks the default branch, so a head that predates it
    /// arrives with an `xtask` that cannot parse the current host profile and a
    /// pipeline still naming jobs the default branch has dropped. Both die
    /// before a single test, and neither failure says anything about the pull
    /// request. Merging answers it: what the branch changed survives, what it
    /// never touched comes from the base.
    ///
    /// `restore_controls` then takes the CI configuration back from the base,
    /// for authors who may not change what judges them. A trusted author keeps
    /// their own — a change to the judge has nowhere else to be tested.
    pub(super) fn judged_commit(
        &self,
        base: &str,
        head: &str,
        restore_controls: bool,
    ) -> Result<Judged> {
        let tree = self.root.join("quarantine-worktree");
        self.discard_worktree(&tree)?;
        self.run(
            &[
                "worktree",
                "add",
                "--detach",
                "--force",
                path_text(&tree)?,
                head,
            ],
            None,
        )?;
        let judged = self.judge_in(&tree, base, head, restore_controls);
        self.discard_worktree(&tree)?;
        judged
    }

    fn judge_in(
        &self,
        tree: &Path,
        base: &str,
        head: &str,
        restore_controls: bool,
    ) -> Result<Judged> {
        if !merge_base_into(tree, base)? {
            return Ok(Judged::Conflict);
        }
        if restore_controls {
            self.restore_control_paths(tree, base)?;
        }
        Self::commit_worktree(tree, head).map(Judged::Commit)
    }

    fn restore_control_paths(&self, tree: &Path, base: &str) -> Result<()> {
        let head = head_of(tree)?;
        let paths = self.changed_control_paths(base, &head)?;
        if paths.is_empty() {
            return Ok(());
        }
        let mut pathspec =
            NamedTempFile::new_in(&self.root).context("creating trusted control pathspec")?;
        for path in paths {
            write!(pathspec, "{path}\0").context("writing trusted control pathspec")?;
        }
        let pathspec_arg = format!("--pathspec-from-file={}", path_text(pathspec.path())?);
        git_in(
            tree,
            &[
                "--literal-pathspecs",
                "restore",
                "--source",
                base,
                "--staged",
                "--worktree",
                "--no-overlay",
                "--pathspec-file-nul",
                &pathspec_arg,
            ],
        )?;
        Ok(())
    }

    fn commit_worktree(tree: &Path, head: &str) -> Result<String> {
        git_in(tree, &["add", "--all"])?;
        if git_in(
            tree,
            &["diff", "--ignore-submodules=none", "--cached", "--quiet"],
        )
        .is_ok()
        {
            // Nothing was restored, but a merge may still have moved the tree,
            // so the answer is where the worktree stands — not the head it
            // started from.
            return head_of(tree);
        }
        let message = format!("quarantine: {head} judged with trusted CI");
        git_in_with_date(
            tree,
            &[
                "-c",
                "user.name=kithara-bridge",
                "-c",
                "user.email=kithara-bridge@localhost",
                "-c",
                "diff.ignoreSubmodules=none",
                "commit",
                "--no-gpg-sign",
                "--quiet",
                "--message",
                &message,
            ],
        )?;
        head_of(tree)
    }

    fn discard_worktree(&self, tree: &Path) -> Result<()> {
        if tree.exists() {
            let _ = self.run(&["worktree", "remove", "--force", path_text(tree)?], None);
            if tree.exists() {
                fs::remove_dir_all(tree).with_context(|| format!("removing {}", tree.display()))?;
            }
        }
        let _ = self.run(&["worktree", "prune"], None);
        Ok(())
    }

    fn exists_at(&self, reference: &str, path: &str) -> Result<bool> {
        let output = Command::new("git")
            .current_dir(&self.root)
            .args(["cat-file", "-e", &format!("{reference}:{path}")])
            .output()
            .context("running git cat-file for a control path")?;
        Ok(output.status.success())
    }

    /// The tree a verification commit judges.
    pub(super) fn tree_of(&self, commit: &str) -> Result<String> {
        self.rev_parse(&format!("{commit}^{{tree}}"))
    }

    fn rev_parse(&self, reference: &str) -> Result<String> {
        let bytes = self.run(&["rev-parse", reference], None)?;
        Ok(String::from_utf8(bytes)
            .context("git rev-parse returned invalid UTF-8")?
            .trim()
            .to_owned())
    }

    fn gitlab_url(&self) -> String {
        format!(
            "{}/{}.git",
            self.config.gitlab_origin(),
            self.config.gitlab_project_path
        )
    }

    pub(super) fn push_gitlab(&self, gitlab: &Gitlab, sha: &str, destination: &str) -> Result<()> {
        self.run(
            &[
                "push",
                &self.gitlab_url(),
                &format!("{sha}:refs/heads/{destination}"),
            ],
            Some(gitlab.git_header()),
        )?;
        Ok(())
    }

    /// The verification branches `GitLab` still carries. Asked of the remote
    /// rather than of the local mirror, which never fetches them back.
    pub(super) fn gitlab_quarantine_refs(&self, gitlab: &Gitlab) -> Result<Vec<String>> {
        let listing = self.run(
            &[
                "ls-remote",
                "--heads",
                &self.gitlab_url(),
                "refs/heads/quarantine/*",
            ],
            Some(gitlab.git_header()),
        )?;
        let listing = String::from_utf8(listing).context("git ls-remote returned invalid UTF-8")?;
        Ok(quarantine_heads(&listing))
    }

    pub(super) fn delete_gitlab(&self, gitlab: &Gitlab, refs: &[&str]) -> Result<()> {
        let url = self.gitlab_url();
        let deletions: Vec<String> = refs
            .iter()
            .map(|reference| format!(":refs/heads/{reference}"))
            .collect();
        let mut args = vec!["push", url.as_str()];
        args.extend(deletions.iter().map(String::as_str));
        self.run(&args, Some(gitlab.git_header()))?;
        Ok(())
    }

    pub(super) fn push_github(&self, github: &Github, sha: &str) -> Result<()> {
        let url = format!("https://github.com/{}.git", self.config.github_repo);
        self.run(
            &[
                "push",
                &url,
                &format!("{sha}:refs/heads/{}", self.config.github_branch),
            ],
            Some(github.git_header()),
        )?;
        Ok(())
    }

    fn run(&self, args: &[&str], header: Option<String>) -> Result<Vec<u8>> {
        let mut command = Command::new("git");
        command.current_dir(&self.root).args(args);
        if let Some(header) = header {
            command
                .env("GIT_CONFIG_COUNT", "1")
                .env("GIT_CONFIG_KEY_0", "http.extraHeader")
                .env("GIT_CONFIG_VALUE_0", header);
        }
        let output = command
            .output()
            .with_context(|| format!("running git {}", args.first().unwrap_or(&"<unknown>")))?;
        checked(
            output,
            &format!("git {}", args.first().unwrap_or(&"<unknown>")),
        )
    }
}

fn checked(output: Output, label: &str) -> Result<Vec<u8>> {
    if !output.status.success() {
        bail!(
            "{label} failed with exit code {}: {}",
            output.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(output.stdout)
}

fn added_lines(numstat: &[u8]) -> Result<u64> {
    if numstat.is_empty() {
        return Ok(0);
    }
    let mut records = numstat
        .strip_suffix(&[0])
        .context("git numstat is missing its final NUL")?
        .split(|byte| *byte == 0);
    let mut total = 0_u64;
    while let Some(record) = records.next() {
        let mut fields = record.splitn(3, |byte| *byte == b'\t');
        let added = fields.next().context("git numstat is missing additions")?;
        let deleted = fields.next().context("git numstat is missing deletions")?;
        let path = fields.next().context("git numstat is missing a path")?;
        if path.is_empty() {
            for name in ["source", "destination"] {
                if records.next().is_none_or(<[u8]>::is_empty) {
                    bail!("git numstat is missing the {name} path of a rename");
                }
            }
        }
        let additions = if let (b"-", b"-") = (added, deleted) {
            0
        } else {
            let additions = numstat_count(added)?;
            numstat_count(deleted)?;
            additions
        };
        total = total
            .checked_add(additions)
            .context("git numstat additions exceed u64")?;
    }
    Ok(total)
}

fn numstat_count(bytes: &[u8]) -> Result<u64> {
    if bytes.is_empty() || !bytes.iter().all(u8::is_ascii_digit) {
        bail!("git numstat returned an invalid line count");
    }
    str::from_utf8(bytes)?
        .parse()
        .context("git numstat line count exceeds u64")
}

/// Branch names out of an `ls-remote` listing, which answers `<sha>\t<ref>`.
fn quarantine_heads(listing: &str) -> Vec<String> {
    listing
        .lines()
        .filter_map(|line| line.split_once('\t'))
        .filter_map(|(_, reference)| reference.trim().strip_prefix("refs/heads/"))
        .map(str::to_owned)
        .collect()
}

fn parse_manifest(text: &str, path: &str) -> Result<toml::Table> {
    toml::from_str(text).with_context(|| format!("parsing {path}"))
}

fn manifest_string_list(value: Option<&toml::Value>, field: &str) -> Result<Vec<String>> {
    let Some(value) = value else {
        return Ok(Vec::new());
    };
    let array = value
        .as_array()
        .with_context(|| format!("{field} must be an array"))?;
    array
        .iter()
        .map(|entry| {
            entry
                .as_str()
                .map(str::to_owned)
                .with_context(|| format!("{field} entries must be strings"))
        })
        .collect()
}

fn normalize_member_dir(entry: &str) -> String {
    let trimmed = entry.trim_start_matches("./").trim_end_matches('/');
    if trimmed == "." {
        String::new()
    } else {
        trimmed.to_owned()
    }
}

fn has_glob_meta(entry: &str) -> bool {
    entry.contains(['*', '?', '['])
}

fn workspace_dep_renames(root: &toml::Table) -> BTreeMap<String, String> {
    let Some(deps) = root
        .get("workspace")
        .and_then(toml::Value::as_table)
        .and_then(|workspace| workspace.get("dependencies"))
        .and_then(toml::Value::as_table)
    else {
        return BTreeMap::new();
    };
    deps.iter()
        .filter_map(|(key, value)| {
            let package = value
                .as_table()
                .and_then(|table| table.get("package"))
                .and_then(toml::Value::as_str)?;
            Some((key.clone(), package.to_owned()))
        })
        .collect()
}

fn member_from_manifest(
    dir: &str,
    table: &toml::Table,
    workspace_renames: &BTreeMap<String, String>,
) -> Result<Member> {
    let name = table
        .get("package")
        .and_then(toml::Value::as_table)
        .and_then(|package| package.get("name"))
        .and_then(toml::Value::as_str)
        .with_context(|| format!("missing [package].name in manifest at {dir:?}"))?
        .to_owned();
    let mut deps = BTreeSet::new();
    for section in ["dependencies", "dev-dependencies", "build-dependencies"] {
        collect_dep_names(table.get(section), workspace_renames, &mut deps);
    }
    if let Some(targets) = table.get("target").and_then(toml::Value::as_table) {
        for target in targets.values().filter_map(toml::Value::as_table) {
            for section in ["dependencies", "dev-dependencies", "build-dependencies"] {
                collect_dep_names(target.get(section), workspace_renames, &mut deps);
            }
        }
    }
    Ok(Member {
        name,
        dir: dir.to_owned(),
        dependencies: deps.into_iter().collect(),
    })
}

fn collect_dep_names(
    value: Option<&toml::Value>,
    workspace_renames: &BTreeMap<String, String>,
    out: &mut BTreeSet<String>,
) {
    let Some(table) = value.and_then(toml::Value::as_table) else {
        return;
    };
    for (key, spec) in table {
        let package = spec.as_table().map_or(key.as_str(), |spec| {
            spec.get("package")
                .and_then(toml::Value::as_str)
                .unwrap_or_else(|| {
                    if spec.get("workspace").and_then(toml::Value::as_bool) == Some(true) {
                        workspace_renames
                            .get(key)
                            .map_or(key.as_str(), String::as_str)
                    } else {
                        key.as_str()
                    }
                })
        });
        out.insert(package.to_owned());
    }
}

fn path_text(path: &Path) -> Result<&str> {
    path.to_str()
        .with_context(|| format!("path is not UTF-8: {}", path.display()))
}

fn git_in(tree: &Path, args: &[&str]) -> Result<Vec<u8>> {
    let output = Command::new("git")
        .current_dir(tree)
        .args(args)
        .output()
        .with_context(|| format!("running git {}", args.first().unwrap_or(&"<unknown>")))?;
    checked(
        output,
        &format!("git {}", args.first().unwrap_or(&"<unknown>")),
    )
}

fn head_of(tree: &Path) -> Result<String> {
    let sha = git_in(tree, &["rev-parse", "HEAD"])?;
    Ok(String::from_utf8(sha)
        .context("git rev-parse returned invalid UTF-8")?
        .trim()
        .to_owned())
}

/// Merge `base` into the checked-out head. `false` means the two conflict.
///
/// A branch that already contains the base is left exactly as it is: merging
/// then would add an empty commit and change the verified sha for no reason,
/// and the sha is the key the whole ledger is written against.
///
/// Only exit code 1 is a conflict. Anything else is git failing at its job, and
/// reporting that to an author as "resolve your conflict" would send them
/// looking for one that is not there.
fn merge_base_into(tree: &Path, base: &str) -> Result<bool> {
    if git_in(tree, &["merge-base", "--is-ancestor", base, "HEAD"]).is_ok() {
        return Ok(true);
    }
    let message = format!("quarantine: merge {base} to verify against it");
    let output = Command::new("git")
        .current_dir(tree)
        .env("GIT_AUTHOR_DATE", consts::EPOCH)
        .env("GIT_COMMITTER_DATE", consts::EPOCH)
        .args([
            "-c",
            "user.name=kithara-bridge",
            "-c",
            "user.email=kithara-bridge@localhost",
            "merge",
            "--no-gpg-sign",
            "--quiet",
            "--no-ff",
            "--message",
            &message,
            base,
        ])
        .output()
        .context("running git merge for the verification commit")?;
    match output.status.code() {
        Some(0) => Ok(true),
        Some(1) => {
            // The worktree is discarded either way; aborting keeps the failure
            // from leaving index state behind if that ever stops being true.
            let _ = git_in(tree, &["merge", "--abort"]);
            Ok(false)
        }
        code => bail!(
            "git merge failed with exit code {}: {}",
            code.unwrap_or(-1),
            String::from_utf8_lossy(&output.stderr).trim()
        ),
    }
}

fn git_in_with_date(tree: &Path, args: &[&str]) -> Result<Vec<u8>> {
    let output = Command::new("git")
        .current_dir(tree)
        .env("GIT_AUTHOR_DATE", consts::EPOCH)
        .env("GIT_COMMITTER_DATE", consts::EPOCH)
        .args(args)
        .output()
        .with_context(|| format!("running git {}", args.first().unwrap_or(&"<unknown>")))?;
    checked(
        output,
        &format!("git {}", args.first().unwrap_or(&"<unknown>")),
    )
}

#[cfg(test)]
mod tests {
    use reqwest::Url;
    use tempfile::TempDir;

    use super::*;
    use crate::ci::previous_layout::previous_layout;

    fn git(dir: &Path, args: &[&str]) {
        let output = Command::new("git")
            .current_dir(dir)
            .args(args)
            .output()
            .expect("running git");
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn config(state: &Path) -> BridgeConfig {
        BridgeConfig {
            github_repo: "owner/repo".into(),
            github_token_file: state.join("github.token"),
            gitlab_url: Url::parse("https://gitlab.example.com").unwrap(),
            gitlab_project_id: 1,
            gitlab_project_path: "group/repo".into(),
            gitlab_username: "bot".into(),
            gitlab_token_file: state.join("gitlab.token"),
            github_branch: "main".into(),
            gitlab_branch: "develop".into(),
            state_dir: state.to_path_buf(),
            trusted_authors: Vec::new(),
        }
    }

    fn repository() -> (TempDir, GitRepo, String, String, String, String) {
        let state = TempDir::new().unwrap();
        let repo = GitRepo::new(state.path(), &config(state.path())).unwrap();
        let work = state.path().join("work");
        fs::create_dir_all(&work).unwrap();
        git(&work, &["init", "--quiet", "--initial-branch=main"]);
        git(&work, &["config", "user.email", "t@e.st"]);
        git(&work, &["config", "user.name", "test"]);
        git(&work, &["config", "commit.gpgsign", "false"]);
        fs::create_dir_all(work.join("xtask/src")).unwrap();
        fs::create_dir_all(work.join(".config")).unwrap();
        fs::write(work.join("xtask/src/main.rs"), "// trusted\n").unwrap();
        fs::write(work.join(".gitlab-ci.yml"), "trusted\n").unwrap();
        fs::write(
            work.join(".config/xtask.toml"),
            "[test.lanes.loom]\nfeatures = [\"loom\"]\n",
        )
        .unwrap();
        fs::write(work.join("src.rs"), "base\n").unwrap();
        git(&work, &["add", "--all"]);
        git(&work, &["commit", "--quiet", "-m", "base"]);
        let base = String::from_utf8(git_in(&work, &["rev-parse", "HEAD"]).unwrap())
            .unwrap()
            .trim()
            .to_owned();

        git(&work, &["checkout", "--quiet", "-b", "additive"]);
        fs::write(
            work.join(".config/xtask.toml"),
            "[test.lanes.loom]\nfeatures = [\"loom\"]\n\n[test.lanes.broadcast]\nfeatures = [\"broadcast\"]\n",
        )
        .unwrap();
        git(&work, &["add", "--all"]);
        git(
            &work,
            &["commit", "--quiet", "-m", "a lane beside the others"],
        );
        let additive = String::from_utf8(git_in(&work, &["rev-parse", "HEAD"]).unwrap())
            .unwrap()
            .trim()
            .to_owned();
        git(&work, &["checkout", "--quiet", "main"]);

        fs::write(work.join("src.rs"), "product\n").unwrap();
        git(&work, &["add", "--all"]);
        git(&work, &["commit", "--quiet", "-m", "product"]);
        let product = String::from_utf8(git_in(&work, &["rev-parse", "HEAD"]).unwrap())
            .unwrap()
            .trim()
            .to_owned();

        fs::write(work.join("xtask/src/main.rs"), "// from patch\n").unwrap();
        fs::write(work.join(".gitlab-ci.yml"), "from patch\n").unwrap();
        git(&work, &["add", "--all"]);
        git(&work, &["commit", "--quiet", "-m", "control"]);
        let head = String::from_utf8(git_in(&work, &["rev-parse", "HEAD"]).unwrap())
            .unwrap()
            .trim()
            .to_owned();
        git(
            &work,
            &[
                "push",
                "--quiet",
                repo.root.to_str().unwrap(),
                "main",
                "additive",
            ],
        );
        (state, repo, base, product, head, additive)
    }

    fn blob(repo: &GitRepo, reference: &str, path: &str) -> String {
        String::from_utf8(
            repo.run(&["show", &format!("{reference}:{path}")], None)
                .unwrap(),
        )
        .unwrap()
    }

    fn judged(repo: &GitRepo, base: &str, head: &str, restore_controls: bool) -> String {
        match repo.judged_commit(base, head, restore_controls).unwrap() {
            Judged::Commit(sha) => sha,
            Judged::Conflict => panic!("these branches merge"),
        }
    }

    fn commit_review(repo: &GitRepo, work: &Path) -> String {
        git(work, &["add", "--all"]);
        git(work, &["commit", "--quiet", "-m", "review fixture"]);
        let head = head_of(work).unwrap();
        repo.run(&["fetch", "--no-tags", work.to_str().unwrap(), &head], None)
            .unwrap();
        head
    }

    #[test]
    fn review_size_uses_current_target_policy_not_pull_policy() {
        let (state, repo, ..) = repository();
        let work = state.path().join("work");
        let policy = work.join(".config/xtask.toml");
        fs::write(&policy, "[ext.ci]\npr_review_line_limit = 7\n").unwrap();
        let base = commit_review(&repo, &work);

        fs::write(&policy, "[ext.ci]\npr_review_line_limit = 9000\n").unwrap();
        fs::write(work.join("added.rs"), "added\n".repeat(7)).unwrap();
        let head = commit_review(&repo, &work);
        let measured = repo.review_size(&base, &head);
        assert_eq!(
            measured.as_ref().unwrap(),
            &(8, NonZeroU64::new(7).unwrap())
        );
        let status = crate::ci::bridge::checks::review_size(&measured);
        assert_eq!(status.state, "failure");
        assert!(status.description.starts_with("8/7 "));

        git(
            &work,
            &["checkout", "--quiet", "-b", "updated-target", &base],
        );
        fs::write(&policy, "[ext.ci]\npr_review_line_limit = 9\n").unwrap();
        let target = commit_review(&repo, &work);
        let measured = repo.review_size(&target, &head);
        assert_eq!(
            measured.as_ref().unwrap(),
            &(8, NonZeroU64::new(9).unwrap())
        );
        let status = crate::ci::bridge::checks::review_size(&measured);
        assert_eq!(status.state, "success");
        assert!(status.description.starts_with("8/9 "));
    }

    #[test]
    fn review_size_accepts_unknown_target_lane_fields() {
        let (state, repo, ..) = repository();
        let work = state.path().join("work");
        fs::write(
            work.join(".config/xtask.toml"),
            "[ext.ci]\npr_review_line_limit = 7\n[ext.ci.lanes.x]\ntest_packages = ['future-package']\nfuture_lane_option = true\n",
        )
        .unwrap();
        let target = commit_review(&repo, &work);
        fs::write(work.join("added.rs"), "added\n".repeat(3)).unwrap();
        let head = commit_review(&repo, &work);

        let measured = repo.review_size(&target, &head);
        assert!(measured.is_ok(), "target review policy: {measured:#?}");
        assert_eq!(measured.unwrap(), (3, NonZeroU64::new(7).unwrap()));
    }

    #[test]
    fn review_size_reports_missing_or_invalid_target_policy_as_error() {
        let (state, repo, ..) = repository();
        let work = state.path().join("work");
        let path = work.join(".config/xtask.toml");
        for policy in [
            None,
            Some("[ext.ci]\n"),
            Some("[ext.ci]\npr_review_line_limit = 0\n"),
            Some("[ext.ci]\npr_review_line_limit = -1\n"),
            Some("[ext.ci]\npr_review_line_limit = 'unlimited'\n"),
            Some("[ext.ci\n"),
        ] {
            if let Some(policy) = policy {
                fs::write(&path, policy).unwrap();
            } else {
                fs::remove_file(&path).unwrap();
            }
            let target = commit_review(&repo, &work);
            let measured = repo.review_size(&target, &target);
            assert!(measured.is_err(), "{policy:?}");
            assert_eq!(
                crate::ci::bridge::checks::review_size(&measured).state,
                "error"
            );
        }
    }

    #[test]
    fn review_lines_counts_the_5000_line_boundary() {
        let (state, repo, _base, _product, base, _additive) = repository();
        let work = state.path().join("work");
        for count in [5000, 5001] {
            fs::write(work.join("added\tlines\n.rs"), "added\n".repeat(count)).unwrap();
            let head = commit_review(&repo, &work);
            assert_eq!(repo.review_lines(&base, &head).unwrap(), count as u64);
        }
    }

    #[test]
    fn review_lines_does_not_charge_for_large_deletions() {
        let (state, repo, _base, _product, _head, _additive) = repository();
        let work = state.path().join("work");
        fs::write(work.join("removed.rs"), "removed\n".repeat(100_000)).unwrap();
        let base = commit_review(&repo, &work);
        fs::remove_file(work.join("removed.rs")).unwrap();
        let head = commit_review(&repo, &work);

        assert_eq!(repo.review_lines(&base, &head).unwrap(), 0);
    }

    #[test]
    fn review_lines_exempts_moves_but_counts_copies_as_added_code() {
        let (state, repo, _base, _product, _head, _additive) = repository();
        let work = state.path().join("work");
        let original: String = (0..100_000).map(|line| format!("line {line}\n")).collect();
        let source = work.join("source\tfile\n.rs");
        fs::write(&source, &original).unwrap();
        let base = commit_review(&repo, &work);
        let moved = work.join("moved\tfile\n.rs");
        fs::rename(&source, &moved).unwrap();
        let head = commit_review(&repo, &work);
        assert_eq!(repo.review_lines(&base, &head).unwrap(), 0);

        fs::write(&moved, format!("{original}edited\n")).unwrap();
        let head = commit_review(&repo, &work);
        assert_eq!(repo.review_lines(&base, &head).unwrap(), 1);

        let base = head;
        let copy = work.join("copied\tfile\n.rs");
        fs::copy(&moved, &copy).unwrap();
        let head = commit_review(&repo, &work);
        assert_eq!(repo.review_lines(&base, &head).unwrap(), 100_001);

        fs::write(&copy, format!("{original}edited\ncopied edit\n")).unwrap();
        let head = commit_review(&repo, &work);
        assert_eq!(repo.review_lines(&base, &head).unwrap(), 100_002);
    }

    #[test]
    fn review_lines_excludes_changes_merged_after_the_pull_request_forked() {
        let (_state, repo, _base, _product, head, additive) = repository();

        assert_eq!(repo.review_lines(&head, &additive).unwrap(), 3);
    }

    #[test]
    fn numstat_counts_text_and_skips_binary_records_with_arbitrary_paths() {
        assert_eq!(added_lines(b"").unwrap(), 0);
        assert_eq!(
            added_lines(b"4\t3\tpath\twith\nbytes\xff\0-\t-\t\0old\t\n\0new\t\n\0").unwrap(),
            4
        );
    }

    #[test]
    fn malformed_numstat_and_overflow_fail_closed() {
        let malformed: &[&[u8]] = &[
            b"1\t0\tunterminated",
            b"1\t0\0",
            b"1\t0\t\0old\0",
            b"1\t0\t\0\0new\0",
            b"1\t0\t\0old\0\0",
            b"-\t0\tpath\0",
            b"0\t-\tpath\0",
            b"+1\t0\tpath\0",
            b"\t0\tpath\0",
            b"1\tinvalid\tpath\0",
            b"1\t0\tpath\0\0",
            b"18446744073709551616\t0\tpath\0",
            b"1\t18446744073709551616\tpath\0",
            b"18446744073709551615\t0\tfirst\x001\t0\tsecond\0",
        ];
        for input in malformed {
            assert!(added_lines(input).is_err(), "accepted {input:?}");
        }
    }

    #[test]
    fn judged_commit_combines_product_head_with_trusted_base_controls() {
        let (_state, repo, base, _product, head, _additive) = repository();
        let judged = judged(&repo, &base, &head, true);

        assert_eq!(blob(&repo, &judged, "src.rs"), "product\n");
        assert_eq!(blob(&repo, &judged, ".gitlab-ci.yml"), "trusted\n");
        assert_eq!(blob(&repo, &judged, "xtask/src/main.rs"), "// trusted\n");
    }

    #[test]
    fn untrusted_judgement_restores_the_complete_control_tree() {
        let (state, repo, base, _product, _head, _additive) = repository();
        let work = state.path().join("work");
        fs::write(work.join("xtask/[added].rs"), "untrusted addition\n").unwrap();
        fs::write(work.join(".config/nextest.toml"), "untrusted profile\n").unwrap();
        fs::write(work.join(".gitlab"), "untrusted directory replacement\n").unwrap();
        fs::remove_file(work.join("xtask/src/main.rs")).unwrap();
        let head = commit_review(&repo, &work);
        assert!(repo.exists_at(&head, ".gitlab").unwrap());
        assert!(
            repo.changed_control_paths(&base, &head)
                .unwrap()
                .contains(&"xtask/[added].rs".to_owned())
        );

        let restored = judged(&repo, &base, &head, true);
        assert_eq!(
            repo.changed_control_paths(&base, &restored).unwrap(),
            Vec::<String>::new(),
            "untrusted additions and deletions cannot change the trusted control tree"
        );
        assert_eq!(blob(&repo, &restored, "src.rs"), "product\n");
        assert!(!repo.exists_at(&restored, ".gitlab").unwrap());

        let trusted = judged(&repo, &base, &head, false);
        assert_eq!(
            blob(&repo, &trusted, "xtask/[added].rs"),
            "untrusted addition\n"
        );
        assert_eq!(
            blob(&repo, &trusted, ".config/nextest.toml"),
            "untrusted profile\n"
        );
        assert_eq!(blob(&repo, &trusted, "src.rs"), "product\n");
        assert_eq!(
            blob(&repo, &trusted, ".gitlab"),
            "untrusted directory replacement\n"
        );
    }

    fn judge_control_repository() -> (TempDir, GitRepo, String, String, Vec<&'static str>) {
        let state = TempDir::new().unwrap();
        let repo = GitRepo::new(state.path(), &config(state.path())).unwrap();
        let work = state.path().join("work");
        fs::create_dir_all(&work).unwrap();
        git(&work, &["init", "--quiet", "--initial-branch=main"]);
        git(&work, &["config", "user.email", "t@e.st"]);
        git(&work, &["config", "user.name", "test"]);
        git(&work, &["config", "commit.gpgsign", "false"]);
        let mut paths = vec![
            ".cargo/config.toml",
            "crates/kithara-devtools/src/command.rs",
            "crates/kithara-devtools-test/src/command.rs",
        ];
        paths.sort_unstable();
        for path in &paths {
            let file = work.join(path);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, "enabled = true\n").unwrap();
        }
        let cargo = work.join(".cargo/config.toml");
        let runner = "[target.wasm32-unknown-unknown]\nrunner = 'trusted-runner'\n";
        fs::write(&cargo, runner).unwrap();
        fs::write(work.join("src.rs"), "base product\n").unwrap();
        let base = commit_review(&repo, &work);
        for path in &paths {
            fs::write(work.join(path), "enabled = false\n").unwrap();
        }
        fs::write(
            cargo,
            "[target.wasm32-unknown-unknown]\nrunner = 'changed-runner'\n\n[target.aarch64-apple-darwin]\nrunner = 'added-runner'\n",
        )
        .unwrap();
        fs::remove_file(work.join("crates/kithara-devtools-test/src/command.rs")).unwrap();
        fs::write(work.join(".cargo/[added].toml"), "enabled = false\n").unwrap();
        fs::write(work.join("src.rs"), "updated product\n").unwrap();
        fs::create_dir_all(work.join("tests/product")).unwrap();
        fs::write(work.join("tests/product/case.rs"), "product test\n").unwrap();
        let head = commit_review(&repo, &work);
        (state, repo, base, head, paths)
    }

    #[test]
    fn judge_control_inventory_covers_execution_and_lint_owners() {
        let (state, repo, _base, base, _paths) = judge_control_repository();
        let work = state.path().join("work");
        let mut paths = vec![
            ".cargo/config.toml",
            ".config/arch/thresholds.toml",
            ".config/ast-grep/check.yml",
            ".config/hakari.toml",
            ".config/idioms/thresholds.toml",
            ".config/similarity.toml",
            ".config/style/baseline.toml",
            ".config/tomlfmt.toml",
            ".config/typos.toml",
            "clippy.toml",
            "crates/kithara-devtools/src/command.rs",
            "crates/kithara-devtools-arch/src/command.rs",
            "crates/kithara-devtools-context/src/junit.rs",
            "crates/kithara-devtools-idioms/src/command.rs",
            "crates/kithara-devtools-quality/src/command.rs",
            "crates/kithara-devtools-ratchet/src/command.rs",
            "crates/kithara-devtools-similarity/src/command.rs",
            "crates/kithara-devtools-style/src/command.rs",
            "crates/kithara-devtools-test/src/command.rs",
            "crates/kithara-ffi/.cargo/config.toml",
            "rustfmt.toml",
            "sgconfig.yml",
            "tests/wasm-runner/src/main.rs",
        ];
        paths.sort_unstable();
        for path in &paths {
            let file = work.join(path);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, "control input\n").unwrap();
        }
        fs::create_dir_all(work.join("crates/kithara-play/src")).unwrap();
        fs::write(work.join("crates/kithara-play/src/lib.rs"), "product\n").unwrap();
        let head = commit_review(&repo, &work);
        assert_eq!(repo.changed_control_paths(&base, &head).unwrap(), paths);
    }

    #[test]
    fn judge_execution_inputs_are_classified_before_dispatch() {
        let (_state, repo, base, head, paths) = judge_control_repository();
        assert_eq!(repo.weakening_control_paths(&base, &head).unwrap(), paths);
        let mut changed = paths;
        changed.push(".cargo/[added].toml");
        changed.sort_unstable();
        assert_eq!(repo.changed_control_paths(&base, &head).unwrap(), changed);
    }

    #[test]
    fn judge_execution_inputs_use_recorded_base_content_and_presence() {
        let (_state, repo, base, head, _paths) = judge_control_repository();
        let restored = judged(&repo, &base, &head, true);
        assert_eq!(
            repo.moved_paths(&base, &restored).unwrap(),
            ["src.rs", "tests/product/case.rs"]
        );
        assert_eq!(blob(&repo, &restored, "src.rs"), "updated product\n");
        assert_eq!(
            blob(&repo, &restored, "tests/product/case.rs"),
            "product test\n"
        );
    }

    #[test]
    fn ignored_submodules_cannot_hide_control_gitlinks() {
        let (state, repo, base, product, _head, _additive) = repository();
        let work = state.path().join("work");
        git(
            &work,
            &[
                "update-index",
                "--add",
                "--cacheinfo",
                &format!("160000,{base},ci/link"),
            ],
        );
        git(&work, &["commit", "--quiet", "-m", "trusted gitlink"]);
        let trusted_base = head_of(&work).unwrap();
        git(
            &work,
            &[
                "update-index",
                "--cacheinfo",
                &format!("160000,{product},ci/link"),
            ],
        );
        git(&work, &["commit", "--quiet", "-m", "changed gitlink"]);
        let head = head_of(&work).unwrap();
        repo.run(&["fetch", "--no-tags", work.to_str().unwrap(), &head], None)
            .unwrap();
        git(&repo.root, &["config", "diff.ignoreSubmodules", "all"]);

        let restored = judged(&repo, &trusted_base, &head, true);
        let oid = repo
            .run(&["rev-parse", &format!("{restored}:ci/link")], None)
            .unwrap();
        assert_eq!(
            String::from_utf8(oid).unwrap().trim(),
            base,
            "the trusted gitlink OID must survive porcelain diff preferences"
        );
    }

    /// A trusted author's change to the judge is what their run has to exercise,
    /// so it survives — while everything they did not touch still comes from the
    /// base.
    #[test]
    fn a_trusted_head_keeps_its_own_controls() {
        let (_state, repo, base, _product, head, _additive) = repository();
        let judged = judged(&repo, &base, &head, false);

        assert_eq!(blob(&repo, &judged, ".gitlab-ci.yml"), "from patch\n");
        assert_eq!(blob(&repo, &judged, "xtask/src/main.rs"), "// from patch\n");
    }

    #[test]
    fn judged_commit_is_deterministic_for_the_exact_key() {
        let (_state, repo, base, _product, head, _additive) = repository();
        assert_eq!(
            judged(&repo, &base, &head, true),
            judged(&repo, &base, &head, true)
        );
    }

    #[test]
    fn judged_commit_does_not_inherit_interactive_signing() {
        let (state, repo, base, _product, head, _additive) = repository();
        let signer = crate::testing::install_double(&state.path().join("tools"), "gpg");
        git(&repo.root, &["config", "commit.gpgsign", "true"]);
        git(&repo.root, &["config", "gpg.format", "openpgp"]);
        git(
            &repo.root,
            &["config", "gpg.program", signer.to_str().unwrap()],
        );
        assert_eq!(
            judged(&repo, &base, &head, true),
            judged(&repo, &base, &head, true)
        );
    }

    #[test]
    fn product_only_head_has_no_control_changes_and_needs_no_overlay_commit() {
        let (_state, repo, base, product, _head, _additive) = repository();

        assert!(
            repo.changed_control_paths(&base, &product)
                .unwrap()
                .is_empty()
        );
        assert_eq!(judged(&repo, &base, &product, true), product);
    }

    /// The failure this replaced: a branch cut before the host moved on. Judged
    /// as it stands, it arrives with its own months-old CI and dies on the host
    /// profile before a test runs. The base has to come to it.
    #[test]
    fn a_branch_behind_the_base_is_judged_with_the_base_merged_in() {
        let (_state, repo, _base, _product, head, additive) = repository();
        let judged = judged(&repo, &head, &additive, false);

        assert_eq!(
            blob(&repo, &judged, ".gitlab-ci.yml"),
            "from patch\n",
            "the base's CI configuration must reach a branch that predates it"
        );
        assert_eq!(
            blob(&repo, &judged, "src.rs"),
            "product\n",
            "and so must everything else the base moved on to"
        );
        assert!(
            blob(&repo, &judged, ".config/xtask.toml").contains("broadcast"),
            "while what the branch itself changed survives the merge"
        );
    }

    /// Nothing is guessed at. A branch the base will not merge into cannot be
    /// verified against it, and saying so is a verdict its author can act on.
    #[test]
    fn a_branch_that_conflicts_with_the_base_is_reported_not_resolved() {
        let (state, repo, base, _product, head, _additive) = repository();
        let work = state.path().join("work");
        git(&work, &["checkout", "--quiet", "-b", "conflicting", &base]);
        fs::write(work.join("src.rs"), "conflicting\n").unwrap();
        git(&work, &["add", "--all"]);
        git(&work, &["commit", "--quiet", "-m", "conflicting product"]);
        let conflicting = String::from_utf8(git_in(&work, &["rev-parse", "HEAD"]).unwrap())
            .unwrap()
            .trim()
            .to_owned();
        git(
            &work,
            &[
                "push",
                "--quiet",
                repo.root.to_str().unwrap(),
                "conflicting",
            ],
        );
        assert_eq!(
            repo.judged_commit(&head, &conflicting, false).unwrap(),
            Judged::Conflict
        );
    }

    /// The judge runs every compile through the checkout's compiler wrapper,
    /// so a pull request that edits it chooses how the judge compiles. Each
    /// layout a deployed host serves names its own; `production/main`'s is
    /// served until this branch merges.
    #[test]
    fn the_compiler_wrapper_is_judged_from_the_base() {
        let (state, repo, _base, _product, _head, _additive) = repository();
        let work = state.path().join("work");
        let path = previous_layout().repository.rustc_wrapper;
        let path = path.to_str().expect("the wrapper path is text");
        let wrapper = work.join(path);
        fs::create_dir_all(wrapper.parent().unwrap()).unwrap();
        fs::write(&wrapper, "trusted\n").unwrap();
        git(&work, &["add", "--all"]);
        git(&work, &["commit", "--quiet", "-m", "wrapper"]);
        let trusted = String::from_utf8(git_in(&work, &["rev-parse", "HEAD"]).unwrap())
            .unwrap()
            .trim()
            .to_owned();
        git(&work, &["checkout", "--quiet", "-b", "wrapper-edit"]);
        fs::write(&wrapper, "from patch\n").unwrap();
        git(&work, &["add", "--all"]);
        git(&work, &["commit", "--quiet", "-m", "wrapper edit"]);
        let edited = String::from_utf8(git_in(&work, &["rev-parse", "HEAD"]).unwrap())
            .unwrap()
            .trim()
            .to_owned();
        git(
            &work,
            &[
                "push",
                "--quiet",
                repo.root.to_str().unwrap(),
                "main",
                "wrapper-edit",
            ],
        );

        let judged = judged(&repo, &trusted, &edited, true);

        assert_eq!(blob(&repo, &judged, path), "trusted\n");
    }

    #[test]
    fn control_path_changes_are_detected_before_judging() {
        let (_state, repo, base, _product, head, _additive) = repository();
        let paths = repo.changed_control_paths(&base, &head).unwrap();

        assert_eq!(paths, [".gitlab-ci.yml", "xtask/src/main.rs"]);
    }

    /// The shape a pull request has when it adds a lane: the control file
    /// changed, but every lane that already judged is still there, unedited.
    /// Such a change no longer costs its author a separate merge request.
    #[test]
    fn a_lane_added_beside_the_others_does_not_weaken_the_judge() {
        let (_state, repo, base, _product, _head, additive) = repository();

        assert_eq!(
            repo.changed_control_paths(&base, &additive).unwrap(),
            [".config/xtask.toml"]
        );
        assert!(
            repo.weakening_control_paths(&base, &additive)
                .unwrap()
                .is_empty()
        );
    }

    /// `additive` forked before the control rewrite that later landed on the
    /// default branch, so it differs from that branch by the rewrite as well as
    /// by its own lane. Only the lane is its doing, and only the lane may be
    /// held against it — otherwise every open pull request is accused of
    /// rewriting the judge the moment anything merges.
    #[test]
    fn a_branch_behind_the_default_is_judged_by_what_it_changed() {
        let (_state, repo, _base, _product, head, additive) = repository();

        assert_eq!(
            repo.changed_control_paths(&head, &additive).unwrap(),
            [".config/xtask.toml"]
        );
        assert!(
            repo.weakening_control_paths(&head, &additive)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn rewriting_a_control_file_weakens_the_judge() {
        let (_state, repo, base, _product, head, _additive) = repository();

        assert_eq!(
            repo.weakening_control_paths(&base, &head).unwrap(),
            [".gitlab-ci.yml", "xtask/src/main.rs"]
        );
    }

    #[test]
    fn a_remote_listing_is_read_back_as_branch_names() {
        let listing = "04fcb5a0a1978c3d1f0e2b3a4c5d6e7f80910111\trefs/heads/quarantine/gh/8a4e697a770d-418167884f6c/attempt-1
418167884f6c2e1d3a4b5c6d7e8f90a1b2c3d4e5\trefs/heads/quarantine/gh/ccde033c8f4c-04fcb5a0a197/attempt-2
";

        assert_eq!(
            quarantine_heads(listing),
            [
                "quarantine/gh/8a4e697a770d-418167884f6c/attempt-1",
                "quarantine/gh/ccde033c8f4c-04fcb5a0a197/attempt-2"
            ]
        );
    }

    #[test]
    fn a_listing_line_that_names_no_branch_is_skipped() {
        assert_eq!(quarantine_heads("\n"), [] as [String; 0]);
    }

    #[test]
    fn workspace_reads_members_and_dependencies_from_git_without_worktree() {
        let (state, repo, ..) = repository();
        let work = state.path().join("work");
        fs::write(
            work.join("Cargo.toml"),
            r#"
[workspace]
resolver = "2"
members = ["crates/*", "tests/crates/oracle"]
exclude = ["crates/ignored"]

[workspace.dependencies]
net_alias = { package = "kithara-net", path = "crates/kithara-net" }
"#,
        )
        .unwrap();
        fs::create_dir_all(work.join("crates/kithara-net")).unwrap();
        fs::write(
            work.join("crates/kithara-net/Cargo.toml"),
            "[package]\nname = \"kithara-net\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        fs::create_dir_all(work.join("crates/ignored")).unwrap();
        fs::write(
            work.join("crates/ignored/Cargo.toml"),
            "[package]\nname = \"ignored\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        fs::create_dir_all(work.join("tests/crates/oracle")).unwrap();
        fs::write(
            work.join("tests/crates/oracle/Cargo.toml"),
            r#"
[package]
name = "kithara-oracle"
version = "0.1.0"

[dependencies]
net_alias = { workspace = true }
renamed = { package = "custom-dep", version = "1" }

[target.'cfg(unix)'.dev-dependencies]
nix = "0.29"
"#,
        )
        .unwrap();
        fs::write(
            work.join(".config/xtask.toml"),
            r#"
[ext.ci]
pins = ".config/ci-pins.toml"

[ext.ci.planning.bindings]
".gitlab/ci/linux.yml::linux:lint" = ["linux-lint"]

[ext.ci.lanes.linux-lint]
cache_group = "linux"
label = "Linux lint"
os = "linux"
program = "just"
role = "gate"
timeout_minutes = 30
steps = [{ args = ["lint", "fast"], label = "lint" }]
"#,
        )
        .unwrap();
        let commit = commit_review(&repo, &work);

        let workspace = repo.workspace(&commit).unwrap();

        assert!(
            !repo.root.join("metadata-worktree").exists(),
            "reading workspace metadata directly from git must not create a worktree"
        );
        assert_eq!(
            workspace.members,
            vec![
                Member {
                    name: "kithara-net".to_owned(),
                    dir: "crates/kithara-net".to_owned(),
                    dependencies: Vec::new(),
                },
                Member {
                    name: "kithara-oracle".to_owned(),
                    dir: "tests/crates/oracle".to_owned(),
                    dependencies: vec![
                        "custom-dep".to_owned(),
                        "kithara-net".to_owned(),
                        "nix".to_owned(),
                    ],
                },
            ]
        );
        assert_eq!(
            workspace.jobs.get("linux:lint"),
            Some(&vec!["linux-lint".to_owned()])
        );
        assert!(workspace.lanes.contains_key("linux-lint"));
    }

    #[test]
    fn workspace_reads_both_trees_when_a_pull_request_adds_a_workspace_member() {
        let (state, repo, ..) = repository();
        let work = state.path().join("work");
        let xtask_config = r#"
[ext.ci]
pins = ".config/ci-pins.toml"
"#;
        fs::write(work.join(".config/xtask.toml"), xtask_config).unwrap();
        fs::write(
            work.join("Cargo.toml"),
            "[workspace]\nmembers = [\"crates/a\", \"crates/b\"]\n",
        )
        .unwrap();
        for crate_name in ["a", "b"] {
            let dir = work.join("crates").join(crate_name);
            fs::create_dir_all(dir.join("src")).unwrap();
            fs::write(
                dir.join("Cargo.toml"),
                format!("[package]\nname = \"kithara-{crate_name}\"\nversion = \"0.1.0\"\n"),
            )
            .unwrap();
            fs::write(dir.join("src/lib.rs"), "").unwrap();
        }
        let old_main = commit_review(&repo, &work);

        git(
            &work,
            &["checkout", "--quiet", "-b", "pr-new-member", &old_main],
        );
        fs::write(
            work.join("Cargo.toml"),
            "[workspace]\nmembers = [\"crates/a\", \"crates/b\", \"tests/crates/sync-oracle\"]\n",
        )
        .unwrap();
        fs::create_dir_all(work.join("tests/crates/sync-oracle/src")).unwrap();
        fs::write(
            work.join("tests/crates/sync-oracle/Cargo.toml"),
            "[package]\nname = \"kithara-sync-oracle\"\nversion = \"0.1.0\"\n\n[dependencies]\nkithara-a = { path = \"../../../crates/a\" }\n",
        )
        .unwrap();
        fs::write(work.join("tests/crates/sync-oracle/src/lib.rs"), "").unwrap();
        let pr_head = commit_review(&repo, &work);

        git(&work, &["checkout", "--quiet", &old_main]);
        fs::write(work.join("crates/b/src/lib.rs"), "// main moved\n").unwrap();
        let new_main = commit_review(&repo, &work);

        let main_ws = repo.workspace(&new_main).unwrap();
        let pr_ws = repo.workspace(&pr_head).unwrap();
        assert_eq!(main_ws.members.len(), 2);
        assert_eq!(pr_ws.members.len(), 3);
        assert!(
            pr_ws
                .members
                .iter()
                .any(|member| member.name == "kithara-sync-oracle")
        );
        let moved = repo.moved_paths(&old_main, &new_main).unwrap();
        let pr_paths = repo.pull_paths(&old_main, &pr_head).unwrap();
        assert!(crate::ci::bridge::intersection::reaches(
            &moved,
            &pr_paths,
            &main_ws.members
        ));
    }
}
