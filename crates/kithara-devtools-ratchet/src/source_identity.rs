//! Canonical source-identity capture and closing drift verification.

use std::{
    collections::{BTreeMap, BTreeSet},
    env, fs,
    io::ErrorKind,
    path::{Component, Path, PathBuf},
    process::Command,
};

use anyhow::{Context as _, Result, bail};
use kithara_devtools_context::{Ctx, common::scope::Scope};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::walker::{relative_to, workspace_rs_files_scoped};

mod consts {
    pub(super) const DIGEST_PREFIX_HEX: usize = 16;
    pub(super) const GIT_DIRTY_DOMAIN: &[u8] = b"kithara-source-identity-git-dirty-v1\0";
    pub(super) const SHORT_HEAD_HEX: usize = 12;
    pub(super) const UNVERSIONED_DOMAIN: &[u8] = b"kithara-source-identity-unversioned-v1\0";
}

/// Workspace version-control provenance backing a [`SourceStamp`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SourceProvenance {
    GitClean,
    GitDirty,
    Unversioned,
}

/// Immutable source identity captured before an analysis run starts.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, fieldwork::Fieldwork)]
#[fieldwork(get)]
pub struct SourceStamp {
    #[field(get, copy)]
    provenance: SourceProvenance,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    git_head: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    content_digest: Option<String>,
    directory: String,
}

impl SourceStamp {
    fn git_clean(git_head: String) -> Self {
        let short = &git_head[..git_head.len().min(consts::SHORT_HEAD_HEX)];
        Self {
            provenance: SourceProvenance::GitClean,
            directory: short.to_owned(),
            git_head: Some(git_head),
            content_digest: None,
        }
    }

    fn git_dirty(git_head: String, content_digest: String) -> Self {
        let short = &git_head[..git_head.len().min(consts::SHORT_HEAD_HEX)];
        let digest_prefix = &content_digest[..content_digest.len().min(consts::DIGEST_PREFIX_HEX)];
        Self {
            provenance: SourceProvenance::GitDirty,
            directory: format!("{short}-dirty-{digest_prefix}"),
            git_head: Some(git_head),
            content_digest: Some(content_digest),
        }
    }

    /// Returns whether this stamp represents a clean Git working tree.
    #[must_use]
    pub fn is_clean_git(&self) -> bool {
        self.provenance == SourceProvenance::GitClean
    }

    /// Returns whether two stamps describe the exact same source state.
    #[must_use]
    pub fn matches_source(&self, other: &Self) -> bool {
        self == other
    }

    fn unversioned(content_digest: String) -> Self {
        let digest_prefix = &content_digest[..content_digest.len().min(consts::DIGEST_PREFIX_HEX)];
        Self {
            provenance: SourceProvenance::Unversioned,
            git_head: None,
            directory: format!("unversioned-{digest_prefix}"),
            content_digest: Some(content_digest),
        }
    }
}

/// Source identity mismatch observed between run start and closing verification.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, fieldwork::Fieldwork)]
#[fieldwork(get)]
pub struct SourceDrift {
    before: SourceStamp,
    after: SourceStamp,
}

/// Outcome of re-capturing source identity when closing an analysis run.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum ClosingCheck {
    Unchanged(SourceStamp),
    Drifted(SourceDrift),
}

/// Parameters controlling source-identity capture.
#[derive(Clone, Debug)]
pub struct CaptureRequest<'a> {
    root: &'a Path,
    scope: &'a Scope,
    exclude_outputs: &'a [String],
}

impl<'a> CaptureRequest<'a> {
    /// Builds a capture request for `root`, `scope`, and output paths to ignore.
    #[must_use]
    pub fn new(root: &'a Path, scope: &'a Scope, exclude_outputs: &'a [String]) -> Self {
        Self {
            root,
            scope,
            exclude_outputs,
        }
    }
}

struct GitWorktree {
    toplevel: PathBuf,
}

/// Collects normalized workspace-relative outputs excluded from source hashing.
#[must_use]
pub fn default_excluded_outputs(ctx: &Ctx) -> Vec<String> {
    let mut raw = vec![
        "target".to_owned(),
        ctx.config.health.logs_dir.clone(),
        ctx.config.health.report_path.clone(),
    ];
    for stage in &ctx.config.quality.assessment.deep_stages {
        for artifact in &stage.expected_artifacts {
            if !artifact.contains('{') {
                raw.push(artifact.clone());
            }
        }
    }
    normalize_excluded_outputs(&ctx.root, &raw)
}

/// Captures the current source identity for `request`.
///
/// # Errors
///
/// Returns an error if `request.root` is unreadable, a Git inspection fails
/// (other than a non-Git directory), or a source file cannot be read.
pub fn capture(request: &CaptureRequest<'_>) -> Result<SourceStamp> {
    if !request.root.is_dir() {
        bail!(
            "source identity root is not a directory: {}",
            request.root.display()
        );
    }
    let excluded = normalize_excluded_outputs(request.root, request.exclude_outputs);
    probe_git_worktree(request.root)?.map_or_else(
        || capture_unversioned(request.root, request.scope, &excluded),
        |worktree| capture_git(request.root, &worktree, &excluded),
    )
}

/// Re-captures source identity at closing and checks for drift since `before`.
///
/// # Errors
///
/// Returns an error if capturing the closing source identity fails.
pub fn verify_closing(request: &CaptureRequest<'_>, before: &SourceStamp) -> Result<ClosingCheck> {
    let after = capture(request)?;
    if after.matches_source(before) {
        Ok(ClosingCheck::Unchanged(after))
    } else {
        Ok(ClosingCheck::Drifted(SourceDrift {
            before: before.clone(),
            after,
        }))
    }
}

fn capture_git(root: &Path, worktree: &GitWorktree, excluded: &[String]) -> Result<SourceStamp> {
    let head = git_head_sha(root)?;
    let pathspecs = build_git_pathspecs(excluded);
    let status = run_git_bytes(
        root,
        &[
            "status",
            "--porcelain=v1",
            "-z",
            "--untracked-files=all",
            "--",
        ],
        &pathspecs,
    )
    .context("inspect git status")?;
    let cached_diff = run_git_bytes(
        root,
        &[
            "diff",
            "--binary",
            "--no-ext-diff",
            "--no-textconv",
            "--no-color",
            "--cached",
            "HEAD",
            "--",
        ],
        &pathspecs,
    )
    .context("inspect staged git diff")?;
    let worktree_diff = run_git_bytes(
        root,
        &[
            "diff",
            "--binary",
            "--no-ext-diff",
            "--no-textconv",
            "--no-color",
            "--",
        ],
        &pathspecs,
    )
    .context("inspect worktree git diff")?;

    if status.is_empty() && cached_diff.is_empty() && worktree_diff.is_empty() {
        return Ok(SourceStamp::git_clean(head));
    }

    let untracked = collect_untracked_paths(&status)?;
    let digest = hash_dirty_state(
        &worktree.toplevel,
        &status,
        &cached_diff,
        &worktree_diff,
        &untracked,
    )?;
    Ok(SourceStamp::git_dirty(head, digest))
}

fn capture_unversioned(root: &Path, scope: &Scope, excluded: &[String]) -> Result<SourceStamp> {
    let files = collect_unversioned_files(root, scope, excluded)?;
    let mut ordered: BTreeMap<String, PathBuf> = BTreeMap::new();
    for abs_path in files {
        let rel = normalize_rel_path(relative_to(root, &abs_path));
        if rel.is_empty() || excluded.iter().any(|excl| is_excluded_path(&rel, excl)) {
            continue;
        }
        ordered.insert(rel, abs_path);
    }

    let mut hasher = Sha256::new();
    hasher.update(consts::UNVERSIONED_DOMAIN);
    for (rel, abs_path) in ordered {
        let bytes = fs::read(&abs_path)
            .with_context(|| format!("read unversioned source file {}", abs_path.display()))?;
        hash_framed(&mut hasher, rel.as_bytes());
        hash_framed(&mut hasher, &bytes);
    }
    Ok(SourceStamp::unversioned(hex::encode(hasher.finalize())))
}

fn collect_unversioned_files(
    root: &Path,
    scope: &Scope,
    excluded: &[String],
) -> Result<Vec<PathBuf>> {
    if !scope.is_empty() {
        return workspace_rs_files_scoped(root, scope)
            .with_context(|| format!("walk unversioned sources under {}", root.display()));
    }
    let mut roots = Vec::new();
    for entry in fs::read_dir(root)
        .with_context(|| format!("read unversioned root directory {}", root.display()))?
    {
        let entry = entry?;
        let name = entry.file_name();
        let rel = name.to_string_lossy();
        if rel == ".git" || excluded.iter().any(|excl| is_excluded_path(&rel, excl)) {
            continue;
        }
        roots.push(PathBuf::from(name));
    }
    if roots.is_empty() {
        return Ok(Vec::new());
    }
    let expanded = Scope::new(Vec::new(), roots);
    workspace_rs_files_scoped(root, &expanded)
        .with_context(|| format!("walk unversioned sources under {}", root.display()))
}

fn git_metadata_present(root: &Path) -> Result<bool> {
    if env::var_os("GIT_DIR").is_some() {
        return Ok(true);
    }
    let root = root
        .canonicalize()
        .context("resolve source identity root")?;
    for directory in root.ancestors() {
        let marker = directory.join(".git");
        match fs::symlink_metadata(&marker) {
            Ok(_) => return Ok(true),
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => {
                return Err(error).with_context(|| format!("inspect {}", marker.display()));
            }
        }
        if directory.join("HEAD").try_exists()? && directory.join("objects").try_exists()? {
            return Ok(true);
        }
    }
    Ok(false)
}

fn probe_git_worktree(root: &Path) -> Result<Option<GitWorktree>> {
    if !git_metadata_present(root)? {
        return Ok(None);
    }
    let output = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["rev-parse", "--is-inside-work-tree"])
        .output()
        .with_context(|| format!("invoke git in {}", root.display()))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!(
            "git rev-parse --is-inside-work-tree failed in {}: {}",
            root.display(),
            stderr.trim()
        );
    }

    let flag = String::from_utf8(output.stdout).context("decode git work-tree check output")?;
    if flag.trim() != "true" {
        bail!(
            "root is inside git metadata without a work tree: {}",
            root.display()
        );
    }

    let toplevel_bytes = run_git_bytes(root, &["rev-parse", "--show-toplevel"], &[])
        .context("resolve git worktree toplevel")?;
    let toplevel_str =
        String::from_utf8(toplevel_bytes).context("decode git toplevel path as UTF-8")?;
    Ok(Some(GitWorktree {
        toplevel: PathBuf::from(toplevel_str.trim()),
    }))
}

fn git_head_sha(root: &Path) -> Result<String> {
    let bytes = run_git_bytes(root, &["rev-parse", "--verify", "HEAD"], &[])
        .context("resolve git HEAD commit")?;
    let head = String::from_utf8(bytes)
        .context("decode git HEAD commit as UTF-8")?
        .trim()
        .to_owned();
    if head.is_empty() || !head.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        bail!("unexpected git HEAD revision: {head:?}");
    }
    Ok(head)
}

fn run_git_bytes(root: &Path, base_args: &[&str], extra_args: &[String]) -> Result<Vec<u8>> {
    let output = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(base_args)
        .args(extra_args)
        .output()
        .with_context(|| format!("run git {:?} in {}", base_args, root.display()))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!(
            "git {:?} failed in {}: {}",
            base_args,
            root.display(),
            stderr.trim()
        );
    }
    Ok(output.stdout)
}

fn build_git_pathspecs(excluded: &[String]) -> Vec<String> {
    let mut specs = Vec::with_capacity(excluded.len() + 1);
    specs.push(".".to_owned());
    for entry in excluded {
        specs.push(format!(":(literal,exclude){entry}"));
    }
    specs
}

fn collect_untracked_paths(status_bytes: &[u8]) -> Result<Vec<String>> {
    let mut untracked = Vec::new();
    let mut tokens = status_bytes.split(|&byte| byte == 0);
    while let Some(entry) = tokens.next() {
        if entry.is_empty() {
            continue;
        }
        if entry.len() < 4 || entry[2] != b' ' {
            bail!(
                "malformed git status entry: {:?}",
                String::from_utf8_lossy(entry)
            );
        }
        let x = entry[0];
        let y = entry[1];
        if matches!(x, b'R' | b'C') || matches!(y, b'R' | b'C') {
            let _ = tokens.next();
        }
        if x == b'?' && y == b'?' {
            let rel =
                std::str::from_utf8(&entry[3..]).context("decode untracked git path as UTF-8")?;
            if !rel.ends_with('/') {
                untracked.push(rel.to_owned());
            }
        }
    }
    untracked.sort();
    Ok(untracked)
}

fn hash_dirty_state(
    toplevel: &Path,
    status: &[u8],
    cached_diff: &[u8],
    worktree_diff: &[u8],
    untracked: &[String],
) -> Result<String> {
    let mut hasher = Sha256::new();
    hasher.update(consts::GIT_DIRTY_DOMAIN);
    hash_framed(&mut hasher, status);
    hash_framed(&mut hasher, cached_diff);
    hash_framed(&mut hasher, worktree_diff);
    for rel in untracked {
        let abs = toplevel.join(rel);
        let bytes =
            fs::read(&abs).with_context(|| format!("read untracked git file {}", abs.display()))?;
        hash_framed(&mut hasher, rel.as_bytes());
        hash_framed(&mut hasher, &bytes);
    }
    Ok(hex::encode(hasher.finalize()))
}

fn hash_framed(hasher: &mut Sha256, bytes: &[u8]) {
    hasher.update((bytes.len() as u64).to_le_bytes());
    hasher.update(bytes);
}

fn normalize_excluded_outputs(root: &Path, raw: &[String]) -> Vec<String> {
    let mut normalized = BTreeSet::new();
    for entry in raw {
        if let Some(rel) = normalize_excluded_entry(root, entry) {
            normalized.insert(rel);
        }
    }
    let mut pruned: Vec<String> = Vec::with_capacity(normalized.len());
    for entry in normalized {
        if !pruned
            .iter()
            .any(|existing| is_excluded_path(&entry, existing))
        {
            pruned.push(entry);
        }
    }
    pruned
}

fn normalize_excluded_entry(root: &Path, raw: &str) -> Option<String> {
    let candidate = Path::new(raw);
    let rel_buf = if candidate.is_absolute() {
        candidate.strip_prefix(root).ok()?.to_path_buf()
    } else {
        candidate.to_path_buf()
    };
    let clean = normalize_rel_path(&rel_buf);
    (!clean.is_empty()).then_some(clean)
}

fn normalize_rel_path(path: &Path) -> String {
    let mut segments: Vec<String> = Vec::new();
    for component in path.components() {
        match component {
            Component::CurDir | Component::RootDir | Component::Prefix(_) => {}
            Component::ParentDir => {
                if !push_segment(&mut segments, "..") {
                    return String::new();
                }
            }
            Component::Normal(part) => {
                let text = part.to_string_lossy().replace('\\', "/");
                for sub in text.split('/') {
                    if !push_segment(&mut segments, sub) {
                        return String::new();
                    }
                }
            }
        }
    }
    segments.join("/")
}

fn push_segment(segments: &mut Vec<String>, sub: &str) -> bool {
    match sub {
        "" | "." => true,
        ".." => segments.pop().is_some(),
        _ => {
            segments.push(sub.to_owned());
            true
        }
    }
}

fn is_excluded_path(rel: &str, excluded: &str) -> bool {
    rel == excluded
        || (rel.len() > excluded.len()
            && rel.starts_with(excluded)
            && rel.as_bytes()[excluded.len()] == b'/')
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use std::os::unix::fs::{PermissionsExt, symlink};

    use kithara_devtools_context::common::project::{ProjectConfig, QualityAssessmentStageConfig};
    use tempfile::{TempDir, tempdir};

    use super::*;

    fn git(root: &Path, args: &[&str]) -> String {
        let output = Command::new("git")
            .arg("-C")
            .arg(root)
            .args(args)
            .output()
            .expect("run git in test");
        assert!(
            output.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).expect("utf8 git stdout")
    }

    fn init_git_repo() -> (TempDir, String) {
        let temp = tempdir().expect("tempdir");
        let root = temp.path();
        fs::create_dir_all(root.join("src")).expect("create src");
        fs::write(root.join(".gitignore"), "/target/\n").expect("write gitignore");
        fs::write(root.join("src/lib.rs"), "pub fn value() -> u32 { 1 }\n").expect("write lib");
        git(root, &["init", "-q"]);
        git(root, &["config", "user.email", "test@example.com"]);
        git(root, &["config", "user.name", "Tester"]);
        git(root, &["add", ".gitignore", "src/lib.rs"]);
        git(root, &["commit", "-q", "-m", "initial"]);
        let head = git(root, &["rev-parse", "--verify", "HEAD"])
            .trim()
            .to_owned();
        (temp, head)
    }

    #[test]
    fn clean_git_captures_full_head_and_short_directory() {
        let (temp, head) = init_git_repo();
        let scope = Scope::default();
        let excluded = ["target".to_owned()];
        let req = CaptureRequest::new(temp.path(), &scope, &excluded);
        let stamp = capture(&req).expect("capture clean git");

        assert_eq!(stamp.provenance(), SourceProvenance::GitClean);
        assert_eq!(stamp.git_head(), Some(head.as_str()));
        assert_eq!(stamp.content_digest(), None);
        assert_eq!(stamp.directory(), &head[..12]);
        assert!(stamp.is_clean_git());
    }

    #[test]
    fn dirty_git_distinguishes_same_head_edits_and_staged_states() {
        let (temp, head) = init_git_repo();
        let root = temp.path();
        let scope = Scope::default();
        let excluded = vec!["target".to_owned(), "artifacts/report.md".to_owned()];
        let req = CaptureRequest::new(root, &scope, &excluded);

        fs::write(root.join("src/lib.rs"), "pub fn value() -> u32 { 2 }\n").expect("edit worktree");
        let worktree_one = capture(&req).expect("capture first edit");
        assert_eq!(worktree_one.provenance(), SourceProvenance::GitDirty);
        assert_eq!(worktree_one.git_head(), Some(head.as_str()));
        assert!(worktree_one.content_digest().is_some());
        assert!(
            worktree_one
                .directory()
                .starts_with(&format!("{}-dirty-", &head[..12]))
        );
        assert!(!worktree_one.is_clean_git());

        let worktree_one_repeat = capture(&req).expect("repeat capture");
        assert_eq!(worktree_one, worktree_one_repeat);

        // Staged change reverted in worktree must remain distinct from clean HEAD.
        git(root, &["add", "src/lib.rs"]);
        fs::write(root.join("src/lib.rs"), "pub fn value() -> u32 { 1 }\n").expect("revert wt");
        let staged_only = capture(&req).expect("capture staged change");
        assert_eq!(staged_only.provenance(), SourceProvenance::GitDirty);
        assert_ne!(staged_only, worktree_one);

        // Excluded generated outputs must not change the dirty digest.
        fs::create_dir_all(root.join("target/generated")).expect("create target");
        fs::create_dir_all(root.join("artifacts")).expect("create artifacts");
        fs::write(root.join("target/generated/out.json"), "{}").expect("write target");
        fs::write(root.join("artifacts/report.md"), "report").expect("write report");
        let with_excluded_outputs = capture(&req).expect("capture with outputs");
        assert_eq!(with_excluded_outputs, staged_only);

        // Untracked nested file, file deletion, and mode change all alter the digest.
        fs::create_dir_all(root.join("src/extra")).expect("create extra");
        fs::write(root.join("src/extra/new.rs"), "pub fn extra() {}\n").expect("write untracked");
        let with_untracked = capture(&req).expect("capture untracked");
        assert_ne!(with_untracked, staged_only);

        fs::write(root.join("src/extra/new.rs"), "pub fn extra_v2() {}\n")
            .expect("rewrite untracked");
        let with_edited_untracked = capture(&req).expect("capture edited untracked");
        assert_ne!(with_edited_untracked, with_untracked);

        #[cfg(unix)]
        let prev_digest_source = {
            let mut perms = fs::metadata(root.join("src/lib.rs"))
                .expect("metadata")
                .permissions();
            perms.set_mode(0o755);
            fs::set_permissions(root.join("src/lib.rs"), perms).expect("chmod lib");
            let with_mode_change = capture(&req).expect("capture mode change");
            assert_ne!(with_mode_change, with_edited_untracked);
            with_mode_change
        };
        #[cfg(not(unix))]
        let prev_digest_source = with_edited_untracked;

        git(root, &["reset", "-q", "HEAD", "--", "src/lib.rs"]);
        fs::remove_file(root.join("src/lib.rs")).expect("delete tracked file");
        let with_deleted = capture(&req).expect("capture deleted");
        assert_ne!(with_deleted, prev_digest_source);
    }

    #[test]
    fn unversioned_workspace_uses_scoped_rs_files_and_exclusions() {
        let temp = tempdir().expect("tempdir");
        let root = temp.path();
        fs::create_dir_all(root.join("crates/alpha/src")).expect("alpha");
        fs::create_dir_all(root.join("crates/beta/src")).expect("beta");
        fs::create_dir_all(root.join("target/tmp")).expect("target");
        fs::write(root.join("crates/alpha/src/lib.rs"), "pub fn a() {}\n").expect("write alpha");
        fs::write(root.join("crates/beta/src/lib.rs"), "pub fn b() {}\n").expect("write beta");
        fs::write(root.join("target/tmp/gen.rs"), "pub fn g() {}\n").expect("write target");

        let scope = Scope::default();
        let excluded = vec!["target".to_owned(), "artifacts/generated.rs".to_owned()];
        let full_req = CaptureRequest::new(root, &scope, &excluded);
        let initial = capture(&full_req).expect("capture unversioned");
        assert_eq!(initial.provenance(), SourceProvenance::Unversioned);
        assert_eq!(initial.git_head(), None);
        assert!(initial.content_digest().is_some());
        assert!(initial.directory().starts_with("unversioned-"));
        assert!(!initial.is_clean_git());

        // Excluded output path outside target does not alter unversioned digest.
        fs::create_dir_all(root.join("artifacts")).expect("artifacts");
        fs::write(root.join("artifacts/generated.rs"), "pub fn gen() {}\n").expect("write gen");
        assert_eq!(capture(&full_req).expect("capture excluded"), initial);

        // Editing scoped beta alters full scope, not alpha-only path scope.
        let alpha_scope = Scope::new(Vec::new(), vec!["crates/alpha/src".into()]);
        let alpha_req = CaptureRequest::new(root, &alpha_scope, &excluded);
        let alpha_before = capture(&alpha_req).expect("capture alpha");

        fs::write(
            root.join("crates/beta/src/lib.rs"),
            "pub fn b() { let _ = 1; }\n",
        )
        .expect("edit beta");
        let alpha_after = capture(&alpha_req).expect("capture alpha after beta edit");
        let full_after = capture(&full_req).expect("capture full after beta edit");
        assert_eq!(alpha_after, alpha_before);
        assert_ne!(full_after, initial);
    }

    #[test]
    fn malformed_git_metadata_never_becomes_unversioned() {
        let (temp, _) = init_git_repo();
        fs::write(temp.path().join(".git/HEAD"), "invalid HEAD\n").expect("corrupt HEAD");
        let scope = Scope::default();
        let request = CaptureRequest::new(temp.path(), &scope, &[]);

        assert!(capture(&request).is_err());
    }

    #[test]
    fn broken_git_and_unreadable_inputs_fail_explicitly() {
        let scope = Scope::default();
        let missing = tempdir().expect("tempdir").path().join("missing-root");
        assert!(capture(&CaptureRequest::new(&missing, &scope, &[])).is_err());

        let bare = tempdir().expect("bare repository");
        git(bare.path(), &["init", "--bare", "-q"]);
        assert!(capture(&CaptureRequest::new(bare.path(), &scope, &[])).is_err());

        let (temp, _) = init_git_repo();
        let root = temp.path();
        let req = CaptureRequest::new(root, &scope, &[]);

        // Untracked broken symlink fails raw untracked file read.
        #[cfg(unix)]
        {
            symlink("does-not-exist", root.join("broken_untracked.rs")).expect("symlink");
            assert!(capture(&req).is_err());
            fs::remove_file(root.join("broken_untracked.rs")).expect("remove broken link");
        }

        // Corrupted .git/index fails instead of reporting clean state.
        let index_backup = fs::read(root.join(".git/index")).expect("read index");
        fs::write(root.join(".git/index"), b"not-a-valid-git-index").expect("corrupt index");
        assert!(capture(&req).is_err());
        fs::write(root.join(".git/index"), index_backup).expect("restore index");

        // Corrupted HEAD fails instead of downgrading to clean or unversioned.
        fs::write(root.join(".git/HEAD"), "ref: refs/heads/missing\n").expect("corrupt HEAD");
        assert!(capture(&req).is_err());

        // Unreadable regular .rs file in an unversioned workspace fails explicitly.
        #[cfg(unix)]
        {
            let unversioned = tempdir().expect("unversioned");
            let file = unversioned.path().join("unreadable.rs");
            fs::write(&file, "pub fn hidden() {}\n").expect("write unreadable");
            let mut perms = fs::metadata(&file).expect("metadata").permissions();
            perms.set_mode(0o000);
            fs::set_permissions(&file, perms).expect("chmod 000");
            if fs::read(&file).is_err() {
                let unv_req = CaptureRequest::new(unversioned.path(), &scope, &[]);
                assert!(capture(&unv_req).is_err());
            }
            let mut restore = fs::metadata(&file).expect("metadata").permissions();
            restore.set_mode(0o644);
            fs::set_permissions(&file, restore).expect("restore perms");
        }
    }

    #[test]
    fn closing_check_allows_excluded_outputs_and_reports_drift() {
        let (temp, _) = init_git_repo();
        let root = temp.path();
        let scope = Scope::default();
        let excluded = vec!["target".to_owned(), "artifacts/health.md".to_owned()];
        let req = CaptureRequest::new(root, &scope, &excluded);

        let before = capture(&req).expect("starting stamp");
        fs::create_dir_all(root.join("target/similarity")).expect("target");
        fs::create_dir_all(root.join("artifacts")).expect("artifacts");
        fs::write(root.join("target/similarity/manifest.json"), "{}").expect("manifest");
        fs::write(root.join("artifacts/health.md"), "ok").expect("health");

        assert_eq!(
            verify_closing(&req, &before).expect("verify unchanged"),
            ClosingCheck::Unchanged(before.clone())
        );

        fs::write(root.join("src/lib.rs"), "pub fn value() -> u32 { 9 }\n").expect("drift edit");
        let drifted = verify_closing(&req, &before).expect("verify drift");
        match drifted {
            ClosingCheck::Drifted(drift) => {
                assert_eq!(drift.before(), &before);
                assert_ne!(drift.after(), &before);
                assert_eq!(drift.after().provenance(), SourceProvenance::GitDirty);
            }
            ClosingCheck::Unchanged(_) => panic!("expected source drift"),
        }
    }

    #[test]
    fn default_excluded_outputs_ignores_templated_and_keeps_literal_artifacts() {
        let temp = tempdir().expect("tempdir");
        let mut config = ProjectConfig::default();
        config.health.report_path = "./reports/health.md".to_owned();
        config.quality.assessment.deep_stages = vec![QualityAssessmentStageConfig {
            name: "literal".to_owned(),
            expected_artifacts: vec![
                "artifacts/manual.json".to_owned(),
                "target/quality-lab/{revision}/manual-summary.json".to_owned(),
                "reports/{revision}/out.json".to_owned(),
            ],
            ..Default::default()
        }];
        let ctx = Ctx::new(temp.path().to_path_buf(), config);

        let excluded = default_excluded_outputs(&ctx);
        assert_eq!(
            excluded,
            vec![
                "artifacts/manual.json".to_owned(),
                "reports/health.md".to_owned(),
                "target".to_owned(),
            ]
        );
    }

    #[test]
    fn unversioned_empty_scope_walks_all_roots_regardless_of_default_roots() {
        let temp = tempdir().expect("tempdir");
        let root = temp.path();
        fs::create_dir_all(root.join("crates/alpha/src")).expect("alpha");
        fs::create_dir_all(root.join("xtask/src")).expect("xtask");
        fs::create_dir_all(root.join(".config")).expect("config dir");
        fs::write(root.join("crates/alpha/src/lib.rs"), "pub fn a() {}\n").expect("alpha src");
        fs::write(root.join("xtask/src/main.rs"), "fn main() {}\n").expect("xtask src");
        fs::write(
            root.join(".config/xtask.toml"),
            "[workspace-scan]\ndefault_roots = [\"crates\"]\nexclude = [\"crates/alpha/excluded/**\"]\n",
        )
        .expect("write config");

        let scope = Scope::default();
        let excluded = vec!["target".to_owned(), "artifacts/generated.rs".to_owned()];
        let req = CaptureRequest::new(root, &scope, &excluded);
        let before = capture(&req).expect("capture unversioned");

        fs::write(root.join("xtask/src/main.rs"), "fn main() { let _ = 1; }\n")
            .expect("edit xtask");
        let after_xtask = capture(&req).expect("capture after xtask edit");
        assert_ne!(
            after_xtask, before,
            "sources outside default_roots must alter the stamp"
        );

        fs::create_dir_all(root.join("crates/alpha/excluded")).expect("excluded dir");
        fs::write(
            root.join("crates/alpha/excluded/gen.rs"),
            "pub fn gen() {}\n",
        )
        .expect("excluded src");
        fs::create_dir_all(root.join("artifacts")).expect("artifacts");
        fs::write(root.join("artifacts/generated.rs"), "pub fn gen() {}\n").expect("artifact");
        let after_excluded = capture(&req).expect("capture after excluded edits");
        assert_eq!(
            after_excluded, after_xtask,
            "excluded paths must not alter the stamp"
        );
    }

    #[test]
    fn git_diff_ignores_external_textconv_and_color_configuration() {
        let (temp, _) = init_git_repo();
        let root = temp.path();
        fs::write(root.join("data.bin"), b"\x00\x01\x02\xff").expect("write bin");
        fs::write(root.join(".gitattributes"), "data.bin diff=binconv\n").expect("attrs");
        git(root, &["add", "data.bin", ".gitattributes"]);
        git(root, &["commit", "-q", "-m", "add binary blob"]);

        fs::write(root.join("src/lib.rs"), "pub fn value() -> u32 { 2 }\n").expect("stage edit");
        git(root, &["add", "src/lib.rs"]);
        fs::write(root.join("src/lib.rs"), "pub fn value() -> u32 { 3 }\n").expect("unstaged edit");
        fs::write(root.join("data.bin"), b"\x00\x01\x03\xfe").expect("edit bin");

        let scope = Scope::default();
        let excluded = vec!["target".to_owned()];
        let req = CaptureRequest::new(root, &scope, &excluded);
        let control = capture(&req).expect("control capture");
        assert_eq!(control.provenance(), SourceProvenance::GitDirty);

        git(root, &["config", "color.diff", "always"]);
        git(
            root,
            &["config", "diff.external", "kithara-no-such-diff-command"],
        );
        git(
            root,
            &[
                "config",
                "diff.binconv.textconv",
                "kithara-no-such-textconv",
            ],
        );

        let configured = capture(&req).expect("configured capture");
        assert_eq!(
            configured, control,
            "git config must not alter captured diff bytes"
        );
    }

    #[test]
    fn health_logs_dir_is_excluded_and_does_not_self_drift() {
        let (temp, _) = init_git_repo();
        let root = temp.path();

        let mut config = ProjectConfig::default();
        config.health.logs_dir = "logs/health".to_owned();
        let ctx = Ctx::new(root.to_path_buf(), config);

        let excluded = default_excluded_outputs(&ctx);
        assert!(
            excluded.iter().any(|entry| entry == "logs/health"),
            "logs_dir must be a default exclusion: {excluded:?}"
        );

        let scope = Scope::default();
        let req = CaptureRequest::new(root, &scope, &excluded);
        let before = capture(&req).expect("capture before logs");
        assert_eq!(before.provenance(), SourceProvenance::GitClean);

        fs::create_dir_all(root.join("logs/health")).expect("logs");
        fs::write(root.join("logs/health/stage.log"), "stage output\n").expect("write log");

        let after = capture(&req).expect("capture after logs");
        assert_eq!(after, before, "health logs must not drift the source stamp");
    }

    #[test]
    fn normalize_rel_path_treats_embedded_parent_dirs_like_components() {
        assert_eq!(normalize_rel_path(Path::new("a/../b")), "b");
        assert_eq!(normalize_rel_path(Path::new("a\\..\\b")), "b");
        assert_eq!(normalize_rel_path(Path::new("a/..")), "");
        assert_eq!(normalize_rel_path(Path::new("a\\..")), "");
        assert_eq!(normalize_rel_path(Path::new("a/b/../../c")), "c");
        assert_eq!(normalize_rel_path(Path::new("a\\b\\..\\..\\c")), "c");
    }

    #[test]
    fn normalize_rel_path_rejects_escaping_parent_dirs() {
        assert_eq!(normalize_rel_path(Path::new("..")), "");
        assert_eq!(normalize_rel_path(Path::new("../x")), "");
        assert_eq!(normalize_rel_path(Path::new("..\\x")), "");
        assert_eq!(normalize_rel_path(Path::new("..\\..")), "");
        assert_eq!(normalize_rel_path(Path::new("a\\..\\..\\b")), "");
    }

    #[test]
    fn normalize_rel_path_collapses_curdir_and_empty_segments() {
        assert_eq!(normalize_rel_path(Path::new("a//b/./c")), "a/b/c");
        assert_eq!(normalize_rel_path(Path::new("a\\b")), "a/b");
        assert_eq!(normalize_rel_path(Path::new("./a")), "a");
        assert_eq!(normalize_rel_path(Path::new("")), "");
        assert_eq!(normalize_rel_path(Path::new(".")), "");
    }

    #[cfg(unix)]
    mod native {
        use std::os::unix::fs::PermissionsExt;

        use super::*;

        #[test]
        fn unreadable_subtrees_cannot_be_captured_or_verified() {
            let temp = tempdir().expect("tempdir");
            let blocked = temp.path().join("sources/nested");
            fs::create_dir_all(&blocked).expect("nested directory");
            fs::write(blocked.join("lib.rs"), "pub fn source() {}\n").expect("source");
            let scope = Scope::default();
            let request = CaptureRequest::new(temp.path(), &scope, &[]);
            let before = capture(&request).expect("readable source");
            let permissions = fs::metadata(&blocked)
                .expect("directory metadata")
                .permissions();
            fs::set_permissions(&blocked, fs::Permissions::from_mode(0o000))
                .expect("deny traversal");
            let denied = fs::read_dir(&blocked).is_err();
            let captured = capture(&request);
            let closing = verify_closing(&request, &before);
            fs::set_permissions(&blocked, permissions).expect("restore traversal");
            if denied {
                assert!(
                    captured.is_err(),
                    "inaccessible inputs must not yield a source stamp"
                );
                assert!(
                    closing.is_err(),
                    "inaccessible inputs must not yield a closing verdict"
                );
            } else {
                assert_eq!(captured.expect("privileged capture"), before);
                assert_eq!(
                    closing.expect("privileged verification"),
                    ClosingCheck::Unchanged(before)
                );
            }
        }
    }
}
