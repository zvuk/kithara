mod delegated;

use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File, OpenOptions},
    path::Path,
};

use anyhow::{Context, Result, bail};
use kithara_devtools::{
    io::remove_file_if_exists,
    lock::{FileLock, Wait},
};
use tracing::{info, warn};

use super::{
    api::{BoundDraftTests, Github, Gitlab, RecoveredScope, Run, recovered_scope_matches},
    checks::{self, GitlabTarget, PullTarget},
    command::{BridgeConfig, TrustedAuthors},
    git::{GitRepo, Judged},
    intersection::{self, Workspace},
    ledger::{DefaultBranchStatus, Latest, Ledger, LedgerEntry, Repeat},
    model::{
        Branches, Direction, PipelineObservation, PullRequest, Scope, VerificationState,
        direction_for, simple_repository, validate_sha,
    },
    placement::{Cancellation, Placement, StopReport},
};
use crate::ci::{log_rotation, run::PipelineKind};

pub(super) struct Bridge {
    config: BridgeConfig,
    github: Github,
    gitlab: Gitlab,
    repo: GitRepo,
}

/// One verification try: a pull-request head judged merged with a
/// default-branch commit, under the bridge configuration that names both
/// sides and links the pipeline.
struct VerificationAttempt<'a> {
    head_sha: &'a str,
    base_sha: &'a str,
    attempt: u64,
    scope: Scope,
    config: &'a BridgeConfig,
    /// A draft's run whose pull request turned ready: a pass leaves the
    /// full run of the same merge to follow, not a verdict.
    ready_follows: bool,
}

/// A verification an open pull request stands on: its head, the base it is
/// judged against and how much of the merge it checks. Every quarantine branch
/// that names none of these is left behind.
#[derive(Clone, Debug, Eq, PartialEq)]
struct LiveVerification {
    head_sha: String,
    base_sha: String,
    scope: Scope,
    attempt: u64,
}

impl LiveVerification {
    /// Whether `reference` is a branch of this verification, in any naming
    /// scheme the bridge has used, including the exact reserved try.
    fn names(&self, reference: &str) -> bool {
        reference.contains(abbreviate(&self.head_sha))
            && reference.contains(abbreviate(&self.base_sha))
            && reference.contains(&format!("/{}-", attempt_name(Scope::Draft)))
                == (self.scope == Scope::Draft)
            && reference.ends_with(&format!("/{}-{}", attempt_name(self.scope), self.attempt))
    }
}

/// Quarantine branches protected from sweeping on this tick.
#[derive(Clone, Debug, Eq, PartialEq)]
enum LiveRef {
    Exact(LiveVerification),
    Placement(String),
    /// Kept when trust resolution hit a JSON `404` on a GitLab variable so a
    /// temporary missing variable blocks new runs without cancelling live refs.
    PreservedHead(String),
}

impl LiveRef {
    fn placement(entry: LedgerEntry) -> Option<Self> {
        let run = entry.execution?;
        (!run.stopped()).then(|| Self::Placement(run.placement.reference(entry.attempt)))
    }

    fn names(&self, reference: &str) -> bool {
        match self {
            Self::Exact(verification) => verification.names(reference),
            Self::Placement(current) => current == reference,
            Self::PreservedHead(head_sha) => reference.contains(abbreviate(head_sha)),
        }
    }
}

struct JudgeInput<'a> {
    pull: &'a PullRequest,
    verified_base: Option<String>,
    base_sha: &'a str,
    trusted: &'a TrustedAuthors,
    owners: Option<&'a BTreeSet<u64>>,
    uncertain: bool,
}

impl JudgeInput<'_> {
    fn accepts_base(&self, scope: Scope, state: VerificationState) -> bool {
        scope != Scope::Full
            || state == VerificationState::Testing
            || self.verified_base.as_deref() == Some(self.base_sha)
    }

    fn owns(&self, number: u64) -> bool {
        !self.uncertain
            && self.pull.number == number
            && self
                .owners
                .is_some_and(|ids| ids.len() == 1 && ids.contains(&number))
    }
}

#[derive(Clone, Copy)]
struct StartAttempt<'a> {
    pull: &'a PullRequest,
    base_sha: &'a str,
    entry: &'a LedgerEntry,
    attempt: &'a VerificationAttempt<'a>,
}

#[derive(Clone, Copy)]
struct VerifyOptions<'a> {
    target_sha: &'a str,
    source_failed: bool,
}

trait PullBridge {
    type Source;

    fn config(&self) -> &BridgeConfig;
    fn open_pull_requests(&self) -> Result<Vec<PullRequest>>;
    fn resolve_trusted_authors(&self) -> Result<TrustedAuthors>;
    fn retire_placement(&self, placement: &Placement, preserve_default: bool) -> Result<()>;
    fn observe_source(&self, pull: &PullRequest) -> (bool, Self::Source);
    fn judge_placement(
        &self,
        ledger: &Ledger,
        input: &JudgeInput<'_>,
        entry: &LedgerEntry,
    ) -> Result<()>;
    fn report_review_size(&self, pull: &PullRequest, target_sha: &str) -> Result<()>;
    fn report_status(&self, sha: &str, state: &str, detail: &str, url: Option<&str>) -> Result<()>;

    fn report_pull_checks(
        &self,
        pull: &PullRequest,
        source: Self::Source,
        target: PullTarget<'_>,
    ) -> Result<()>;

    fn workspace(&self, commit: &str) -> Result<Workspace>;
    fn moved_paths(&self, from: &str, to: &str) -> Result<Vec<String>>;
    fn pull_paths(&self, base: &str, head: &str) -> Result<Vec<String>>;
    fn fetch_pull_head(&self, pull_number: u64, head_sha: &str) -> Result<()>;
    fn judged_commit(&self, base: &str, head: &str) -> Result<Judged>;
    fn merge_tree(&self, base: &str, head: &str) -> Result<Option<String>>;
    fn tree_of(&self, commit: &str) -> Result<String>;
    fn push_gitlab(&self, commit: &str, reference: &str) -> Result<()>;
    fn dispatch_ci(&self, repository: &str, branch: &str, expected_sha: &str) -> Result<()>;

    fn pipeline_observation(
        &self,
        pipeline_id: u64,
        kind: PipelineKind,
        required: &[String],
    ) -> Result<PipelineObservation>;

    fn verification_pipelines(
        &self,
        reference: &str,
        head_sha: &str,
        base_sha: &str,
    ) -> Result<Vec<u64>>;

    fn bound_draft_tests(&self, pipeline_id: u64) -> Result<BoundDraftTests>;

    fn recovered_scope(&self, pipeline_id: u64) -> Result<RecoveredScope>;

    fn proven_draft_jobs(&self, run: Run<'_>) -> Vec<String>;

    fn create_pipeline(&self, reference: &str, key: (&str, &str), run: Run<'_>) -> Result<u64>;
    fn cancel_pipelines(&self, reference: &str) -> Result<()>;
    fn gitlab_quarantine_refs(&self) -> Result<Vec<String>>;
    fn delete_gitlab(&self, refs: &[&str]) -> Result<()>;
}

impl PullBridge for Bridge {
    type Source = checks::SourceCi;

    fn retire_placement(&self, placement: &Placement, preserve_default: bool) -> Result<()> {
        checks::retire_plan(&self.github, placement, preserve_default)
    }

    fn config(&self) -> &BridgeConfig {
        &self.config
    }

    delegate::delegate! {
        to self.github {
            fn open_pull_requests(&self) -> Result<Vec<PullRequest>>;
            fn report_status(&self, sha: &str, state: &str, detail: &str, url: Option<&str>) -> Result<()>;
            fn dispatch_ci(&self, repository: &str, branch: &str, expected_sha: &str) -> Result<()>;
        }
        to self.repo {
            fn workspace(&self, commit: &str) -> Result<Workspace>;
            fn moved_paths(&self, from: &str, to: &str) -> Result<Vec<String>>;
            fn pull_paths(&self, base: &str, head: &str) -> Result<Vec<String>>;
            fn judged_commit(&self, base: &str, head: &str) -> Result<Judged>;
            fn merge_tree(&self, base: &str, head: &str) -> Result<Option<String>>;
            fn tree_of(&self, commit: &str) -> Result<String>;
        }
        to self.gitlab {
            fn pipeline_observation(
                &self,
                pipeline_id: u64,
                kind: PipelineKind,
                required: &[String],
            ) -> Result<PipelineObservation>;
            fn verification_pipelines(
                &self,
                reference: &str,
                head_sha: &str,
                base_sha: &str,
            ) -> Result<Vec<u64>>;
            fn bound_draft_tests(&self, pipeline_id: u64) -> Result<BoundDraftTests>;
            fn recovered_scope(&self, pipeline_id: u64) -> Result<RecoveredScope>;
            fn proven_draft_jobs(&self, run: Run<'_>) -> Vec<String>;
        }
    }

    fn cancel_pipelines(&self, reference: &str) -> Result<()> {
        if reference.starts_with("quarantine/gh/plan-") {
            let ledger = Ledger::new(&self.config.state_dir)?;
            let entry = ledger.request_cancellation(reference)?;
            let run = entry.execution.as_ref().context("missing execution")?;
            let report = self.gitlab.cancel_placement(&entry, |id, child| {
                ledger.record_pipeline(reference, id, child, true)
            });
            let hosted = self.github.stop_placement(run);
            record_provider_stops(&ledger, reference, report, hosted)?;
        } else {
            self.gitlab.cancel_pipelines(reference)?;
        }
        Ok(())
    }

    fn judge_placement(
        &self,
        ledger: &Ledger,
        input: &JudgeInput<'_>,
        entry: &LedgerEntry,
    ) -> Result<()> {
        self.reconcile_placement(ledger, input, entry)
    }

    fn resolve_trusted_authors(&self) -> Result<TrustedAuthors> {
        TrustedAuthors::resolve(&self.config.trusted_authors, |key| {
            self.gitlab.project_variable(key)
        })
    }

    fn observe_source(&self, pull: &PullRequest) -> (bool, Self::Source) {
        let source = checks::SourceCi::observe(&self.github, pull);
        (source.failed(), source)
    }

    fn report_review_size(&self, pull: &PullRequest, target_sha: &str) -> Result<()> {
        let review_lines = self
            .repo
            .fetch_pull_head(&self.github, pull.number, &pull.head_sha)
            .and_then(|()| self.repo.review_size(target_sha, &pull.head_sha));
        self.github
            .report_check_status(&pull.head_sha, &checks::review_size(&review_lines))?;
        review_lines.map(|_| ())
    }

    fn report_pull_checks(
        &self,
        pull: &PullRequest,
        source: Self::Source,
        target: PullTarget<'_>,
    ) -> Result<()> {
        checks::report_pull(&self.github, &self.gitlab, pull, source, target)
    }

    fn fetch_pull_head(&self, pull_number: u64, head_sha: &str) -> Result<()> {
        self.repo
            .fetch_pull_head(&self.github, pull_number, head_sha)
    }

    fn push_gitlab(&self, commit: &str, reference: &str) -> Result<()> {
        self.repo.push_gitlab(&self.gitlab, commit, reference)
    }

    fn create_pipeline(
        &self,
        reference: &str,
        (head_sha, base_sha): (&str, &str),
        run: Run<'_>,
    ) -> Result<u64> {
        self.gitlab
            .create_pipeline(reference, head_sha, base_sha, run)
    }

    fn gitlab_quarantine_refs(&self) -> Result<Vec<String>> {
        self.repo.gitlab_quarantine_refs(&self.gitlab)
    }

    fn delete_gitlab(&self, refs: &[&str]) -> Result<()> {
        self.repo.delete_gitlab(&self.gitlab, refs)
    }
}

fn record_provider_stops(
    ledger: &Ledger,
    reference: &str,
    report: Result<StopReport>,
    hosted: Result<Option<Cancellation>>,
) -> Result<()> {
    let observed = hosted.as_ref().copied().unwrap_or_default();
    let stopped = ledger.record_cancellation(reference, report.as_ref().ok(), observed)?;
    report?;
    hosted?;
    if !stopped {
        bail!("waiting for termination of {reference}");
    }
    Ok(())
}

struct ReconcileLock {
    _lock: FileLock,
}

impl ReconcileLock {
    fn acquire(state_dir: &Path) -> Result<Self> {
        let file = open_reconcile_lock(state_dir)?;
        let subject = format!("bridge state {}", state_dir.display());
        let holder = crate::job::lock_holder();
        let lock = FileLock::exclusive(
            file,
            &Wait {
                subject: &subject,
                holder: &holder,
            },
        )
        .with_context(|| format!("locking {subject}"))?;
        Ok(Self { _lock: lock })
    }

    #[cfg(test)]
    fn try_acquire(state_dir: &Path) -> Result<Option<Self>> {
        let file = open_reconcile_lock(state_dir)?;
        match FileLock::try_exclusive(file) {
            Ok(lock) => Ok(Some(Self { _lock: lock })),
            Err(fs4::TryLockError::WouldBlock) => Ok(None),
            Err(fs4::TryLockError::Error(error)) => {
                Err(error).with_context(|| format!("locking bridge state {}", state_dir.display()))
            }
        }
    }
}

fn open_reconcile_lock(state_dir: &Path) -> Result<File> {
    fs::create_dir_all(state_dir)
        .with_context(|| format!("creating bridge state {}", state_dir.display()))?;
    let path = state_dir.join("reconcile.lock");
    OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&path)
        .with_context(|| format!("opening bridge lock {}", path.display()))
}

impl Bridge {
    pub(super) fn retry(&self, head: &str, base: &str) -> Result<LedgerEntry> {
        let _lock = ReconcileLock::acquire(&self.config.state_dir)?;
        let ledger = Ledger::new(&self.config.state_dir)?;
        if let Some(entry) = ledger.get(head, base)?
            && let Some(run) = &entry.execution
        {
            if entry.state == VerificationState::Testing
                || ledger
                    .latest_base(head)?
                    .is_none_or(|latest| latest.base != base)
            {
                bail!("only the current terminal placement can retry");
            }
            self.retire_placement(
                &run.placement,
                ledger.owns_default_context(head, &self.github.head()?)?,
            )?;
        }
        ledger.retry(head, base)
    }

    pub(super) fn readmit(&self, head: &str, expected_base: &str) -> Result<LedgerEntry> {
        readmit_on_current_base(&self.config.state_dir, head, expected_base, || {
            Ok((self.github.head()?, self.gitlab.head()?))
        })
    }

    pub(super) fn new(config: BridgeConfig) -> Result<Self> {
        fs::create_dir_all(&config.state_dir)
            .with_context(|| format!("creating bridge state {}", config.state_dir.display()))?;
        Ok(Self {
            github: Github::new(&config)?,
            gitlab: Gitlab::new(&config)?,
            repo: GitRepo::new(&config.state_dir, &config)?,
            config,
        })
    }

    pub(super) fn reconcile_once(&self, log: Option<(&Path, u64)>) -> Result<()> {
        run_with_log_rotation(&self.config.state_dir, log, || {
            reconcile_main_first(
                || self.reconcile_main(),
                |base_sha| {
                    let ledger = Ledger::new(&self.config.state_dir)?;
                    report_default_branch(
                        base_sha,
                        &self.config,
                        &ledger,
                        |sha| self.gitlab.default_branch_pipeline(sha),
                        |id| {
                            self.gitlab
                                .pipeline_observation(id, PipelineKind::Main, &[])
                        },
                        |sha, state, detail, url| {
                            self.github.report_status(sha, state, detail, url)
                        },
                    )
                },
                |base_sha| self.verify_open_pulls(base_sha),
            )
        })
    }

    fn reconcile_main(&self) -> Result<Option<String>> {
        self.repo.fetch(&self.github, &self.gitlab)?;
        let github_sha = self.github.head()?;
        let gitlab_sha = self.gitlab.head()?;
        require_sha("GitHub", &github_sha)?;
        require_sha("GitLab", &gitlab_sha)?;
        let direction = direction_for(&github_sha, &gitlab_sha, |older, newer| {
            self.repo.is_ancestor(older, newer)
        })?;
        info!(?direction, %github_sha, %gitlab_sha, "repository direction observed");

        match direction {
            Direction::Equal => Ok(Some(github_sha)),
            Direction::GitlabAhead => {
                self.export_gitlab(&gitlab_sha)?;
                Ok(None)
            }
            Direction::GithubAhead => {
                self.import_github(&github_sha, &gitlab_sha)?;
                Ok(None)
            }
            Direction::Diverged => {
                let detail = format!(
                    "GitHub `{github_sha}` and GitLab `{gitlab_sha}` are not ancestors of each \
                     other. Synchronization stopped."
                );
                self.gitlab
                    .ensure_issue("GitHub and GitLab default branches diverged", &detail)?;
                bail!("GitHub and GitLab histories diverged");
            }
        }
    }

    /// Immediately. Waiting for the default branch pipeline gated nothing.
    /// Red runs do not undo merges, so waiting only delayed decisions. That
    /// wait gave both sides an hour to move, preventing fast-forward repairs.
    ///
    /// `GitLab` changes are judged before merge. GitHub changes import only
    /// when the exact head belongs to a merged pull request. Judging after
    /// merge cannot protect either branch and can only split them.
    fn export_gitlab(&self, gitlab_sha: &str) -> Result<()> {
        self.repo.push_github(&self.github, gitlab_sha)
    }

    fn import_github(&self, github_sha: &str, gitlab_base_sha: &str) -> Result<()> {
        fast_forward_github_import(
            github_sha,
            gitlab_base_sha,
            Branches {
                github: &self.config.github_branch,
                gitlab: &self.config.gitlab_branch,
            },
            |sha| self.github.merged_pull_request(sha),
            || {
                self.repo.fetch(&self.github, &self.gitlab)?;
                Ok((self.github.head()?, self.gitlab.head()?))
            },
            |detail| {
                self.gitlab
                    .ensure_issue("Untrusted direct GitHub default-branch update", detail)
            },
            |sha, branch| self.repo.push_gitlab(&self.gitlab, sha, branch),
        )
    }

    fn verify_open_pulls(&self, base_sha: &str) -> Result<()> {
        let ledger = Ledger::new(&self.config.state_dir)?;
        verify_open_pulls_with(self, &ledger, base_sha)
    }
}

/// A synchronized default branch is the base accepted by normal reconciliation.
/// This operator action never imports a GitHub update around the import trust check.
fn readmit_on_current_base(
    state_dir: &Path,
    head: &str,
    expected_base: &str,
    heads: impl FnOnce() -> Result<(String, String)>,
) -> Result<LedgerEntry> {
    let _lock = ReconcileLock::acquire(state_dir)?;
    require_sha("GitHub pull request", head)?;
    require_sha("expected base", expected_base)?;
    let (github, gitlab) = heads()?;
    require_sha("GitHub", &github)?;
    require_sha("GitLab", &gitlab)?;
    if github != gitlab {
        bail!(
            "default branches are not synchronized; normal bridge synchronization must admit the base first"
        );
    }
    if github != expected_base {
        bail!("base {expected_base} is not the current synchronized base {github}");
    }
    Ledger::new(state_dir)?.readmit(head, expected_base)
}

fn run_with_log_rotation(
    state_dir: &Path,
    log: Option<(&Path, u64)>,
    reconcile: impl FnOnce() -> Result<()>,
) -> Result<()> {
    let _lock = ReconcileLock::acquire(state_dir)?;
    let rotation = log.map(|(path, limit_bytes)| {
        log_rotation::rotate_log(path, limit_bytes, remove_file_if_exists).inspect_err(|error| {
            warn!(
                path = %path.display(),
                error = %format_args!("{error:#}"),
                "bridge log rotation failed; continuing reconciliation"
            );
        })
    });
    reconcile()?;
    if let Some(result) = rotation {
        result?;
    }
    Ok(())
}

fn shared_head(pulls: &[PullRequest], pull: &PullRequest) -> bool {
    pulls
        .iter()
        .any(|other| other.number != pull.number && other.head_sha == pull.head_sha)
}

fn is_trusted_pull(pull: &PullRequest, trusted: &TrustedAuthors, target_repo: &str) -> bool {
    trusted.contains(pull.author_id) && is_trusted_head_repository(pull, target_repo)
}

fn is_trusted_head_repository(pull: &PullRequest, target_repo: &str) -> bool {
    let Some(repository) = pull.head_repository.as_deref() else {
        return false;
    };
    if !simple_repository(repository) {
        return false;
    }
    (pull.head_is_base_repository && repository.eq_ignore_ascii_case(target_repo))
        || pull.head_repository_owner_id == Some(pull.author_id)
}

fn untrusted_reason(pull: &PullRequest, trusted: &TrustedAuthors) -> String {
    if !trusted.contains(pull.author_id) {
        format!(
            "GitLab verification skipped: author '{}' (id {}) is not in trusted_authors",
            pull.author, pull.author_id
        )
    } else {
        format!(
            "GitLab verification skipped: head repository for '{}' is not trusted",
            pull.author
        )
    }
}

fn verify_open_pulls_with<B: PullBridge>(
    bridge: &B,
    ledger: &Ledger,
    base_sha: &str,
) -> Result<()> {
    let placements = ledger.placements(base_sha)?;
    let suspend = || {
        for (placement, owned) in &placements {
            if let Err(failure) = bridge.retire_placement(placement, *owned) {
                warn!(head = %placement.plan.request.identity.head, %failure, "placement authorization unavailable");
            }
        }
    };
    let pulls = bridge.open_pull_requests().inspect_err(|_| suspend())?;
    let open_heads = pulls
        .iter()
        .map(|pull| pull.head_sha.as_str())
        .collect::<BTreeSet<_>>();
    for (placement, owned) in &placements {
        let head = &placement.plan.request.identity.head;
        if !open_heads.contains(head.as_str())
            && *owned
            && let Err(error) = bridge.retire_placement(placement, true)
        {
            warn!(%head, %error, "closed default-owned placement could not be retired");
        }
    }
    let trusted = if pulls.is_empty() {
        TrustedAuthors::default()
    } else {
        bridge
            .resolve_trusted_authors()
            .inspect_err(|_| suspend())?
    };
    let target_repo = &bridge.config().github_repo;
    ledger.retire_orphans(&pulls)?;
    let mut owners = BTreeMap::<&str, BTreeSet<u64>>::new();
    for pull in &pulls {
        if is_trusted_pull(pull, &trusted, target_repo) {
            owners
                .entry(&pull.head_sha)
                .or_default()
                .insert(pull.number);
        }
    }
    let mut workspace = None;
    let live = judge_each(
        &pulls,
        |pull| {
            if is_trusted_pull(pull, &trusted, target_repo) {
                base_for(bridge, ledger, &mut workspace, pull, base_sha).map(Some)
            } else {
                Ok(None)
            }
        },
        |pull, verified_base| {
            judge_pull(
                bridge,
                ledger,
                JudgeInput {
                    pull,
                    verified_base,
                    base_sha,
                    trusted: &trusted,
                    owners: owners.get(pull.head_sha.as_str()),
                    uncertain: trusted.is_incomplete() && shared_head(&pulls, pull),
                },
            )
        },
        |pull, error| {
            warn!(
                pull_number = pull.number,
                head_sha = %pull.head_sha,
                %error,
                "GitLab verification tick failed without changing its verdict"
            );
        },
    )?;
    let Some(live) = live else {
        return Ok(());
    };
    if let Err(error) = sweep_quarantine_refs(
        &live,
        &ledger.pending_refs()?,
        || bridge.gitlab_quarantine_refs(),
        |reference| bridge.cancel_pipelines(reference),
        |refs| bridge.delete_gitlab(refs),
    ) {
        warn!(
            %base_sha,
            %error,
            "verification branches left behind by a moved base were not removed"
        );
    }
    Ok(())
}

fn judge_pull<B: PullBridge>(
    bridge: &B,
    ledger: &Ledger,
    input: JudgeInput<'_>,
) -> Result<Option<LiveRef>> {
    let pull = input.pull;
    if ledger.owns_default_context(&pull.head_sha, input.base_sha)? {
        if let Some(placement) = ledger
            .placements(input.base_sha)?
            .into_iter()
            .map(|(placement, _)| placement)
            .find(|placement| placement.plan.request.identity.head == pull.head_sha)
            && let Err(error) = bridge.retire_placement(&placement, true)
        {
            warn!(pull_number = pull.number, %error, "obsolete placement statuses could not be retired");
        }
        if let Err(error) = bridge.report_review_size(pull, input.base_sha) {
            warn!(pull_number = pull.number, %error, "default-head PR size is unavailable");
        }
        return Ok(None);
    }
    if let Some(base) = &input.verified_base
        && let Some(entry) = ledger.get(&pull.head_sha, base)?
        && let Some(run) = &entry.execution
    {
        let owner = run.placement.pull_number;
        if owner != pull.number && input.owners.is_some_and(|ids| ids.contains(&owner)) {
            return Ok(None);
        }
        if let Err(error) = bridge.judge_placement(ledger, &input, &entry) {
            warn!(pull_number = pull.number, %error, "placement reconciliation failed");
        }
        let reference = run.placement.reference(entry.attempt);
        let current = ledger.entry_for_ref(&reference)?;
        return Ok(LiveRef::placement(current));
    }
    let Some(verified_base) = input.verified_base else {
        let live_ref = input
            .trusted
            .is_incomplete()
            .then(|| LiveRef::PreservedHead(pull.head_sha.clone()));
        if input.owners.is_some() {
            return Ok(live_ref);
        }
        let (_, source) = bridge.observe_source(pull);
        let reason = untrusted_reason(pull, input.trusted);
        let placement = ledger
            .placements(input.base_sha)?
            .into_iter()
            .map(|(placement, _)| placement)
            .find(|placement| placement.plan.request.identity.head == pull.head_sha);
        let reported = if placement.is_some() {
            bridge.report_review_size(pull, input.base_sha)
        } else {
            report_untrusted_pull(bridge, pull, &reason, input.base_sha)
        };
        if let Err(error) = reported {
            warn!(
                pull_number = pull.number,
                head_sha = %pull.head_sha,
                author = %pull.author,
                author_id = pull.author_id,
                %error,
                "GitLab untrusted-author status tick failed"
            );
        }
        if let Err(error) = bridge.report_pull_checks(
            pull,
            source,
            PullTarget {
                gitlab: GitlabTarget::Untrusted,
                scope: pull.scope,
                repeat: None,
                placement: placement.as_ref(),
            },
        ) {
            warn!(
                pull_number = pull.number,
                head_sha = %pull.head_sha,
                %error,
                "pull-request job statuses could not be published"
            );
        }
        return Ok(live_ref);
    };

    let (source_failed, source) = bridge.observe_source(pull);
    if let Err(error) = verify_pull(
        bridge,
        ledger,
        pull,
        &verified_base,
        VerifyOptions {
            target_sha: input.base_sha,
            source_failed,
        },
    ) {
        warn!(
            pull_number = pull.number,
            head_sha = %pull.head_sha,
            base_sha = %verified_base,
            %error,
            "GitLab verification tick failed without changing its verdict"
        );
    }
    let entry = ledger.get(&pull.head_sha, &verified_base)?;
    let scope = entry.as_ref().map_or(pull.scope, |entry| entry.scope);
    let answering = ledger.answering_verification(&pull.head_sha, &verified_base)?;
    let same_scope = answering
        .as_ref()
        .is_some_and(|source| source.scope == scope);
    let target = if same_scope {
        answering
            .as_ref()
            .and_then(|source| source.pipeline_id)
            .map_or(GitlabTarget::Pending, GitlabTarget::Pipeline)
    } else {
        GitlabTarget::Pending
    };
    let repeat = if same_scope {
        answering
            .as_ref()
            .and_then(|source| source.repeats.as_ref())
    } else {
        None
    };
    if let Err(error) = bridge.report_pull_checks(
        pull,
        source,
        PullTarget {
            gitlab: target,
            scope,
            repeat,
            placement: None,
        },
    ) {
        warn!(
            pull_number = pull.number,
            head_sha = %pull.head_sha,
            %error,
            "pull-request job statuses could not be published"
        );
    }
    Ok(Some(LiveRef::Exact(LiveVerification {
        head_sha: pull.head_sha.clone(),
        base_sha: verified_base,
        scope,
        attempt: entry.as_ref().map_or(1, |entry| entry.attempt),
    })))
}

/// The base this tick judges `pull` against. If weighing a moved base
/// cannot prove disjointness, re-check against `current` instead of leaving
/// the pull request pending.
fn base_for<B: PullBridge>(
    bridge: &B,
    ledger: &Ledger,
    workspace: &mut Option<Workspace>,
    pull: &PullRequest,
    current: &str,
) -> Result<String> {
    if ledger.owns_default_context(&pull.head_sha, current)? {
        return Ok(current.to_owned());
    }
    let latest = ledger.latest_base(&pull.head_sha)?;
    if let Some(prior) = &latest
        && ledger
            .get(&pull.head_sha, &prior.base)?
            .is_some_and(|entry| entry.execution.is_some())
    {
        return Ok(prior.base.clone());
    }
    match verification_base(pull.scope, latest, current) {
        BaseChoice::On(base) => Ok(base),
        BaseChoice::Moved(latest) => {
            moved_base_for(bridge, ledger, workspace, pull, latest, current)
        }
    }
}

fn moved_base_for<B: PullBridge>(
    bridge: &B,
    ledger: &Ledger,
    workspace: &mut Option<Workspace>,
    pull: &PullRequest,
    latest: Latest,
    current: &str,
) -> Result<String> {
    let from = latest.base.clone();
    let entry = ledger
        .get(&pull.head_sha, &from)?
        .context("previous verification is missing")?;
    if invalid_legacy_proof(ledger, &pull.head_sha, &from, &entry)? {
        publish_partial_pending(bridge, &pull.head_sha)?;
        return Ok(current.to_owned());
    }
    if latest.state == VerificationState::Verified && latest.scope == Scope::Full {
        let reusable = actual_answering_proof(bridge, ledger, &pull.head_sha, &from)
            .unwrap_or_else(|error| {
                warn!(head_sha = %pull.head_sha, source_base = %from, error = %format_args!("{error:#}"), "cached scope proof is unavailable; verifying the current base");
                false
            });
        if !reusable {
            publish_partial_pending(bridge, &pull.head_sha)?;
            return Ok(current.to_owned());
        }
    }
    if entry
        .repeats
        .as_ref()
        .is_some_and(Repeat::needs_full_restart)
        || (latest.state == VerificationState::Rejected && entry.repeats.is_some())
    {
        return Ok(current.to_owned());
    }
    let branch = &bridge.config().github_branch;
    let reach = if latest.state == VerificationState::Verified
        && ledger.answering_pipeline(&pull.head_sha, &from)?.is_none()
    {
        MoveReach::Undecidable
    } else {
        weigh_move(bridge, workspace, pull, &from, current)
    };
    let merge_tree = if latest.state == VerificationState::Verified
        && reach == MoveReach::Disjoint
        && ledger.whole_proof(&pull.head_sha, &from)?
    {
        let result = bridge
            .fetch_pull_head(pull.number, &pull.head_sha)
            .and_then(|()| bridge.merge_tree(current, &pull.head_sha));
        match result {
            Ok(tree) => tree,
            Err(error) => {
                warn!(%error, "could not verify merge-tree; re-verifying against the new main");
                None
            }
        }
    } else {
        None
    };
    let disjoint_check = crate::affected::DisjointCheck {
        domains_disjoint: reach == MoveReach::Disjoint,
        merge_tree,
    };
    if latest.state == VerificationState::Verified {
        info!(head_sha = %pull.head_sha, base_1 = %from, base_2 = %current,
            disjoint_check = disjoint_check.classification(), "classified default-branch advance");
        if disjoint_check.classification() == "RERUN_REQUIRED" {
            bridge.report_status(
                &pull.head_sha,
                "pending",
                &pending_description(branch, current, Some(&from)),
                None,
            )?;
        }
    }
    moved_base(
        current,
        latest,
        reach,
        || Ok(disjoint_check.merge_tree.is_some()),
        || {
            let detail = format!(
                "GitLab verification with {branch} {from} stands: {branch} {current} merges cleanly"
            );
            ledger.carry_forward(&pull.head_sha, &from, current, detail, &disjoint_check)
        },
    )
}

fn weigh_move<B: PullBridge>(
    bridge: &B,
    workspace: &mut Option<Workspace>,
    pull: &PullRequest,
    from: &str,
    current: &str,
) -> MoveReach {
    let workspace = match workspace {
        Some(workspace) => workspace,
        None => match bridge.workspace(current) {
            Ok(loaded) => workspace.insert(loaded),
            Err(error) => {
                warn!(
                    pull_number = pull.number,
                    head_sha = %pull.head_sha,
                    %current,
                    %error,
                    "could not read workspace while weighing main move; \
                     re-verifying against the new main"
                );
                return MoveReach::Undecidable;
            }
        },
    };
    let moved = match bridge.moved_paths(from, current) {
        Ok(moved) => moved,
        Err(error) => {
            warn!(
                pull_number = pull.number,
                head_sha = %pull.head_sha,
                %from,
                %current,
                %error,
                "could not diff moved default-branch paths; re-verifying against the new main"
            );
            return MoveReach::Undecidable;
        }
    };
    let pr_paths = match bridge.pull_paths(from, &pull.head_sha) {
        Ok(paths) => paths,
        Err(error) => {
            warn!(
                pull_number = pull.number,
                head_sha = %pull.head_sha,
                %from,
                %error,
                "could not diff pull-request paths while weighing main move; \
                 re-verifying against the new main"
            );
            return MoveReach::Undecidable;
        }
    };
    if intersection::reaches(
        &moved,
        &pr_paths,
        &workspace.members,
        &workspace.tooling_paths,
    ) {
        MoveReach::Reaches
    } else {
        MoveReach::Disjoint
    }
}

fn report_untrusted_pull<B: PullBridge>(
    bridge: &B,
    pull: &PullRequest,
    reason: &str,
    target_sha: &str,
) -> Result<()> {
    require_sha("GitHub pull request", &pull.head_sha)?;
    let status = report_untrusted_author(pull, reason, |sha, state, detail, url| {
        bridge.report_status(sha, state, detail, url)
    });
    let size = bridge.report_review_size(pull, target_sha);
    status?;
    size
}

/// Drop prior green before any fallible lookup or ledger reopen.
fn publish_partial_pending<B: PullBridge>(bridge: &B, head_sha: &str) -> Result<()> {
    bridge.report_status(
        head_sha,
        "pending",
        "Partial verification cannot answer the current plan; starting a full run",
        None,
    )
}

/// Check the actual controls against one ledger entry.
fn actual_scope_proof<B: PullBridge>(
    bridge: &B,
    entry: &LedgerEntry,
) -> Result<Option<RecoveredScope>> {
    let Some(pipeline_id) = entry.pipeline_id else {
        return Ok(None);
    };
    let actual = bridge.recovered_scope(pipeline_id)?;
    let run = Run {
        scope: entry.scope,
        pr_tests: entry.tests.as_deref(),
        repeat: entry.repeats.as_ref(),
    };
    let proven = if matches!(actual, RecoveredScope::Rest { .. }) {
        bridge.proven_draft_jobs(run)
    } else {
        Vec::new()
    };
    Ok(
        recovered_scope_matches(entry.scope, entry.repeats.as_ref(), &actual, &proven)
            .then_some(actual),
    )
}

/// Check the actual scope of the pipeline that answers this key.
fn actual_answering_proof<B: PullBridge>(
    bridge: &B,
    ledger: &Ledger,
    head_sha: &str,
    base_sha: &str,
) -> Result<bool> {
    let Some(source) = ledger.answering_verification(head_sha, base_sha)? else {
        return Ok(false);
    };
    Ok(actual_scope_proof(bridge, &source)?.is_some())
}

/// Failed-only rows, source-less Rest rows, and carried rows without whole proof.
fn invalid_legacy_proof(
    ledger: &Ledger,
    head_sha: &str,
    base_sha: &str,
    entry: &LedgerEntry,
) -> Result<bool> {
    if entry
        .repeats
        .as_ref()
        .is_some_and(Repeat::needs_full_restart)
    {
        return Ok(true);
    }
    Ok(entry.state == VerificationState::Verified
        && entry.pipeline_id.is_none()
        && !ledger.whole_proof(head_sha, base_sha)?)
}

fn settled_status(entry: &LedgerEntry) -> Option<(&'static str, &str)> {
    let detail = entry.detail.as_deref()?;
    let state = match entry.state {
        VerificationState::Testing => return None,
        VerificationState::Verified => {
            if entry.scope == Scope::Draft && entry.turned_ready {
                "pending"
            } else {
                "success"
            }
        }
        VerificationState::Rejected => "failure",
        VerificationState::Cancelled => "error",
    };
    Some((state, detail))
}

fn preserved_disjoint_valid<B: PullBridge>(
    bridge: &B,
    ledger: &Ledger,
    pull: &PullRequest,
    base_sha: &str,
    entry: &LedgerEntry,
) -> Result<bool> {
    let Some(base_advance) = entry.base_advance.as_ref() else {
        return Ok(true);
    };
    if entry.state != VerificationState::Verified {
        return Ok(true);
    }
    Ok(
        base_advance.disjoint_check.classification() == "LOW_RISK_DISJOINT"
            && ledger.whole_proof(&pull.head_sha, base_sha)?
            && actual_answering_proof(bridge, ledger, &pull.head_sha, base_sha).unwrap_or(false)
            && bridge.merge_tree(base_sha, &pull.head_sha)?.is_some(),
    )
}

/// Check cached scope before a settled result is published.
fn settled_reusable<B: PullBridge>(
    bridge: &B,
    ledger: &Ledger,
    pull: &PullRequest,
    base_sha: &str,
    entry: &LedgerEntry,
) -> Result<bool> {
    if entry.base_advance.is_some() {
        return preserved_disjoint_valid(bridge, ledger, pull, base_sha, entry);
    }
    if entry.state == VerificationState::Verified
        && entry.pipeline_id.is_none()
        && !ledger.whole_proof(&pull.head_sha, base_sha)?
    {
        return Ok(false);
    }
    if entry.state == VerificationState::Verified {
        return actual_answering_proof(bridge, ledger, &pull.head_sha, base_sha);
    }
    Ok(true)
}

/// Reopen a partial legacy row unless its pipeline proves the whole plan.
fn restart_partial<B: PullBridge>(
    bridge: &B,
    ledger: &Ledger,
    head_sha: &str,
    base_sha: &str,
    entry: &LedgerEntry,
) -> Result<bool> {
    if !entry
        .repeats
        .as_ref()
        .is_some_and(Repeat::needs_full_restart)
    {
        return Ok(false);
    }
    if let Some(pipeline_id) = entry.pipeline_id {
        return bind_actual_scope(
            bridge,
            ledger,
            head_sha,
            base_sha,
            entry.attempt,
            pipeline_id,
        );
    }
    publish_partial_pending(bridge, head_sha)?;
    if entry.state == VerificationState::Verified {
        ledger.retry(head_sha, base_sha)?;
    } else {
        ledger.restart_unproven(head_sha, base_sha, entry.attempt)?;
    }
    Ok(true)
}

fn verify_pull<B: PullBridge>(
    bridge: &B,
    ledger: &Ledger,
    pull: &PullRequest,
    base_sha: &str,
    options: VerifyOptions<'_>,
) -> Result<()> {
    require_sha("GitHub pull request", &pull.head_sha)?;
    if let Some(entry) = ledger.get(&pull.head_sha, base_sha)?
        && invalid_legacy_proof(ledger, &pull.head_sha, base_sha, &entry)?
    {
        publish_partial_pending(bridge, &pull.head_sha)?;
    }
    let size = bridge.report_review_size(pull, options.target_sha);
    if let Some(entry) = ledger.get(&pull.head_sha, base_sha)?
        && entry.state != VerificationState::Testing
        && !entry
            .repeats
            .as_ref()
            .is_some_and(Repeat::needs_full_restart)
        && !(entry.scope == Scope::Draft && pull.scope == Scope::Full)
        && (entry.pipeline_id.is_none() || size.is_err())
    {
        let reusable = match settled_reusable(bridge, ledger, pull, base_sha, &entry) {
            Ok(reusable) => reusable,
            Err(error) => {
                publish_partial_pending(bridge, &pull.head_sha)?;
                return Err(error);
            }
        };
        if !reusable {
            publish_partial_pending(bridge, &pull.head_sha)?;
            ledger.retry(&pull.head_sha, base_sha)?;
        } else {
            if let Some((state, detail)) = settled_status(&entry) {
                let url = entry
                    .pipeline_id
                    .map(|id| bridge.config().gitlab_pipeline_url(id));
                bridge.report_status(&pull.head_sha, state, detail, url.as_deref())?;
            }
            return size;
        }
    }
    size?;
    let entry = admit_pull(
        ledger,
        pull,
        base_sha,
        |repository, branch, expected_sha| bridge.dispatch_ci(repository, branch, expected_sha),
    )?;

    if restart_partial(bridge, ledger, &pull.head_sha, base_sha, &entry)? {
        return Ok(());
    }

    let entry = ledger
        .get(&pull.head_sha, base_sha)?
        .context("verification disappeared after scope bind")?;
    let required = match &entry.repeats {
        Some(Repeat::Failed { jobs, .. }) => jobs.as_slice(),
        _ => &[],
    };
    let config = bridge.config();
    let attempt = VerificationAttempt {
        head_sha: &pull.head_sha,
        base_sha,
        attempt: entry.attempt,
        scope: entry.scope,
        config,
        ready_follows: entry.scope == Scope::Draft && entry.turned_ready,
    };
    let release = |id| ledger.release(&pull.head_sha, base_sha, entry.attempt, id);
    if options.source_failed
        && hold_for_source(
            &attempt,
            entry.pipeline_id,
            |id| bridge.pipeline_observation(id, entry.scope.kind(), required),
            |reference| bridge.cancel_pipelines(reference),
            release,
            |sha, state, detail, url| bridge.report_status(sha, state, detail, url),
        )?
    {
        return Ok(());
    }
    let Some(pipeline_id) = entry.pipeline_id else {
        return start_pull(
            bridge,
            ledger,
            StartAttempt {
                pull,
                base_sha,
                entry: &entry,
                attempt: &attempt,
            },
        );
    };

    if bind_actual_scope(
        bridge,
        ledger,
        &pull.head_sha,
        base_sha,
        entry.attempt,
        pipeline_id,
    )? {
        return Ok(());
    }
    let entry = ledger
        .get(&pull.head_sha, base_sha)?
        .context("verification disappeared after full-scope bind")?;

    if entry.scope == Scope::Draft && entry.state == VerificationState::Testing {
        bind_draft_pipeline_tests(
            bridge,
            ledger,
            &pull.head_sha,
            base_sha,
            entry.attempt,
            pipeline_id,
        )?;
    }

    let last_pass = ledger.last_pass(&pull.head_sha, base_sha)?;
    if !entry.announced {
        bridge.report_status(
            &pull.head_sha,
            "pending",
            &scoped(
                entry.scope,
                pending_description(&config.github_branch, base_sha, last_pass.as_deref()),
            ),
            Some(&config.gitlab_pipeline_url(pipeline_id)),
        )?;
        ledger.announce(&pull.head_sha, base_sha, entry.attempt, pipeline_id)?;
        return Ok(());
    }

    if let Some((github_state, detail)) = observe_verification(
        &attempt,
        pipeline_id,
        entry.state,
        |id| bridge.pipeline_observation(id, entry.scope.kind(), required),
        |sha, state, detail, url| bridge.report_status(sha, state, detail, url),
        |id, state, detail| {
            ledger.finish(&pull.head_sha, base_sha, entry.attempt, id, state, detail)
        },
    )? {
        let detail = detail.unwrap_or_else(|| {
            entry.detail.clone().unwrap_or_else(|| {
                scoped(
                    entry.scope,
                    pending_description(&config.github_branch, base_sha, last_pass.as_deref()),
                )
            })
        });
        let url = config.gitlab_pipeline_url(pipeline_id);
        bridge.report_status(&pull.head_sha, github_state, &detail, Some(&url))?;
    }
    Ok(())
}

/// Push the merge for an open try and start its pipeline. First check for
/// early settlement: unreadable draft test block, merge conflict, or checked
/// tree. Draft test scope binds to the pipeline after create or recovery.
fn start_pull<B: PullBridge>(bridge: &B, ledger: &Ledger, start: StartAttempt<'_>) -> Result<()> {
    let StartAttempt {
        pull,
        base_sha,
        entry,
        attempt,
    } = start;
    let pr_tests = match (entry.scope, &pull.tests) {
        (Scope::Full, _) => None,
        (Scope::Draft, Ok(tests)) => tests.as_deref(),
        (Scope::Draft, Err(error)) => {
            let detail = format!("GitHub PR #{}: {error}", pull.number);
            bridge.report_status(&pull.head_sha, "failure", &detail, None)?;
            return ledger.reject(&pull.head_sha, base_sha, entry.attempt, detail);
        }
    };
    let reference = quarantine_ref(&pull.head_sha, base_sha, entry.attempt, entry.scope);
    let judged = match bridge.judged_commit(base_sha, &pull.head_sha)? {
        Judged::Commit(judged) => judged,
        Judged::Conflict => {
            return reject_unmergeable(
                pull.number,
                &pull.head_sha,
                base_sha,
                entry,
                |sha, state, detail, url| bridge.report_status(sha, state, detail, url),
                |attempt, detail| ledger.reject(&pull.head_sha, base_sha, attempt, detail),
            );
        }
    };
    let tree = bridge.tree_of(&judged)?;
    ledger.record_tree(&pull.head_sha, base_sha, entry.attempt, &tree)?;
    let last_pass = ledger.last_pass(&pull.head_sha, base_sha)?;
    let verified_from = if last_pass.is_none() {
        match ledger.verified_tree(&tree)? {
            Some(from) => {
                let Some((source_head, source_base)) = from.split_once(':') else {
                    bail!("verified tree key {from} is malformed");
                };
                let reusable = actual_answering_proof(bridge, ledger, source_head, source_base)
                    .unwrap_or_else(|error| {
                        warn!(source_head, source_base, error = %format_args!("{error:#}"), "cached scope proof is unavailable; starting a fresh verification");
                        false
                    });
                if reusable {
                    Some(from)
                } else {
                    publish_partial_pending(bridge, &pull.head_sha)?;
                    None
                }
            }
            None => None,
        }
    } else {
        None
    };
    if carry_verified_tree(
        attempt,
        verified_from,
        |sha, state, detail, url| bridge.report_status(sha, state, detail, url),
        |from, detail| ledger.carry(&pull.head_sha, base_sha, entry.attempt, from, detail),
    )? {
        return Ok(());
    }
    bridge.push_gitlab(&judged, &reference)?;
    let discovered = bridge.verification_pipelines(&reference, &pull.head_sha, base_sha)?;
    start_verification(
        attempt,
        &discovered,
        last_pass.as_deref(),
        || {
            bridge.create_pipeline(
                &reference,
                (&pull.head_sha, base_sha),
                Run {
                    scope: entry.scope,
                    pr_tests,
                    repeat: entry.repeats.as_ref(),
                },
            )
        },
        |attempt, pipeline_id| ledger.attach(&pull.head_sha, base_sha, attempt, pipeline_id),
        |sha, state, detail, url| bridge.report_status(sha, state, detail, url),
        |attempt, pipeline_id| ledger.announce(&pull.head_sha, base_sha, attempt, pipeline_id),
    )?;
    if let Some(pipeline_id) = ledger
        .get(&pull.head_sha, base_sha)?
        .and_then(|bound| bound.pipeline_id)
        && bind_actual_scope(
            bridge,
            ledger,
            &pull.head_sha,
            base_sha,
            entry.attempt,
            pipeline_id,
        )?
    {
        return Ok(());
    }
    if entry.scope == Scope::Draft
        && let Some(pipeline_id) = ledger
            .get(&pull.head_sha, base_sha)?
            .and_then(|bound| bound.pipeline_id)
    {
        bind_draft_pipeline_tests(
            bridge,
            ledger,
            &pull.head_sha,
            base_sha,
            entry.attempt,
            pipeline_id,
        )?;
    }
    Ok(())
}

/// Normalize ledger repeats to the pipeline GitLab ran.
///
/// A recovered partial cannot inherit whole intent. Known Rest stays valid
/// when stored reuse controls match. A whole fallback clears Rest intent.
fn bind_actual_scope<B: PullBridge>(
    bridge: &B,
    ledger: &Ledger,
    head_sha: &str,
    base_sha: &str,
    attempt: u64,
    pipeline_id: u64,
) -> Result<bool> {
    let Some(entry) = ledger.get(head_sha, base_sha)? else {
        bail!("verification {head_sha}:{base_sha} is missing");
    };
    if entry.attempt != attempt || entry.pipeline_id != Some(pipeline_id) {
        bail!("cannot bind scope from a pipeline this attempt does not own");
    }
    let actual = match actual_scope_proof(bridge, &entry) {
        Ok(actual) => actual,
        Err(error) => {
            publish_partial_pending(bridge, head_sha)?;
            return Err(error);
        }
    };
    if let Some(actual) = actual {
        if matches!(actual, RecoveredScope::Whole { .. }) {
            ledger.clear_repeats(head_sha, base_sha, attempt, pipeline_id)?;
        }
        return Ok(false);
    }
    publish_partial_pending(bridge, head_sha)?;
    if entry.state == VerificationState::Verified {
        ledger.retry(head_sha, base_sha)?;
    } else {
        ledger.release(head_sha, base_sha, attempt, pipeline_id)?;
    }
    Ok(true)
}

/// Bind Draft tests from the pipeline GitLab ran.
///
/// Unknown or unavailable evidence leaves the ledger unbound. Ready reuse
/// then keeps the full plan.
fn bind_draft_pipeline_tests<B: PullBridge>(
    bridge: &B,
    ledger: &Ledger,
    head_sha: &str,
    base_sha: &str,
    attempt: u64,
    pipeline_id: u64,
) -> Result<()> {
    let Some(entry) = ledger.get(head_sha, base_sha)? else {
        return Ok(());
    };
    if entry.pipeline_id != Some(pipeline_id) {
        bail!("cannot bind Draft tests from a pipeline this attempt does not own");
    }
    if entry.tests.is_some() || entry.state != VerificationState::Testing {
        return Ok(());
    }
    match bridge.bound_draft_tests(pipeline_id) {
        Ok(BoundDraftTests::Absent) => ledger.record_tests(head_sha, base_sha, attempt, ""),
        Ok(BoundDraftTests::Block(block)) => {
            ledger.record_tests(head_sha, base_sha, attempt, &block)
        }
        Ok(BoundDraftTests::Unknown) => {
            warn!(
                pipeline = pipeline_id,
                "draft pipeline variables do not prove a test scope; ready reuse stays closed"
            );
            Ok(())
        }
        Err(error) => {
            warn!(
                pipeline = pipeline_id,
                error = %format_args!("{error:#}"),
                "draft pipeline variables are unavailable; ready reuse stays closed"
            );
            Ok(())
        }
    }
}

/// Report and check only while both default branches name the same commit:
/// otherwise the pipeline verdict could be attached to a different head.
fn reconcile_main_first(
    reconcile_main: impl FnOnce() -> Result<Option<String>>,
    report_default: impl FnOnce(&str) -> Result<()>,
    verify_pulls: impl FnOnce(&str) -> Result<()>,
) -> Result<()> {
    if let Some(base) = reconcile_main()? {
        if let Err(error) = report_default(&base) {
            warn!(%error, %base, "default-branch status tick failed");
        }
        if let Err(error) = verify_pulls(&base) {
            warn!(%error, %base, "pull-request verification tick failed");
        }
    }
    Ok(())
}

/// The ledger dedupes verdicts because statuses are append-only and capped per commit.
/// A commit stays watched after it stops being the head until its pipeline finishes,
/// so its pending status still resolves.
fn report_default_branch(
    head: &str,
    config: &BridgeConfig,
    ledger: &Ledger,
    pipeline: impl FnOnce(&str) -> Result<Option<u64>>,
    mut observe: impl FnMut(u64) -> Result<PipelineObservation>,
    mut report: impl FnMut(&str, &str, &str, Option<&str>) -> Result<()>,
) -> Result<()> {
    let posted = ledger.default_branch_statuses()?;
    let mut watched = posted
        .iter()
        .filter(|(_, status)| status.state == "pending")
        .map(|(sha, status)| (sha.as_str(), status.pipeline_id))
        .collect::<BTreeMap<_, _>>();
    if let Some(pipeline_id) = pipeline(head)? {
        watched.insert(head, pipeline_id);
    }
    for (sha, pipeline_id) in watched {
        if let Err(error) = settle_default_branch_commit(
            sha,
            pipeline_id,
            config,
            ledger,
            posted.get(sha),
            &mut observe,
            &mut report,
        ) {
            warn!(%error, %sha, pipeline_id, "default-branch commit reporting failed");
        }
    }
    for (sha, status) in posted {
        if status.state != "pending" && sha != head {
            ledger.forget_default_branch(&sha)?;
        }
    }
    Ok(())
}

fn settle_default_branch_commit(
    sha: &str,
    pipeline_id: u64,
    config: &BridgeConfig,
    ledger: &Ledger,
    posted: Option<&DefaultBranchStatus>,
    observe: &mut impl FnMut(u64) -> Result<PipelineObservation>,
    report: &mut impl FnMut(&str, &str, &str, Option<&str>) -> Result<()>,
) -> Result<()> {
    let (state, description) =
        default_branch_verdict(pipeline_id, observe(pipeline_id)?, &config.gitlab_branch);
    let status = DefaultBranchStatus {
        pipeline_id,
        state: state.into(),
        description,
    };
    if posted != Some(&status) {
        ledger.claim_default_context(sha)?;
        report(
            sha,
            &status.state,
            &status.description,
            Some(&config.gitlab_pipeline_url(pipeline_id)),
        )?;
        ledger.record_default_branch(sha, status)?;
    }
    Ok(())
}

fn default_branch_verdict(
    pipeline_id: u64,
    observation: PipelineObservation,
    gitlab_branch: &str,
) -> (&'static str, String) {
    match observation {
        PipelineObservation::Running => (
            "pending",
            format!("GitLab pipeline {pipeline_id} on {gitlab_branch} running"),
        ),
        PipelineObservation::Succeeded => (
            "success",
            format!("GitLab pipeline {pipeline_id} on {gitlab_branch} passed"),
        ),
        PipelineObservation::Failed(status) => (
            if status == "failed" {
                "failure"
            } else {
                "error"
            },
            format!("GitLab pipeline {pipeline_id} on {gitlab_branch} finished with {status}"),
        ),
        PipelineObservation::Cancelled => (
            "error",
            format!("GitLab pipeline {pipeline_id} on {gitlab_branch} was stopped"),
        ),
        PipelineObservation::Invalid(detail) => ("error", detail),
    }
}

fn pending_description(github_branch: &str, base_sha: &str, last_pass: Option<&str>) -> String {
    let base = abbreviate(base_sha);
    last_pass.map_or_else(
        || format!("GitLab verification of the merge with {github_branch} {base} running"),
        |old| {
            let old = abbreviate(old);
            format!(
                "Merging now is at risk: {github_branch} moved to {base} after the pass on {old}; \
                 re-checking the merge"
            )
        },
    )
}

/// Branch a verification runs on.
///
/// Abbreviated for readability in `GitLab`. Two full shas took 101
/// characters, breaking list layouts. Pipeline variables
/// `KITHARA_QUARANTINE_HEAD_SHA` and `KITHARA_QUARANTINE_BASE_SHA` hold full
/// shas, and `verification_pipelines` rejects mismatches. The branch rule
/// matches the `quarantine/` prefix alone.
pub(super) fn quarantine_ref(head_sha: &str, base_sha: &str, attempt: u64, scope: Scope) -> String {
    format!(
        "quarantine/gh/{}-{}/{}-{attempt}",
        abbreviate(head_sha),
        abbreviate(base_sha),
        attempt_name(scope)
    )
}

/// The last segment of a verification branch, before its try number. A
/// draft's run is named apart, so a draft marked ready leaves it behind.
const fn attempt_name(scope: Scope) -> &'static str {
    match scope {
        Scope::Full => "attempt",
        Scope::Draft => "draft-attempt",
    }
}

/// Where a pull request's verification stands before this tick judges it.
#[derive(Debug, Eq, PartialEq)]
enum BaseChoice {
    /// The verification against this base goes on, or opens.
    On(String),
    /// The default branch moved past a ready head's settled verdict; whether
    /// the move reaches what the head changed decides.
    Moved(Latest),
}

/// The base a pull request is judged against.
///
/// A verification runs to its verdict on its starting base. Full runs
/// outlast default-branch pace, so chasing moves would stall verdicts. A draft
/// stays on its base until its author pushes. A passed draft turning ready runs
/// full verification on that merge. Only settled full verdicts weigh base
/// moves.
fn verification_base(scope: Scope, latest: Option<Latest>, current: &str) -> BaseChoice {
    let Some(latest) = latest else {
        return BaseChoice::On(current.to_owned());
    };
    match (scope, latest.state, latest.scope) {
        (Scope::Draft, ..)
        | (Scope::Full, VerificationState::Testing | VerificationState::Cancelled, _)
        | (Scope::Full, VerificationState::Verified, Scope::Draft) => BaseChoice::On(latest.base),
        _ if latest.base == current => BaseChoice::On(latest.base),
        (Scope::Full, ..) => BaseChoice::Moved(latest),
    }
}

/// Whether a default-branch move reaches what a pull request changed.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum MoveReach {
    Disjoint,
    Reaches,
    Undecidable,
}

/// The base a ready head moves to after a default-branch advance.
///
/// Full passes carry forward only across disjoint, clean merges. Conflicting
/// bases move to `current` without carrying forward, so `start_pull` rejects
/// them.
///
/// Disjoint rejections stay waiting for the author. A full rejection that
/// the move reaches triggers a new check of the full plan. Draft rejections
/// never ran the full set, so they rerun whole. Undecidable rejections
/// re-check on the new base.
fn moved_base(
    current: &str,
    latest: Latest,
    reach: MoveReach,
    merges_cleanly: impl FnOnce() -> Result<bool>,
    carry_forward: impl FnOnce() -> Result<()>,
) -> Result<String> {
    match (latest.state, latest.scope) {
        (VerificationState::Verified, Scope::Full) => {
            if reach == MoveReach::Disjoint && merges_cleanly()? {
                carry_forward()?;
            }
            Ok(current.to_owned())
        }
        (VerificationState::Verified, Scope::Draft) => match reach {
            MoveReach::Disjoint => {
                if merges_cleanly()? {
                    carry_forward()?;
                }
                Ok(current.to_owned())
            }
            MoveReach::Reaches | MoveReach::Undecidable => Ok(current.to_owned()),
        },
        (VerificationState::Rejected, Scope::Full) => match reach {
            MoveReach::Disjoint => Ok(latest.base),
            MoveReach::Undecidable | MoveReach::Reaches => Ok(current.to_owned()),
        },
        (_, Scope::Draft) => match reach {
            MoveReach::Reaches | MoveReach::Undecidable => Ok(current.to_owned()),
            MoveReach::Disjoint => Ok(latest.base),
        },
        (VerificationState::Testing | VerificationState::Cancelled, Scope::Full) => Ok(latest.base),
    }
}

/// Judges every pull request on the base its verdict moves to. If a transient
/// error blocks one pull request, log it without overwriting GitHub status.
/// Live branches are then unknown, so return `None` and skip sweeping.
fn judge_each<P, B>(
    pulls: &[P],
    mut base_for: impl FnMut(&P) -> Result<B>,
    mut judge: impl FnMut(&P, B) -> Result<Option<LiveRef>>,
    mut on_error: impl FnMut(&P, &anyhow::Error),
) -> Result<Option<Vec<LiveRef>>> {
    let mut live = Vec::with_capacity(pulls.len());
    let mut complete = true;
    for pull in pulls {
        match base_for(pull) {
            Ok(base) => {
                if let Some(verified) = judge(pull, base)? {
                    live.push(verified);
                }
            }
            Err(error) => {
                complete = false;
                on_error(pull, &error);
            }
        }
    }
    Ok(complete.then_some(live))
}

/// A status description, marked when it speaks for a draft's narrower run.
fn scoped(scope: Scope, detail: String) -> String {
    match scope {
        Scope::Full => detail,
        Scope::Draft => format!("Draft, required and named tests only: {detail}"),
    }
}

/// Twelve hex digits, the width git itself grows to on a repository this size.
/// Shorter reads better and collides sooner; a collision here would have to
/// land between two pull-request heads checked against the same base.
fn abbreviate(sha: &str) -> &str {
    &sha[..sha.len().min(12)]
}

/// The verification branches nothing will ever name again.
///
/// A quarantine ref names a judged pair, so moving either side orphans it.
/// Base moves on main advance, and head moves on author pushes. Checking only
/// bases left nine head orphans holding slots on a single-job runner. Ready
/// pull requests also leave draft runs behind.
fn superseded_quarantine_refs<'a>(refs: &'a [String], live: &[LiveRef]) -> Vec<&'a str> {
    refs.iter()
        .map(String::as_str)
        .filter(|reference| {
            reference.starts_with("quarantine/")
                && !live
                    .iter()
                    .any(|verification| verification.names(reference))
        })
        .collect()
}

/// Cancel and drop the verification branches nothing will name again.
///
/// The bridge pushes one per try and never reads it back. The verdict lives in
/// the ledger, and `verify_pull` uses current head and base. Orphans are
/// exhaust; 197 piled up on `GitLab`. Branch deletion does not stop queued
/// pipelines, so cancellation needs its own call.
///
/// Keep unconfirmed placement refs for the next tick.
fn sweep_quarantine_refs(
    live: &[LiveRef],
    pending: &[String],
    list: impl FnOnce() -> Result<Vec<String>>,
    cancel: impl Fn(&str) -> Result<()>,
    delete: impl FnOnce(&[&str]) -> Result<()>,
) -> Result<()> {
    let listed = list();
    let remote = listed.as_deref().unwrap_or_default();
    let present = remote.iter().map(String::as_str).collect::<BTreeSet<_>>();
    for reference in superseded_quarantine_refs(pending, live) {
        if !present.contains(reference)
            && let Err(error) = cancel(reference)
        {
            warn!(reference, %error, "placement cancellation pending without a branch");
        }
    }
    let listed = listed?;
    let mut stopped = Vec::new();
    for reference in superseded_quarantine_refs(&listed, live) {
        match cancel(reference) {
            Ok(()) => stopped.push(reference),
            Err(error) if reference.starts_with("quarantine/gh/plan-") => {
                warn!(reference, %error, "retaining placement ref");
            }
            Err(error) => return Err(error),
        }
    }
    if stopped.is_empty() {
        return Ok(());
    }
    delete(&stopped)?;
    info!(
        dropped = stopped.len(),
        "verification branches nothing will name again cancelled and removed"
    );
    Ok(())
}

/// Settle a verification whose merge tree already passed in full, without a
/// pipeline. The same tree is the same code under the same CI, whichever head
/// and base produced it.
fn carry_verified_tree(
    attempt: &VerificationAttempt<'_>,
    verified: Option<String>,
    report: impl FnOnce(&str, &str, &str, Option<&str>) -> Result<()>,
    carry: impl FnOnce(&str, String) -> Result<()>,
) -> Result<bool> {
    let Some(from) = verified else {
        return Ok(false);
    };
    let detail = format!(
        "GitLab verification of {from} judged the same merge with {} {} and passed",
        attempt.config.github_branch,
        abbreviate(attempt.base_sha)
    );
    report(attempt.head_sha, "success", &detail, None)?;
    carry(&from, detail)?;
    Ok(true)
}

fn resolve_pipeline(pipeline_ids: &[u64]) -> Result<Option<u64>> {
    match pipeline_ids {
        [] => Ok(None),
        [pipeline_id] => Ok(Some(*pipeline_id)),
        _ => bail!("multiple pipelines exist for one exact verification attempt: {pipeline_ids:?}"),
    }
}

fn recover_or_create(pipeline_ids: &[u64], create: impl FnOnce() -> Result<u64>) -> Result<u64> {
    resolve_pipeline(pipeline_ids)?.map_or_else(create, Ok)
}

fn start_verification(
    attempt: &VerificationAttempt<'_>,
    pipeline_ids: &[u64],
    last_pass: Option<&str>,
    create: impl FnOnce() -> Result<u64>,
    attach: impl FnOnce(u64, u64) -> Result<()>,
    report: impl FnOnce(&str, &str, &str, Option<&str>) -> Result<()>,
    announce: impl FnOnce(u64, u64) -> Result<()>,
) -> Result<()> {
    let pipeline_id = recover_or_create(pipeline_ids, create)?;
    attach(attempt.attempt, pipeline_id)?;
    report(
        attempt.head_sha,
        "pending",
        &scoped(
            attempt.scope,
            pending_description(&attempt.config.github_branch, attempt.base_sha, last_pass),
        ),
        Some(&attempt.config.gitlab_pipeline_url(pipeline_id)),
    )?;
    announce(attempt.attempt, pipeline_id)
}

/// Starts the full GitHub run of a pull request that left draft, on its head
/// branch in the repository it lives in, bound to `pull.head_sha`. A deleted
/// head repository has no workflow left to start.
fn dispatch_ready(
    pull: &PullRequest,
    dispatch: impl FnOnce(&str, &str, &str) -> Result<()>,
) -> Result<()> {
    let Some(repository) = &pull.head_repository else {
        return Ok(());
    };
    info!(
        pull = pull.number,
        head = %pull.head_sha,
        "draft turned ready; starting its full GitHub run"
    );
    dispatch(repository, &pull.head_branch, &pull.head_sha)
}

fn reject_unmergeable(
    pull_number: u64,
    head_sha: &str,
    base_sha: &str,
    entry: &LedgerEntry,
    report: impl FnOnce(&str, &str, &str, Option<&str>) -> Result<()>,
    reject: impl FnOnce(u64, String) -> Result<()>,
) -> Result<()> {
    let detail = format!(
        "GitHub PR #{pull_number} does not merge into the verified base {base_sha}. Merge the \
         default branch into it and push; the verification runs the merge, not the head alone"
    );
    report(head_sha, "failure", &detail, None)?;
    reject(entry.attempt, detail)
}

fn report_untrusted_author(
    pull: &PullRequest,
    reason: &str,
    report: impl FnOnce(&str, &str, &str, Option<&str>) -> Result<()>,
) -> Result<()> {
    report(&pull.head_sha, "pending", reason, None)
}

fn admit_pull(
    ledger: &Ledger,
    pull: &PullRequest,
    base_sha: &str,
    dispatch: impl FnOnce(&str, &str, &str) -> Result<()>,
) -> Result<LedgerEntry> {
    if ledger.turns_ready(&pull.head_sha, base_sha, pull.scope)? {
        dispatch_ready(pull, dispatch)?;
    }
    ledger.reserve(&pull.head_sha, base_sha, pull.scope)
}

/// Keep a head whose GitHub CI failed off the GitLab hosts.
///
/// Its verdict is already red, and a GitLab run only holds a macOS slot. Stop
/// running pipelines and reopen the whole current plan so passing GitHub CI
/// resumes the same merge tree. Start no new pipeline meanwhile. Leave finished
/// pipelines to report verdicts. Returns whether the tick ends here.
fn hold_for_source(
    attempt: &VerificationAttempt<'_>,
    pipeline_id: Option<u64>,
    observe: impl FnOnce(u64) -> Result<PipelineObservation>,
    cancel: impl FnOnce(&str) -> Result<()>,
    release: impl FnOnce(u64) -> Result<()>,
    report: impl FnOnce(&str, &str, &str, Option<&str>) -> Result<()>,
) -> Result<bool> {
    if let Some(id) = pipeline_id {
        if observe(id)? != PipelineObservation::Running {
            return Ok(false);
        }
        cancel(&quarantine_ref(
            attempt.head_sha,
            attempt.base_sha,
            attempt.attempt,
            attempt.scope,
        ))?;
        release(id)?;
    }
    let detail = scoped(
        attempt.scope,
        format!(
            "GitHub CI failed on this head; GitLab verification merged with {} {} resumes once \
             it passes",
            attempt.config.github_branch,
            abbreviate(attempt.base_sha)
        ),
    );
    report(attempt.head_sha, "pending", &detail, None)?;
    Ok(true)
}

fn observed_status(
    attempt: &VerificationAttempt<'_>,
    pipeline_id: u64,
    observation: PipelineObservation,
) -> (VerificationState, &'static str, String) {
    let branch = &attempt.config.github_branch;
    let base = abbreviate(attempt.base_sha);
    match observation {
        PipelineObservation::Running => (
            VerificationState::Testing,
            "pending",
            scoped(
                attempt.scope,
                format!("GitLab pipeline {pipeline_id} retry running merged with {branch} {base}"),
            ),
        ),
        PipelineObservation::Succeeded => {
            let detail = scoped(
                attempt.scope,
                format!("GitLab pipeline {pipeline_id} passed merged with {branch} {base}"),
            );
            if attempt.ready_follows {
                (
                    VerificationState::Verified,
                    "pending",
                    format!("{detail}; the full run of the same merge follows"),
                )
            } else {
                (VerificationState::Verified, "success", detail)
            }
        }
        PipelineObservation::Cancelled => (
            VerificationState::Cancelled,
            "error",
            scoped(
                attempt.scope,
                format!(
                    "GitLab pipeline {pipeline_id} was stopped; push a new commit or retry in \
                     GitLab to verify against {branch} {base}"
                ),
            ),
        ),
        PipelineObservation::Failed(status) => {
            let github_state = if status == "failed" {
                "failure"
            } else {
                "error"
            };
            (
                VerificationState::Rejected,
                github_state,
                scoped(
                    attempt.scope,
                    format!(
                        "GitLab pipeline {pipeline_id} finished with {status} merged with {branch} \
                         {base}"
                    ),
                ),
            )
        }
        PipelineObservation::Invalid(detail) => (VerificationState::Rejected, "error", detail),
    }
}

/// One tick of a verification that already owns a pipeline.
///
/// Returns `Ok(None)` after posting and recording a state transition. Returns
/// `Ok(Some((github_state, detail)))` when state is unchanged, so callers can
/// refresh overwritten commit statuses without recording transitions.
fn observe_verification(
    attempt: &VerificationAttempt<'_>,
    pipeline_id: u64,
    previous: VerificationState,
    observe: impl FnOnce(u64) -> Result<PipelineObservation>,
    mut report: impl FnMut(&str, &str, &str, Option<&str>) -> Result<()>,
    mut finish: impl FnMut(u64, VerificationState, Option<String>) -> Result<()>,
) -> Result<Option<(&'static str, Option<String>)>> {
    let url = attempt.config.gitlab_pipeline_url(pipeline_id);
    let observation = observe(pipeline_id)?;
    let (state, github_state, detail) = observed_status(attempt, pipeline_id, observation);
    if state == previous {
        let steady_detail = (state != VerificationState::Testing).then_some(detail);
        return Ok(Some((github_state, steady_detail)));
    }
    report(attempt.head_sha, github_state, &detail, Some(&url))?;
    finish(pipeline_id, state, Some(detail))?;
    Ok(None)
}

fn fast_forward_github_import(
    github_sha: &str,
    gitlab_base_sha: &str,
    branches: Branches<'_>,
    merged_pull_request: impl FnOnce(&str) -> Result<Option<u64>>,
    refresh_heads: impl FnOnce() -> Result<(String, String)>,
    report_untrusted: impl FnOnce(&str) -> Result<()>,
    push_gitlab: impl FnOnce(&str, &str) -> Result<()>,
) -> Result<()> {
    let Some(pull_number) = merged_pull_request(github_sha)? else {
        let github_branch = branches.github;
        let detail = format!(
            "GitHub head {github_sha} is not associated with a merged pull request targeting \
             {github_branch}"
        );
        report_untrusted(&detail)?;
        bail!("{detail}");
    };

    let (current_github, current_gitlab) = refresh_heads()?;
    if current_github != github_sha || current_gitlab != gitlab_base_sha {
        bail!(
            "repository heads changed before GitHub PR #{pull_number} import; fast-forward was \
             not attempted"
        );
    }

    push_gitlab(github_sha, branches.gitlab)
}

fn require_sha(owner: &str, sha: &str) -> Result<()> {
    if !validate_sha(sha) {
        bail!("{owner} returned an invalid commit SHA: {sha:?}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::{
        cell::{Cell, RefCell},
        collections::BTreeMap,
        rc::Rc,
    };

    use anyhow::ensure;

    use super::{
        super::ledger::{DefaultBranchStatus, Repeat},
        *,
    };
    use crate::{ci::bridge::placement::tests::fixture, consts};

    fn status_config() -> BridgeConfig {
        let mut config: BridgeConfig = toml::from_str(include_str!(
            "../../../../.config/bridge/config.example.toml"
        ))
        .unwrap();
        config.github_branch = "release".into();
        config.gitlab_branch = "stable".into();
        config.gitlab_url = "https://gitlab.example/".parse().unwrap();
        config.gitlab_project_path = "team/audio".into();
        config
    }

    fn ready_pull() -> PullRequest {
        PullRequest {
            number: 7,
            head_sha: "a".repeat(40),
            head_repository: Some("fork/kithara".into()),
            head_repository_owner_id: Some(42),
            head_is_base_repository: false,
            head_branch: "feature".into(),
            scope: Scope::Full,
            author_id: 42,
            author: "fork".into(),
            tests: Ok(None),
        }
    }

    fn placement_for(pull: &PullRequest) -> Placement {
        Placement {
            pull_number: pull.number,
            branch: pull.head_branch.clone(),
            ..fixture()
        }
    }

    fn active_placement(ledger: &Ledger, placement: &Placement) -> u64 {
        let id = &placement.plan.request.identity;
        let entry = ledger.place(placement.clone()).unwrap();
        ledger
            .update_execution(&id.head, &id.base, entry.attempt, |run| {
                run.gitlab_requested = true;
                run.github_requested = true;
                run.github_run = Some(5);
            })
            .unwrap();
        entry.attempt
    }

    #[test]
    fn cancellation_intent_and_provider_progress_survive_lost_responses() {
        let directory = tempfile::tempdir().unwrap();
        let ledger = Ledger::new(directory.path()).unwrap();
        let placement = placement_for(&ready_pull());
        let id = &placement.plan.request.identity;
        let attempt = active_placement(&ledger, &placement);
        let reference = placement.reference(attempt);
        assert!(
            ledger
                .request_cancellation("quarantine/gh/plan-unknown")
                .is_err()
        );
        assert!(
            ledger
                .record_cancellation(&reference, Some(&StopReport::Terminal(vec![99])), None)
                .is_err()
        );
        assert_eq!(ledger.entry_for_ref(&reference).unwrap().pipeline_id, None);
        ledger.attach(&id.head, &id.base, attempt, 99).unwrap();
        ledger
            .record_pipeline(&reference, 99, Some(12), false)
            .unwrap();
        let seen = ledger.entry_for_ref(&reference).unwrap().execution.unwrap();
        assert_eq!(seen.gitlab_child, Some(12));
        assert!(seen.cancellation.is_none());
        ledger.restore_native(&id.head, &id.base, attempt).unwrap();
        let bridge = FakeBridge::new(Vec::new());
        verify_open_pulls_with(&bridge, &ledger, consts::CURRENT_BASE).unwrap();
        assert_eq!(*bridge.cancelled_refs.borrow(), [reference.as_str()]);
        assert!(bridge.deleted_refs.borrow().is_empty());
        ledger.request_cancellation(&reference).unwrap();
        ledger
            .record_pipeline(&reference, 99, Some(12), true)
            .unwrap();
        let reopened = Ledger::new(directory.path()).unwrap();
        assert_eq!(
            reopened.entry_for_ref(&reference).unwrap().pipeline_id,
            Some(99)
        );
        for (parent, child) in [(100, Some(12)), (99, Some(13))] {
            assert!(
                reopened
                    .record_pipeline(&reference, parent, child, true)
                    .is_err()
            );
        }
        let observed = Some(Cancellation::Observed);
        let failure = Err(anyhow::anyhow!("GitLab response lost"));
        assert!(record_provider_stops(&reopened, &reference, failure, Ok(observed)).is_err());
        let receipt = || reopened.entry_for_ref(&reference).unwrap();
        let progress = receipt().execution.unwrap();
        assert_eq!(progress.cancellation, Some(Cancellation::Requested));
        assert_eq!(progress.github_cancellation, observed);
        assert_eq!(progress.gitlab_child, Some(12));
        let stopped = Ok(StopReport::Terminal(vec![99]));
        record_provider_stops(&reopened, &reference, stopped, Ok(observed)).unwrap();
        let terminal = receipt();
        assert_eq!(terminal.state, VerificationState::Cancelled);
        assert_eq!(terminal.pipeline_id, Some(99));
        assert!(LiveRef::placement(terminal).is_none());
        assert!(reopened.pending_refs().unwrap().is_empty());
    }

    #[test]
    fn hosted_confirmation_permits_retry_when_gitlab_becomes_unreadable() {
        let directory = tempfile::tempdir().unwrap();
        let ledger = Ledger::new(directory.path()).unwrap();
        let placement = fixture();
        let id = &placement.plan.request.identity;
        let attempt = active_placement(&ledger, &placement);
        let reference = placement.reference(attempt);
        ledger.record_pipeline(&reference, 99, None, true).unwrap();
        let terminal = Ok(StopReport::Terminal(vec![99]));
        let waiting = Ok(Some(Cancellation::Requested));
        assert!(record_provider_stops(&ledger, &reference, terminal, waiting).is_err());
        assert!(ledger.retry(&id.head, &id.base).is_err());
        let lost = Err(anyhow::anyhow!("GitLab unavailable"));
        let hosted = Ok(Some(Cancellation::Observed));
        assert!(record_provider_stops(&ledger, &reference, lost, hosted).is_err());
        assert_eq!(ledger.retry(&id.head, &id.base).unwrap().attempt, 2);
    }

    #[test]
    fn placement_admission_requires_the_recorded_singleton_owner() {
        let pull = ready_pull();
        let trusted = TrustedAuthors::default();
        for ids in [vec![], vec![7], vec![8], vec![7, 8]] {
            let owners = ids.into_iter().collect();
            let mut input = JudgeInput {
                pull: &pull,
                verified_base: Some("b".repeat(40)),
                base_sha: "base",
                trusted: &trusted,
                owners: Some(&owners),
                uncertain: false,
            };
            assert_eq!(input.owns(7), owners == BTreeSet::from([7]));
            assert!(!input.owns(8));
            input.uncertain = true;
            assert!(!input.owns(7));
            input.uncertain = false;
            input.owners = None;
            assert!(!input.owns(7));
            assert!(!input.accepts_base(Scope::Full, VerificationState::Verified));
            assert!(!input.accepts_base(Scope::Full, VerificationState::Rejected));
            assert!(input.accepts_base(Scope::Full, VerificationState::Testing));
            assert!(input.accepts_base(Scope::Draft, VerificationState::Verified));
            input.verified_base = Some(input.base_sha.into());
            assert!(input.accepts_base(Scope::Full, VerificationState::Verified));
        }
    }

    #[test]
    fn a_draft_that_turns_ready_dispatches_its_head_branch_once() {
        let pull = ready_pull();
        let mut dispatched = Vec::new();

        dispatch_ready(&pull, |repository, branch, expected_sha| {
            dispatched.push((
                repository.to_owned(),
                branch.to_owned(),
                expected_sha.to_owned(),
            ));
            Ok(())
        })
        .unwrap();

        assert_eq!(
            dispatched,
            [(
                "fork/kithara".to_owned(),
                "feature".to_owned(),
                pull.head_sha.clone(),
            )]
        );
        let gone = PullRequest {
            head_repository: None,
            ..pull
        };
        dispatch_ready(&gone, |_, _, _| panic!("a deleted fork has no workflow")).unwrap();
    }

    #[test]
    fn pending_without_an_older_pass_names_the_branch_and_abbreviated_base() {
        assert_eq!(
            pending_description("release", consts::STATUS_BASE, None),
            "GitLab verification of the merge with release 0123456789ab running"
        );
    }

    #[test]
    fn pending_after_an_older_pass_explains_the_moved_base_and_merge_risk() {
        assert_eq!(
            pending_description(
                "release",
                consts::STATUS_BASE,
                Some(consts::STATUS_OLD_BASE)
            ),
            "Merging now is at risk: release moved to 0123456789ab after the pass on 89abcdef0123; re-checking the merge"
        );
    }

    fn assert_start_verification_reports(last_pass: Option<&str>, expected_description: &str) {
        for (label, discovered) in [
            ("start new pipeline", &[][..]),
            ("recover existing pipeline", &[42][..]),
        ] {
            let reports = RefCell::new(Vec::new());
            start_verification(
                &VerificationAttempt {
                    head_sha: "head",
                    base_sha: consts::STATUS_BASE,
                    attempt: 1,
                    scope: Scope::Full,
                    config: &status_config(),
                    ready_follows: false,
                },
                discovered,
                last_pass,
                || {
                    assert!(discovered.is_empty(), "{label}");
                    Ok(42)
                },
                |attempt, id| {
                    assert_eq!((attempt, id), (1, 42), "{label}");
                    Ok(())
                },
                |sha, state, description, url| {
                    reports.borrow_mut().push((
                        sha.to_owned(),
                        state.to_owned(),
                        description.to_owned(),
                        url.map(str::to_owned),
                    ));
                    Ok(())
                },
                |attempt, id| {
                    assert_eq!((attempt, id), (1, 42), "{label}");
                    Ok(())
                },
            )
            .unwrap();

            assert_eq!(
                *reports.borrow(),
                [(
                    "head".into(),
                    "pending".into(),
                    expected_description.into(),
                    Some(consts::STATUS_URL.into()),
                )],
                "{label}",
            );
        }
    }

    #[test]
    fn starting_or_recovering_a_pipeline_reports_the_current_merge_base_and_url() {
        assert_start_verification_reports(
            None,
            "GitLab verification of the merge with release 0123456789ab running",
        );
    }

    #[test]
    fn starting_or_recovering_a_pipeline_reports_the_older_pass_and_merge_risk() {
        assert_start_verification_reports(
            Some(consts::STATUS_OLD_BASE),
            "Merging now is at risk: release moved to 0123456789ab after the pass on 89abcdef0123; re-checking the merge",
        );
    }

    fn observed_pr_reports(
        observation: PipelineObservation,
    ) -> Vec<(String, String, String, Option<String>)> {
        let mut reports = Vec::new();
        observe_verification(
            &VerificationAttempt {
                head_sha: "head",
                base_sha: consts::STATUS_BASE,
                attempt: 1,
                scope: Scope::Full,
                config: &status_config(),
                ready_follows: false,
            },
            42,
            VerificationState::Testing,
            |_| Ok(observation),
            |sha, state, description, url| {
                reports.push((
                    sha.to_owned(),
                    state.to_owned(),
                    description.to_owned(),
                    url.map(str::to_owned),
                ));
                Ok(())
            },
            |_, _, _| Ok(()),
        )
        .unwrap();
        reports
    }

    #[test]
    fn a_pr_pass_names_the_merge_base_and_links_the_pipeline() {
        assert_eq!(
            observed_pr_reports(PipelineObservation::Succeeded),
            [(
                "head".into(),
                "success".into(),
                "GitLab pipeline 42 passed merged with release 0123456789ab".into(),
                Some(consts::STATUS_URL.into()),
            )]
        );
    }

    #[test]
    fn a_pr_failure_names_the_merge_base_and_links_the_pipeline() {
        assert_eq!(
            observed_pr_reports(PipelineObservation::Failed("failed".into())),
            [(
                "head".into(),
                "failure".into(),
                "GitLab pipeline 42 finished with failed merged with release 0123456789ab".into(),
                Some(consts::STATUS_URL.into()),
            )]
        );
    }

    #[test]
    fn other_terminal_pr_statuses_remain_errors_and_name_the_merge_base() {
        for status in ["skipped", "manual"] {
            assert_eq!(
                observed_pr_reports(PipelineObservation::Failed(status.into())),
                [(
                    "head".into(),
                    "error".into(),
                    format!(
                        "GitLab pipeline 42 finished with {status} merged with release 0123456789ab"
                    ),
                    Some(consts::STATUS_URL.into()),
                )]
            );
        }
    }

    #[test]
    fn a_stopped_pr_pipeline_reports_error_and_waits_for_new_head_or_retry() {
        assert_eq!(
            observed_pr_reports(PipelineObservation::Cancelled),
            [(
                "head".into(),
                "error".into(),
                "GitLab pipeline 42 was stopped; push a new commit or retry in GitLab to verify against release 0123456789ab".into(),
                Some(consts::STATUS_URL.into()),
            )]
        );
    }

    #[test]
    fn invalid_pr_proof_preserves_the_detail_and_links_the_pipeline() {
        assert_eq!(
            observed_pr_reports(PipelineObservation::Invalid("missing child".into())),
            [(
                "head".into(),
                "error".into(),
                "missing child".into(),
                Some(consts::STATUS_URL.into()),
            )]
        );
    }

    #[derive(Debug, Eq, PartialEq)]
    enum DefaultBranchAction {
        Pipeline(String),
        Observe(u64),
        Report(String, String, String, Option<String>),
    }

    fn default_branch_actions(
        head: &str,
        config: &BridgeConfig,
        ledger: &Ledger,
        pipeline: Option<u64>,
        mut observe: impl FnMut(u64) -> Result<PipelineObservation>,
    ) -> Result<Vec<DefaultBranchAction>> {
        let actions = RefCell::new(Vec::new());
        report_default_branch(
            head,
            config,
            ledger,
            |sha| {
                actions
                    .borrow_mut()
                    .push(DefaultBranchAction::Pipeline(sha.into()));
                Ok(pipeline)
            },
            |id| {
                actions.borrow_mut().push(DefaultBranchAction::Observe(id));
                observe(id)
            },
            |sha, state, description, url| {
                actions.borrow_mut().push(DefaultBranchAction::Report(
                    sha.into(),
                    state.into(),
                    description.into(),
                    url.map(str::to_owned),
                ));
                Ok(())
            },
        )?;
        Ok(actions.into_inner())
    }

    #[test]
    fn default_branch_verdicts_map_each_observation_with_its_url() {
        let config = status_config();
        let pipeline_id = 42;
        let gitlab_branch = &config.gitlab_branch;
        for (observation, state, description) in [
            (
                PipelineObservation::Failed("failed".into()),
                "failure",
                format!("GitLab pipeline {pipeline_id} on {gitlab_branch} finished with failed"),
            ),
            (
                PipelineObservation::Failed("skipped".into()),
                "error",
                format!("GitLab pipeline {pipeline_id} on {gitlab_branch} finished with skipped"),
            ),
            (
                PipelineObservation::Cancelled,
                "error",
                format!("GitLab pipeline {pipeline_id} on {gitlab_branch} was stopped"),
            ),
            (
                PipelineObservation::Invalid("missing child".into()),
                "error",
                "missing child".into(),
            ),
        ] {
            let directory = tempfile::tempdir().unwrap();
            let ledger = Ledger::new(directory.path()).unwrap();
            assert_eq!(
                default_branch_actions("a", &config, &ledger, Some(pipeline_id), |_| {
                    Ok(observation.clone())
                })
                .unwrap(),
                [
                    DefaultBranchAction::Pipeline("a".into()),
                    DefaultBranchAction::Observe(pipeline_id),
                    DefaultBranchAction::Report(
                        "a".into(),
                        state.into(),
                        description,
                        Some(config.gitlab_pipeline_url(pipeline_id)),
                    ),
                ]
            );
        }
    }

    #[test]
    fn a_running_head_is_posted_once() {
        let directory = tempfile::tempdir().unwrap();
        let ledger = Ledger::new(directory.path()).unwrap();
        let config = status_config();
        let mut actions = Vec::new();
        for _ in 0..2 {
            actions.extend(
                default_branch_actions("a", &config, &ledger, Some(1), |_| {
                    Ok(PipelineObservation::Running)
                })
                .unwrap(),
            );
        }

        assert_eq!(
            actions,
            [
                DefaultBranchAction::Pipeline("a".into()),
                DefaultBranchAction::Observe(1),
                DefaultBranchAction::Report(
                    "a".into(),
                    "pending".into(),
                    "GitLab pipeline 1 on stable running".into(),
                    Some(config.gitlab_pipeline_url(1)),
                ),
                DefaultBranchAction::Pipeline("a".into()),
                DefaultBranchAction::Observe(1),
            ]
        );
    }

    #[test]
    fn a_head_verdict_follows_its_pending() {
        let directory = tempfile::tempdir().unwrap();
        let ledger = Ledger::new(directory.path()).unwrap();
        let config = status_config();
        let mut actions = default_branch_actions("a", &config, &ledger, Some(1), |_| {
            Ok(PipelineObservation::Running)
        })
        .unwrap();
        actions.extend(
            default_branch_actions("a", &config, &ledger, Some(1), |_| {
                Ok(PipelineObservation::Succeeded)
            })
            .unwrap(),
        );

        assert_eq!(
            actions,
            [
                DefaultBranchAction::Pipeline("a".into()),
                DefaultBranchAction::Observe(1),
                DefaultBranchAction::Report(
                    "a".into(),
                    "pending".into(),
                    "GitLab pipeline 1 on stable running".into(),
                    Some(config.gitlab_pipeline_url(1)),
                ),
                DefaultBranchAction::Pipeline("a".into()),
                DefaultBranchAction::Observe(1),
                DefaultBranchAction::Report(
                    "a".into(),
                    "success".into(),
                    "GitLab pipeline 1 on stable passed".into(),
                    Some(config.gitlab_pipeline_url(1)),
                ),
            ]
        );
        assert_eq!(
            ledger.default_branch_statuses().unwrap(),
            BTreeMap::from([(
                "a".into(),
                DefaultBranchStatus {
                    pipeline_id: 1,
                    state: "success".into(),
                    description: "GitLab pipeline 1 on stable passed".into(),
                },
            )])
        );
    }

    #[test]
    fn a_commit_that_stopped_being_the_head_still_gets_its_verdict() {
        let directory = tempfile::tempdir().unwrap();
        let ledger = Ledger::new(directory.path()).unwrap();
        let config = status_config();
        default_branch_actions("a", &config, &ledger, Some(1), |_| {
            Ok(PipelineObservation::Running)
        })
        .unwrap();
        let actions = default_branch_actions("b", &config, &ledger, Some(2), |id| {
            Ok(if id == 1 {
                PipelineObservation::Failed("failed".into())
            } else {
                PipelineObservation::Running
            })
        })
        .unwrap();

        assert_eq!(
            actions,
            [
                DefaultBranchAction::Pipeline("b".into()),
                DefaultBranchAction::Observe(1),
                DefaultBranchAction::Report(
                    "a".into(),
                    "failure".into(),
                    "GitLab pipeline 1 on stable finished with failed".into(),
                    Some(config.gitlab_pipeline_url(1)),
                ),
                DefaultBranchAction::Observe(2),
                DefaultBranchAction::Report(
                    "b".into(),
                    "pending".into(),
                    "GitLab pipeline 2 on stable running".into(),
                    Some(config.gitlab_pipeline_url(2)),
                ),
            ]
        );
    }

    #[test]
    fn a_settled_commit_off_the_head_is_forgotten_unobserved() {
        let directory = tempfile::tempdir().unwrap();
        let ledger = Ledger::new(directory.path()).unwrap();
        let config = status_config();
        default_branch_actions("a", &config, &ledger, Some(1), |_| {
            Ok(PipelineObservation::Running)
        })
        .unwrap();
        default_branch_actions("b", &config, &ledger, Some(2), |id| {
            Ok(if id == 1 {
                PipelineObservation::Failed("failed".into())
            } else {
                PipelineObservation::Running
            })
        })
        .unwrap();
        let actions = default_branch_actions("b", &config, &ledger, Some(2), |_| {
            Ok(PipelineObservation::Running)
        })
        .unwrap();

        assert_eq!(
            actions,
            [
                DefaultBranchAction::Pipeline("b".into()),
                DefaultBranchAction::Observe(2),
            ]
        );
        assert_eq!(
            ledger.default_branch_statuses().unwrap(),
            BTreeMap::from([(
                "b".into(),
                DefaultBranchStatus {
                    pipeline_id: 2,
                    state: "pending".into(),
                    description: "GitLab pipeline 2 on stable running".into(),
                },
            )])
        );
    }

    #[test]
    fn a_new_pipeline_on_the_same_head_is_posted_again() {
        let directory = tempfile::tempdir().unwrap();
        let ledger = Ledger::new(directory.path()).unwrap();
        let config = status_config();
        let mut actions = Vec::new();
        for pipeline_id in [1, 2] {
            actions.extend(
                default_branch_actions("a", &config, &ledger, Some(pipeline_id), |_| {
                    Ok(PipelineObservation::Running)
                })
                .unwrap(),
            );
        }

        assert_eq!(
            actions,
            [
                DefaultBranchAction::Pipeline("a".into()),
                DefaultBranchAction::Observe(1),
                DefaultBranchAction::Report(
                    "a".into(),
                    "pending".into(),
                    "GitLab pipeline 1 on stable running".into(),
                    Some(config.gitlab_pipeline_url(1)),
                ),
                DefaultBranchAction::Pipeline("a".into()),
                DefaultBranchAction::Observe(2),
                DefaultBranchAction::Report(
                    "a".into(),
                    "pending".into(),
                    "GitLab pipeline 2 on stable running".into(),
                    Some(config.gitlab_pipeline_url(2)),
                ),
            ]
        );
        assert_eq!(
            ledger.default_branch_statuses().unwrap().get("a"),
            Some(&DefaultBranchStatus {
                pipeline_id: 2,
                state: "pending".into(),
                description: "GitLab pipeline 2 on stable running".into(),
            })
        );
    }

    #[test]
    fn one_broken_commit_does_not_hide_the_head() {
        let directory = tempfile::tempdir().unwrap();
        let ledger = Ledger::new(directory.path()).unwrap();
        let config = status_config();
        let pending = DefaultBranchStatus {
            pipeline_id: 1,
            state: "pending".into(),
            description: "GitLab pipeline 1 on stable running".into(),
        };
        ledger.record_default_branch("a", pending.clone()).unwrap();
        let result = default_branch_actions("b", &config, &ledger, Some(2), |id| {
            if id == 1 {
                bail!("old pipeline observation failed");
            }
            Ok(PipelineObservation::Succeeded)
        });

        assert!(result.is_ok());
        assert_eq!(
            result.unwrap(),
            [
                DefaultBranchAction::Pipeline("b".into()),
                DefaultBranchAction::Observe(1),
                DefaultBranchAction::Observe(2),
                DefaultBranchAction::Report(
                    "b".into(),
                    "success".into(),
                    "GitLab pipeline 2 on stable passed".into(),
                    Some(config.gitlab_pipeline_url(2)),
                ),
            ]
        );
        assert_eq!(
            ledger.default_branch_statuses().unwrap().get("a"),
            Some(&pending)
        );
    }

    #[test]
    fn a_lost_default_status_response_keeps_ownership_without_confirming_publication() {
        let directory = tempfile::tempdir().unwrap();
        let ledger = Ledger::new(directory.path()).unwrap();
        let config = status_config();
        let result = settle_default_branch_commit(
            "head",
            1,
            &config,
            &ledger,
            None,
            &mut |_| Ok(PipelineObservation::Succeeded),
            &mut |_, _, _, _| {
                assert!(ledger.owns_default_context("head", "new").unwrap());
                bail!("accepted POST response lost")
            },
        );
        assert!(result.is_err());
        let reopened = Ledger::new(directory.path()).unwrap();
        assert!(reopened.owns_default_context("head", "new").unwrap());
        assert!(reopened.default_branch_statuses().unwrap().is_empty());
        default_branch_actions("new", &config, &reopened, Some(2), |_| {
            Ok(PipelineObservation::Succeeded)
        })
        .unwrap();
        assert!(reopened.owns_default_context("head", "new").unwrap());
    }

    #[test]
    fn no_pipeline_and_nothing_posted_does_nothing() {
        let directory = tempfile::tempdir().unwrap();
        let ledger = Ledger::new(directory.path()).unwrap();
        assert_eq!(
            default_branch_actions("a", &status_config(), &ledger, None, |_| {
                Ok(PipelineObservation::Running)
            })
            .unwrap(),
            [DefaultBranchAction::Pipeline("a".into())]
        );
    }

    #[test]
    fn a_default_branch_reporting_error_still_runs_pull_verification_on_the_same_tick() {
        let actions = RefCell::new(Vec::new());
        let result = reconcile_main_first(
            || Ok(Some("base".into())),
            |base| {
                assert_eq!(base, "base");
                actions.borrow_mut().push("default");
                bail!("temporary default-branch API error")
            },
            |base| {
                assert_eq!(base, "base");
                actions.borrow_mut().push("pulls");
                Ok(())
            },
        );
        assert!(result.is_ok());
        assert_eq!(*actions.borrow(), ["default", "pulls"]);
    }

    #[derive(Debug, Eq, PartialEq)]
    enum ImportAction {
        CheckProvenance,
        RefreshHeads,
        Push(String),
    }

    #[derive(Debug, Eq, PartialEq)]
    enum VerificationAction {
        Create,
        Attach(u64, u64),
        Announce(u64, u64),
        Observe(u64),
        Report(String, String),
        Finish(VerificationState),
        Release(u64),
        Reject(u64),
        Cancel(String),
    }

    #[test]
    fn main_reconciliation_precedes_verification_and_fast_forward_skips_it() {
        let actions = RefCell::new(Vec::new());
        reconcile_main_first(
            || {
                actions.borrow_mut().push("main");
                Ok(None)
            },
            |_| panic!("a fast-forward tick must not report the default branch"),
            |_| {
                actions.borrow_mut().push("verification");
                Ok(())
            },
        )
        .unwrap();

        assert_eq!(*actions.borrow(), ["main"]);
    }

    #[test]
    fn equal_main_runs_verification_after_reconciliation() {
        let actions = RefCell::new(Vec::new());
        reconcile_main_first(
            || {
                actions.borrow_mut().push("main");
                Ok(Some("base".into()))
            },
            |_| Ok(()),
            |base| {
                assert_eq!(base, "base");
                actions.borrow_mut().push("verification");
                Ok(())
            },
        )
        .unwrap();

        assert_eq!(*actions.borrow(), ["main", "verification"]);
    }

    #[test]
    fn verifier_errors_do_not_fail_completed_main_reconciliation() {
        reconcile_main_first(
            || Ok(Some("base".into())),
            |_| Ok(()),
            |_| bail!("transient GitHub error"),
        )
        .unwrap();
    }

    #[test]
    fn one_state_directory_serializes_all_reconciliation_keys() {
        let directory = tempfile::tempdir().unwrap();
        let first = ReconcileLock::acquire(directory.path()).unwrap();

        assert!(
            ReconcileLock::try_acquire(directory.path())
                .unwrap()
                .is_none()
        );
        drop(first);
        assert!(
            ReconcileLock::try_acquire(directory.path())
                .unwrap()
                .is_some()
        );
    }

    #[test]
    fn operator_readmission_locks_before_resolving_the_synchronized_base() {
        let directory = tempfile::tempdir().unwrap();
        let ledger = Ledger::new(directory.path()).unwrap();
        ledger
            .reserve(consts::PULL_HEAD, consts::OLDER_BASE, Scope::Full)
            .unwrap();
        ledger
            .attach(consts::PULL_HEAD, consts::OLDER_BASE, 1, 42)
            .unwrap();
        ledger
            .finish(
                consts::PULL_HEAD,
                consts::OLDER_BASE,
                1,
                42,
                VerificationState::Cancelled,
                None,
            )
            .unwrap();
        let admitted = readmit_on_current_base(
            directory.path(),
            consts::PULL_HEAD,
            consts::CURRENT_BASE,
            || {
                assert!(ReconcileLock::try_acquire(directory.path())?.is_none());
                Ok((consts::CURRENT_BASE.into(), consts::CURRENT_BASE.into()))
            },
        )
        .unwrap();
        assert_eq!(admitted.state, VerificationState::Testing);
        assert_eq!(admitted.pipeline_id, None);
        assert!(
            ReconcileLock::try_acquire(directory.path())
                .unwrap()
                .is_some()
        );
    }

    #[test]
    fn operator_readmission_rejects_stale_unsynchronized_and_unreadable_bases_without_writing() {
        let directory = tempfile::tempdir().unwrap();
        let ledger = Ledger::new(directory.path()).unwrap();
        ledger
            .reserve(consts::PULL_HEAD, consts::OLDER_BASE, Scope::Full)
            .unwrap();
        let before = fs::read(directory.path().join("verification-ledger.json")).unwrap();
        for (expected, github, gitlab) in [
            (
                consts::OLDER_BASE,
                consts::CURRENT_BASE,
                consts::CURRENT_BASE,
            ),
            (
                consts::CURRENT_BASE,
                consts::CURRENT_BASE,
                consts::OLDER_BASE,
            ),
            (consts::CURRENT_BASE, "invalid", "invalid"),
        ] {
            assert!(
                readmit_on_current_base(directory.path(), consts::PULL_HEAD, expected, || Ok((
                    github.into(),
                    gitlab.into()
                )))
                .is_err()
            );
            assert_eq!(
                fs::read(directory.path().join("verification-ledger.json")).unwrap(),
                before
            );
        }
        assert!(
            readmit_on_current_base(
                directory.path(),
                consts::PULL_HEAD,
                consts::CURRENT_BASE,
                || bail!("HTTP 403")
            )
            .is_err()
        );
        assert_eq!(
            fs::read(directory.path().join("verification-ledger.json")).unwrap(),
            before
        );
    }

    #[test]
    fn a_new_verification_attaches_then_posts_to_exact_head_without_observing() {
        let head = "0123456789abcdef0123456789abcdef01234567";
        let actions = RefCell::new(Vec::new());
        start_verification(
            &VerificationAttempt {
                head_sha: head,
                base_sha: "base",
                attempt: 3,
                scope: Scope::Full,
                config: &status_config(),
                ready_follows: false,
            },
            &[],
            None,
            || {
                actions.borrow_mut().push(VerificationAction::Create);
                Ok(42)
            },
            |attempt, id| {
                actions
                    .borrow_mut()
                    .push(VerificationAction::Attach(attempt, id));
                Ok(())
            },
            |sha, state, _, _| {
                assert_eq!(sha, head);
                actions
                    .borrow_mut()
                    .push(VerificationAction::Report(sha.into(), state.into()));
                Ok(())
            },
            |attempt, id| {
                actions
                    .borrow_mut()
                    .push(VerificationAction::Announce(attempt, id));
                Ok(())
            },
        )
        .unwrap();

        assert_eq!(
            *actions.borrow(),
            [
                VerificationAction::Create,
                VerificationAction::Attach(3, 42),
                VerificationAction::Report(head.into(), "pending".into()),
                VerificationAction::Announce(3, 42),
            ]
        );
    }

    #[test]
    fn one_later_tick_observes_once_and_running_keeps_testing() {
        let calls = RefCell::new(0);
        observe_verification(
            &VerificationAttempt {
                head_sha: "head",
                base_sha: "base",
                attempt: 1,
                scope: Scope::Full,
                config: &status_config(),
                ready_follows: false,
            },
            42,
            VerificationState::Testing,
            |id| {
                assert_eq!(id, 42);
                *calls.borrow_mut() += 1;
                Ok(PipelineObservation::Running)
            },
            |_, _, _, _| panic!("running is not a new commit-status transition"),
            |_, _, _| panic!("running must stay Testing"),
        )
        .unwrap();
        assert_eq!(*calls.borrow(), 1);
    }

    #[test]
    fn job_retry_statuses_follow_the_same_pipeline_and_do_not_repeat_reports() {
        let directory = tempfile::tempdir().unwrap();
        let ledger = Ledger::new(directory.path()).unwrap();
        let config = status_config();
        ledger.reserve("head", "base", Scope::Full).unwrap();
        ledger.attach("head", "base", 1, 42).unwrap();
        ledger.announce("head", "base", 1, 42).unwrap();
        let mut reports = Vec::new();
        for observation in [
            PipelineObservation::Failed("failed".into()),
            PipelineObservation::Failed("failed".into()),
            PipelineObservation::Running,
            PipelineObservation::Running,
            PipelineObservation::Succeeded,
            PipelineObservation::Succeeded,
            PipelineObservation::Running,
            PipelineObservation::Failed("failed".into()),
            PipelineObservation::Succeeded,
        ] {
            let entry = ledger.get("head", "base").unwrap().unwrap();
            observe_verification(
                &VerificationAttempt {
                    head_sha: "head",
                    base_sha: "base",
                    attempt: entry.attempt,
                    scope: entry.scope,
                    config: &config,
                    ready_follows: false,
                },
                42,
                entry.state,
                |_| Ok(observation),
                |sha, state, _, url| {
                    assert_eq!(sha, "head");
                    assert_eq!(url, Some(config.gitlab_pipeline_url(42).as_str()));
                    reports.push(state.to_owned());
                    Ok(())
                },
                |id, state, detail| ledger.finish("head", "base", 1, id, state, detail),
            )
            .unwrap();
        }
        assert_eq!(
            reports,
            [
                "failure", "pending", "success", "pending", "failure", "success"
            ]
        );
        let entry = ledger.get("head", "base").unwrap().unwrap();
        assert_eq!(entry.state, VerificationState::Verified);
        assert_eq!(entry.pipeline_id, Some(42));
        assert_eq!(entry.attempt, 1);
    }

    /// A draft's pass posts success before recording, unless the pull request
    /// turned ready. Then the full run still follows, so the pull request is
    /// never green on the narrower draft run.
    #[test]
    fn success_is_posted_before_verified() {
        for (ready_follows, github_state) in [(false, "success"), (true, "pending")] {
            let actions = RefCell::new(Vec::new());
            observe_verification(
                &VerificationAttempt {
                    head_sha: "head",
                    base_sha: "base",
                    attempt: 1,
                    scope: Scope::Full,
                    config: &status_config(),
                    ready_follows,
                },
                42,
                VerificationState::Testing,
                |id| {
                    actions.borrow_mut().push(VerificationAction::Observe(id));
                    Ok(PipelineObservation::Succeeded)
                },
                |sha, state, _, _| {
                    actions
                        .borrow_mut()
                        .push(VerificationAction::Report(sha.into(), state.into()));
                    Ok(())
                },
                |_, state, _| {
                    actions.borrow_mut().push(VerificationAction::Finish(state));
                    Ok(())
                },
            )
            .unwrap();

            assert_eq!(
                *actions.borrow(),
                [
                    VerificationAction::Observe(42),
                    VerificationAction::Report("head".into(), github_state.into()),
                    VerificationAction::Finish(VerificationState::Verified),
                ],
                "ready follows: {ready_follows}"
            );
        }
    }

    /// A rebased head whose merge equals one already checked is the same code
    /// under the same CI: it passes without a pipeline, and only then.
    #[test]
    fn a_verified_merge_tree_is_carried_without_a_pipeline() {
        let config = status_config();
        let attempt = VerificationAttempt {
            head_sha: "head",
            base_sha: "base",
            attempt: 1,
            scope: Scope::Full,
            config: &config,
            ready_follows: false,
        };
        let actions = RefCell::new(Vec::new());

        assert!(
            !carry_verified_tree(
                &attempt,
                None,
                |_, _, _, _| panic!("an unverified tree reports nothing"),
                |_, _| panic!("an unverified tree carries nothing"),
            )
            .unwrap()
        );
        assert!(
            carry_verified_tree(
                &attempt,
                Some("other:base".into()),
                |sha, state, _, url| {
                    assert_eq!(url, None);
                    actions
                        .borrow_mut()
                        .push(VerificationAction::Report(sha.into(), state.into()));
                    Ok(())
                },
                |from, _| {
                    assert_eq!(from, "other:base");
                    actions
                        .borrow_mut()
                        .push(VerificationAction::Finish(VerificationState::Verified));
                    Ok(())
                },
            )
            .unwrap()
        );
        assert_eq!(
            *actions.borrow(),
            [
                VerificationAction::Report("head".into(), "success".into()),
                VerificationAction::Finish(VerificationState::Verified),
            ]
        );
    }

    #[test]
    fn failed_and_invalid_proof_post_a_verdict_before_rejection() {
        for (observation, github_state) in [
            (PipelineObservation::Failed("failed".into()), "failure"),
            (
                PipelineObservation::Invalid("missing child".into()),
                "error",
            ),
        ] {
            let actions = RefCell::new(Vec::new());
            observe_verification(
                &VerificationAttempt {
                    head_sha: "head",
                    base_sha: "base",
                    attempt: 1,
                    scope: Scope::Full,
                    config: &status_config(),
                    ready_follows: false,
                },
                42,
                VerificationState::Testing,
                |_| Ok(observation.clone()),
                |_, state, _, _| {
                    actions
                        .borrow_mut()
                        .push(VerificationAction::Report("head".into(), state.into()));
                    Ok(())
                },
                |_, state, _| {
                    actions.borrow_mut().push(VerificationAction::Finish(state));
                    Ok(())
                },
            )
            .unwrap();
            assert_eq!(
                *actions.borrow(),
                [
                    VerificationAction::Report("head".into(), github_state.into()),
                    VerificationAction::Finish(VerificationState::Rejected),
                ]
            );
        }
    }

    #[test]
    fn a_cancelled_pipeline_stays_cancelled_until_new_head_or_retry() {
        let directory = tempfile::tempdir().unwrap();
        let ledger = Ledger::new(directory.path()).unwrap();
        let config = status_config();
        ledger
            .reserve("head-1", consts::OLDER_BASE, Scope::Full)
            .unwrap();
        ledger.attach("head-1", consts::OLDER_BASE, 1, 42).unwrap();
        ledger
            .announce("head-1", consts::OLDER_BASE, 1, 42)
            .unwrap();

        let mut reports = Vec::new();
        for _ in 0..2 {
            let entry = ledger.get("head-1", consts::OLDER_BASE).unwrap().unwrap();
            observe_verification(
                &VerificationAttempt {
                    head_sha: "head-1",
                    base_sha: consts::OLDER_BASE,
                    attempt: entry.attempt,
                    scope: entry.scope,
                    config: &config,
                    ready_follows: false,
                },
                42,
                entry.state,
                |_| Ok(PipelineObservation::Cancelled),
                |sha, state, _, _| {
                    reports.push((sha.to_owned(), state.to_owned()));
                    Ok(())
                },
                |id, state, detail| {
                    ledger.finish("head-1", consts::OLDER_BASE, 1, id, state, detail)
                },
            )
            .unwrap();
        }
        assert_eq!(reports, [("head-1".into(), "error".into())]);
        let cancelled = ledger.get("head-1", consts::OLDER_BASE).unwrap().unwrap();
        assert_eq!(cancelled.state, VerificationState::Cancelled);
        assert_eq!(cancelled.attempt, 1);
        assert_eq!(cancelled.pipeline_id, Some(42));
        assert_eq!(
            verification_base(
                Scope::Full,
                ledger.latest_base("head-1").unwrap(),
                consts::CURRENT_BASE
            ),
            BaseChoice::On(consts::OLDER_BASE.to_owned()),
            "a cancelled head must not spawn a new pipeline when main advances"
        );

        let next_head = ledger
            .reserve("head-2", consts::CURRENT_BASE, Scope::Full)
            .unwrap();
        assert_eq!(next_head.state, VerificationState::Testing);
        assert_eq!(next_head.attempt, 1);
        assert_eq!(next_head.pipeline_id, None);

        let retried = ledger.retry("head-1", consts::OLDER_BASE).unwrap();
        assert_eq!(retried.state, VerificationState::Testing);
        assert_eq!(retried.attempt, 2);
        assert_eq!(retried.pipeline_id, None);
    }

    #[test]
    fn a_readmitted_head_stays_blocked_while_github_ci_is_failed() {
        let directory = tempfile::tempdir().unwrap();
        let ledger = Ledger::new(directory.path()).unwrap();
        let head = consts::PULL_HEAD;
        ledger
            .reserve(head, consts::OLDER_BASE, Scope::Full)
            .unwrap();
        ledger.attach(head, consts::OLDER_BASE, 1, 42).unwrap();
        ledger
            .finish(
                head,
                consts::OLDER_BASE,
                1,
                42,
                VerificationState::Cancelled,
                Some("stopped".into()),
            )
            .unwrap();
        ledger.readmit(head, consts::CURRENT_BASE).unwrap();
        let bridge = FakeBridge::new(vec![super::super::command::TrustedAuthorValue::Id(1001)]);
        *bridge.pulls.borrow_mut() = vec![pull_with(
            1,
            head,
            1001,
            "trusted",
            Some("trusted/kithara"),
            Some(1001),
            false,
        )];
        bridge.source_failed.set(true);

        verify_open_pulls_with(&bridge, &ledger, consts::CURRENT_BASE).unwrap();

        assert!(bridge.created_pipelines.borrow().is_empty());
        let waiting = ledger.get(head, consts::CURRENT_BASE).unwrap().unwrap();
        assert_eq!(waiting.state, VerificationState::Testing);
        assert_eq!(waiting.pipeline_id, None);
        let receipt = ledger.get(head, consts::OLDER_BASE).unwrap().unwrap();
        assert_eq!(receipt.state, VerificationState::Cancelled);
        assert_eq!(receipt.pipeline_id, Some(42));
        let (state, detail, _) = bridge.statuses.borrow()[head].clone();
        assert_eq!(state, "pending");
        assert!(detail.contains("GitHub CI failed"), "{detail}");

        bridge.source_failed.set(false);
        verify_open_pulls_with(&bridge, &ledger, consts::CURRENT_BASE).unwrap();
        assert_eq!(
            bridge.created_pipelines.borrow().as_slice(),
            [(
                quarantine_ref(head, consts::CURRENT_BASE, 1, Scope::Full),
                head.to_owned(),
                consts::CURRENT_BASE.to_owned(),
            )]
            .as_slice()
        );
        let started = ledger.get(head, consts::CURRENT_BASE).unwrap().unwrap();
        assert_eq!(started.state, VerificationState::Testing);
        assert_ne!(started.state, VerificationState::Verified);
        assert_eq!(
            ledger.get(head, consts::OLDER_BASE).unwrap().unwrap().state,
            VerificationState::Cancelled
        );
    }

    fn held(
        pipeline_id: Option<u64>,
        observation: PipelineObservation,
    ) -> (bool, Vec<VerificationAction>) {
        let actions = RefCell::new(Vec::new());
        let ends = hold_for_source(
            &VerificationAttempt {
                head_sha: "head",
                base_sha: "base",
                attempt: 1,
                scope: Scope::Full,
                config: &status_config(),
                ready_follows: false,
            },
            pipeline_id,
            |id| {
                actions.borrow_mut().push(VerificationAction::Observe(id));
                Ok(observation)
            },
            |reference| {
                actions
                    .borrow_mut()
                    .push(VerificationAction::Cancel(reference.into()));
                Ok(())
            },
            |id| {
                actions.borrow_mut().push(VerificationAction::Release(id));
                Ok(())
            },
            |sha, state, _, _| {
                actions
                    .borrow_mut()
                    .push(VerificationAction::Report(sha.into(), state.into()));
                Ok(())
            },
        )
        .unwrap();
        (ends, actions.into_inner())
    }

    /// A head whose GitHub CI is red keeps no macOS slot: its running GitLab
    /// run is stopped and released with what it had not passed.
    #[test]
    fn a_red_github_ci_stops_the_running_verification() {
        assert_eq!(
            held(Some(42), PipelineObservation::Running),
            (
                true,
                vec![
                    VerificationAction::Observe(42),
                    VerificationAction::Cancel(quarantine_ref("head", "base", 1, Scope::Full)),
                    VerificationAction::Release(42),
                    VerificationAction::Report("head".into(), "pending".into()),
                ]
            )
        );
    }

    /// Pipeline 2338577 was stopped by hand on a head whose GitHub CI had
    /// failed, and the bridge opened try 2 a minute later. The released try
    /// now waits for GitHub CI instead of starting a run.
    #[test]
    fn a_stopped_head_whose_github_ci_failed_gets_no_new_attempt() {
        assert_eq!(
            held(Some(42), PipelineObservation::Cancelled),
            (false, vec![VerificationAction::Observe(42)]),
            "the stopped run is released the usual way"
        );
        assert_eq!(
            held(None, PipelineObservation::Running),
            (
                true,
                vec![VerificationAction::Report("head".into(), "pending".into())]
            ),
            "the released attempt starts nothing"
        );
    }

    #[test]
    fn a_settled_run_is_read_even_when_github_ci_failed() {
        assert_eq!(
            held(Some(42), PipelineObservation::Succeeded),
            (false, vec![VerificationAction::Observe(42)])
        );
    }

    #[test]
    fn transient_observation_errors_do_not_manufacture_rejection() {
        let error = observe_verification(
            &VerificationAttempt {
                head_sha: "head",
                base_sha: "base",
                attempt: 1,
                scope: Scope::Full,
                config: &status_config(),
                ready_follows: false,
            },
            42,
            VerificationState::Testing,
            |_| bail!("temporary GitLab API failure"),
            |_, _, _, _| panic!("an API error is not a verdict"),
            |_, _, _| panic!("an API error must leave Testing unchanged"),
        )
        .unwrap_err();
        assert!(error.to_string().contains("temporary GitLab API failure"));
    }

    #[test]
    fn a_lost_create_response_is_recovered_without_a_second_pipeline() {
        let pipelines = RefCell::new(Vec::new());
        let creates = Cell::new(0);
        let first_discovery = pipelines.borrow().clone();
        let first = recover_or_create(&first_discovery, || {
            creates.set(creates.get() + 1);
            pipelines.borrow_mut().push(42);
            bail!("pipeline was created but its response was lost")
        });
        assert!(first.is_err());

        let second_discovery = pipelines.borrow().clone();
        let recovered = recover_or_create(&second_discovery, || {
            panic!("recovery must not create a second pipeline")
        })
        .unwrap();

        assert_eq!(recovered, 42);
        assert_eq!(creates.get(), 1);
    }

    #[test]
    fn ambiguous_recovery_fails_closed_without_creating() {
        let error =
            recover_or_create(&[41, 42], || panic!("ambiguity must not create")).unwrap_err();
        assert!(error.to_string().contains("multiple pipelines"));
    }

    #[test]
    fn an_attempt_ref_changes_only_when_retry_advances_the_generation() {
        assert_eq!(
            quarantine_ref("head", "base", 1, Scope::Full),
            "quarantine/gh/head-base/attempt-1"
        );
        assert_eq!(
            quarantine_ref("head", "base", 2, Scope::Full),
            "quarantine/gh/head-base/attempt-2"
        );
    }

    /// The name appears in GitLab, where two full shas reached 101 characters
    /// and broke list layouts.
    #[test]
    fn an_attempt_ref_abbreviates_both_shas() {
        let reference = quarantine_ref(
            "1dba4b9b0689ca0e12a88093f7321fb4c432636e",
            "fe3c9e2d92564790b24d9d9d27f6f08d2f39af29",
            1,
            Scope::Full,
        );

        assert_eq!(
            reference,
            "quarantine/gh/1dba4b9b0689-fe3c9e2d9256/attempt-1"
        );
    }

    /// Shortening must not merge two runs into one branch. Both sides of the
    /// pair must separate them, because rebasing onto a new base creates a
    /// different verification.
    #[test]
    fn each_side_of_the_pair_separates_one_run_from_another() {
        let head = "1dba4b9b0689ca0e12a88093f7321fb4c432636e";
        let base = "fe3c9e2d92564790b24d9d9d27f6f08d2f39af29";
        let other_head = "1dba4b9b0000ca0e12a88093f7321fb4c432636e";
        let other_base = "fe3c9e2d00004790b24d9d9d27f6f08d2f39af29";

        assert_ne!(
            quarantine_ref(head, base, 1, Scope::Full),
            quarantine_ref(other_head, base, 1, Scope::Full)
        );
        assert_ne!(
            quarantine_ref(head, base, 1, Scope::Full),
            quarantine_ref(head, other_base, 1, Scope::Full)
        );
    }

    #[test]
    fn untrusted_author_reports_pending_without_touching_ledger_or_dispatch() {
        let directory = tempfile::tempdir().unwrap();
        let ledger = Ledger::new(directory.path()).unwrap();
        let pull = ready_pull();
        let trusted = TrustedAuthors::default();
        let reason = untrusted_reason(&pull, &trusted);
        let mut reported = Vec::new();

        report_untrusted_author(&pull, &reason, |sha, state, detail, url| {
            reported.push((
                sha.to_owned(),
                state.to_owned(),
                detail.to_owned(),
                url.map(str::to_owned),
            ));
            Ok(())
        })
        .unwrap();

        assert_eq!(reported.len(), 1);
        assert_eq!(reported[0].0, pull.head_sha);
        assert_eq!(reported[0].1, "pending");
        assert!(reported[0].2.contains("fork"));
        assert!(reported[0].2.contains("id 42"));
        assert!(reported[0].2.contains("trusted_authors"));
        assert_eq!(reported[0].3, None);
        assert!(ledger.get(&pull.head_sha, "base").unwrap().is_none());

        let entry = admit_pull(&ledger, &pull, "base", |_, _, _| Ok(())).unwrap();
        assert_eq!(entry.scope, Scope::Full);
        assert_eq!(entry.state, VerificationState::Testing);
    }

    #[test]
    fn judge_each_omits_untrusted_pulls_from_live_set_while_sweeping() {
        let errors = RefCell::new(Vec::new());
        let live = judge_each(
            &["trusted", "untrusted"],
            |author| Ok((*author == "trusted").then(|| consts::CURRENT_BASE.to_owned())),
            |author, base| {
                Ok(base.map(|base_sha| {
                    LiveRef::Exact(LiveVerification {
                        head_sha: (*author).to_owned(),
                        base_sha,
                        scope: Scope::Full,
                        attempt: 1,
                    })
                }))
            },
            |author, error| errors.borrow_mut().push((*author, error.to_string())),
        )
        .unwrap()
        .unwrap();

        assert!(errors.into_inner().is_empty());
        assert_eq!(
            live,
            [LiveRef::Exact(LiveVerification {
                head_sha: "trusted".into(),
                base_sha: consts::CURRENT_BASE.into(),
                scope: Scope::Full,
                attempt: 1,
            })]
        );
    }

    #[test]
    fn admitted_ready_pulls_dispatch_before_reserving_the_full_scope() {
        let directory = tempfile::tempdir().unwrap();
        let ledger = Ledger::new(directory.path()).unwrap();
        let pull = ready_pull();
        ledger
            .reserve(&pull.head_sha, "base", Scope::Draft)
            .unwrap();
        let dispatched = RefCell::new(Vec::new());

        let admitted = admit_pull(
            &ledger,
            &pull,
            "base",
            |repository, branch, expected_sha| {
                assert_eq!(
                    ledger.get(&pull.head_sha, "base").unwrap().unwrap().scope,
                    Scope::Draft
                );
                dispatched.borrow_mut().push((
                    repository.to_owned(),
                    branch.to_owned(),
                    expected_sha.to_owned(),
                ));
                Ok(())
            },
        )
        .unwrap();

        assert_eq!(admitted.scope, Scope::Full);
        assert_eq!(
            *dispatched.borrow(),
            [(
                "fork/kithara".to_owned(),
                "feature".to_owned(),
                pull.head_sha.clone(),
            )]
        );
        let second = admit_pull(&ledger, &pull, "base", |_, _, _| {
            panic!("the full reservation already dispatched")
        })
        .unwrap();
        assert_eq!(second.scope, Scope::Full);
    }

    #[test]
    fn a_failed_ready_dispatch_preserves_the_draft_reservation() {
        let directory = tempfile::tempdir().unwrap();
        let ledger = Ledger::new(directory.path()).unwrap();
        let pull = ready_pull();
        ledger
            .reserve(&pull.head_sha, "base", Scope::Draft)
            .unwrap();

        let admitted = admit_pull(&ledger, &pull, "base", |_, _, _| {
            Err(anyhow::anyhow!("source dispatch failed"))
        });
        assert!(admitted.is_err());
        assert_eq!(
            ledger.get(&pull.head_sha, "base").unwrap().unwrap().scope,
            Scope::Draft
        );
        assert!(
            ledger
                .turns_ready(&pull.head_sha, "base", pull.scope)
                .unwrap()
        );
    }

    #[test]
    fn a_merged_github_head_is_only_fast_forwarded() {
        let github_sha = "0123456789abcdef0123456789abcdef01234567";
        let gitlab_sha = "89abcdef0123456789abcdef0123456789abcdef";
        let actions = Rc::new(RefCell::new(Vec::new()));

        fast_forward_github_import(
            github_sha,
            gitlab_sha,
            Branches {
                github: "main",
                gitlab: "develop",
            },
            {
                let actions = Rc::clone(&actions);
                move |_| {
                    actions.borrow_mut().push(ImportAction::CheckProvenance);
                    Ok(Some(427))
                }
            },
            {
                let actions = Rc::clone(&actions);
                move || {
                    actions.borrow_mut().push(ImportAction::RefreshHeads);
                    Ok((github_sha.to_owned(), gitlab_sha.to_owned()))
                }
            },
            |_| panic!("a merged pull request must not open an incident"),
            {
                let actions = Rc::clone(&actions);
                move |sha, branch| {
                    actions
                        .borrow_mut()
                        .push(ImportAction::Push(format!("{sha}:{branch}")));
                    Ok(())
                }
            },
        )
        .unwrap();

        assert_eq!(
            *actions.borrow(),
            [
                ImportAction::CheckProvenance,
                ImportAction::RefreshHeads,
                ImportAction::Push(format!("{github_sha}:develop")),
            ]
        );
    }

    #[test]
    fn changed_heads_stop_the_import_before_the_push() {
        let github_sha = "0123456789abcdef0123456789abcdef01234567";
        let gitlab_sha = "89abcdef0123456789abcdef0123456789abcdef";

        let error = fast_forward_github_import(
            github_sha,
            gitlab_sha,
            Branches {
                github: "main",
                gitlab: "develop",
            },
            |_| Ok(Some(427)),
            || {
                Ok((
                    "fedcba9876543210fedcba9876543210fedcba98".into(),
                    gitlab_sha.into(),
                ))
            },
            |_| panic!("a merged pull request must not open an incident"),
            |_, _| panic!("a stale observation must not be pushed"),
        )
        .unwrap_err();

        assert!(error.to_string().contains("heads changed"));
    }

    #[test]
    fn a_direct_github_update_opens_an_incident_without_a_push() {
        let github_sha = "0123456789abcdef0123456789abcdef01234567";
        let detail = Rc::new(RefCell::new(None));

        let error = fast_forward_github_import(
            github_sha,
            "89abcdef0123456789abcdef0123456789abcdef",
            Branches {
                github: "main",
                gitlab: "develop",
            },
            |_| Ok(None),
            || panic!("an untrusted head must not refresh for promotion"),
            {
                let detail = Rc::clone(&detail);
                move |message| {
                    *detail.borrow_mut() = Some(message.to_owned());
                    Ok(())
                }
            },
            |_, _| panic!("an untrusted head must not be pushed"),
        )
        .unwrap_err();

        assert!(
            error
                .to_string()
                .contains("not associated with a merged pull request")
        );
        assert_eq!(
            detail.borrow().as_deref(),
            Some(
                "GitHub head 0123456789abcdef0123456789abcdef01234567 is not associated with a \
             merged pull request targeting main"
            )
        );
    }

    /// A conflict is a verdict, and it has to reach the author as one. Left as an
    /// error it would only retry each minute forever, with the pull request sitting
    /// at "verification running" and nothing to act on.
    #[test]
    fn an_unmergeable_head_is_failed_and_rejected_with_the_reason() {
        let directory = tempfile::tempdir().unwrap();
        let ledger = Ledger::new(directory.path()).unwrap();
        let entry = ledger.reserve("head", "base", Scope::Full).unwrap();
        let actions = RefCell::new(Vec::new());

        reject_unmergeable(
            118,
            "head",
            "base",
            &entry,
            |sha, state, detail, _| {
                assert!(detail.contains("does not merge"), "{detail}");
                assert!(detail.contains("Merge the default branch"), "{detail}");
                actions
                    .borrow_mut()
                    .push(VerificationAction::Report(sha.into(), state.into()));
                Ok(())
            },
            |attempt, _| {
                actions
                    .borrow_mut()
                    .push(VerificationAction::Reject(attempt));
                Ok(())
            },
        )
        .unwrap();

        assert_eq!(
            *actions.borrow(),
            [
                VerificationAction::Report("head".into(), "failure".into()),
                VerificationAction::Reject(entry.attempt),
            ]
        );
    }

    fn open_pulls() -> Vec<LiveRef> {
        vec![verification(consts::CURRENT_BASE, Scope::Full)]
    }

    fn verification(base: &str, scope: Scope) -> LiveRef {
        LiveRef::Exact(LiveVerification {
            head_sha: consts::PULL_HEAD.to_owned(),
            base_sha: base.to_owned(),
            scope,
            attempt: 1,
        })
    }

    #[test]
    fn a_drafts_branch_is_named_apart_from_a_full_run() {
        assert_eq!(
            quarantine_ref("head", "base", 1, Scope::Draft),
            "quarantine/gh/head-base/draft-attempt-1"
        );
        assert_ne!(
            quarantine_ref("head", "base", 1, Scope::Draft),
            quarantine_ref("head", "base", 1, Scope::Full)
        );
    }

    fn latest(base: &str, state: VerificationState, scope: Scope) -> Latest {
        Latest {
            base: base.to_owned(),
            state,
            scope,
        }
    }

    fn on(base: &str) -> BaseChoice {
        BaseChoice::On(base.to_owned())
    }

    /// The default branch moving re-queued every open pull request on the one
    /// Mac host, drafts included. A draft stays where it was judged until its
    /// author pushes.
    #[test]
    fn a_draft_stays_on_the_base_it_was_judged_against() {
        for state in [
            VerificationState::Testing,
            VerificationState::Verified,
            VerificationState::Rejected,
            VerificationState::Cancelled,
        ] {
            assert_eq!(
                verification_base(
                    Scope::Draft,
                    Some(latest(consts::OLDER_BASE, state, Scope::Draft)),
                    consts::CURRENT_BASE
                ),
                on(consts::OLDER_BASE)
            );
        }
        assert_eq!(
            verification_base(Scope::Draft, None, consts::CURRENT_BASE),
            on(consts::CURRENT_BASE)
        );
    }

    /// Full verification takes 75-85 minutes while main moves every 30-90.
    /// Restarting on every move starved long-lived pull requests. A verification
    /// runs to its verdict on its starting base, and a passed draft turning
    /// ready completes the same merge.
    /// Only a settled full verdict on an older base is weighed against the
    /// move.
    #[test]
    fn a_ready_verification_keeps_its_base_until_its_verdict_is_settled() {
        for (state, scope) in [
            (VerificationState::Testing, Scope::Full),
            (VerificationState::Testing, Scope::Draft),
            (VerificationState::Cancelled, Scope::Full),
            (VerificationState::Cancelled, Scope::Draft),
            (VerificationState::Verified, Scope::Draft),
        ] {
            assert_eq!(
                verification_base(
                    Scope::Full,
                    Some(latest(consts::OLDER_BASE, state, scope)),
                    consts::CURRENT_BASE
                ),
                on(consts::OLDER_BASE),
                "{state:?} {scope:?}"
            );
        }
        for (state, scope) in [
            (VerificationState::Verified, Scope::Full),
            (VerificationState::Rejected, Scope::Full),
            (VerificationState::Rejected, Scope::Draft),
        ] {
            assert_eq!(
                verification_base(
                    Scope::Full,
                    Some(latest(consts::OLDER_BASE, state, scope)),
                    consts::CURRENT_BASE
                ),
                BaseChoice::Moved(latest(consts::OLDER_BASE, state, scope)),
                "{state:?} {scope:?}"
            );
            assert_eq!(
                verification_base(
                    Scope::Full,
                    Some(latest(consts::CURRENT_BASE, state, scope)),
                    consts::CURRENT_BASE
                ),
                on(consts::CURRENT_BASE),
                "a verdict on the current base has nothing to weigh"
            );
        }
        assert_eq!(
            verification_base(Scope::Full, None, consts::CURRENT_BASE),
            on(consts::CURRENT_BASE)
        );
    }

    /// A passed full verification is carried only across a provably disjoint,
    /// clean base advance. Overlaps and unreadable graphs rerun. Rejections
    /// still move only when the default-branch change reaches what failed.
    #[test]
    fn a_settled_verdict_moves_only_with_a_move_that_reaches_it() {
        let choose = |state, scope, reach: MoveReach, merges_cleanly: bool| {
            let settled = RefCell::new(Vec::new());
            let base = moved_base(
                consts::CURRENT_BASE,
                latest(consts::OLDER_BASE, state, scope),
                reach,
                || Ok(merges_cleanly),
                || {
                    settled.borrow_mut().push("carried".to_owned());
                    Ok(())
                },
            )
            .unwrap();
            (base, settled.into_inner())
        };
        let (verified, rejected) = (VerificationState::Verified, VerificationState::Rejected);
        let current = consts::CURRENT_BASE.to_owned();
        let older = consts::OLDER_BASE.to_owned();

        assert_eq!(
            choose(verified, Scope::Full, MoveReach::Disjoint, true),
            (current.clone(), vec!["carried".to_owned()]),
            "a full pass that merges cleanly stands on the new base"
        );
        assert_eq!(
            choose(verified, Scope::Full, MoveReach::Reaches, true),
            (current.clone(), Vec::new()),
            "shared workspace changes require a full rerun even when they merge cleanly"
        );
        assert_eq!(
            choose(verified, Scope::Full, MoveReach::Undecidable, true),
            (current.clone(), Vec::new()),
            "an unreadable graph requires a full rerun"
        );
        assert_eq!(
            choose(verified, Scope::Full, MoveReach::Disjoint, false),
            (current.clone(), Vec::new()),
            "a full pass that conflicts with the new base moves without carrying forward so start_pull rejects it"
        );
        assert_eq!(
            choose(rejected, Scope::Full, MoveReach::Disjoint, true),
            (older.clone(), Vec::new()),
            "a rejection the move does not reach waits for its author"
        );
        assert_eq!(
            choose(rejected, Scope::Full, MoveReach::Reaches, true),
            (current.clone(), Vec::new()),
            "a rejection the move reaches re-verifies the whole current plan"
        );
        assert_eq!(
            choose(rejected, Scope::Full, MoveReach::Undecidable, true),
            (current.clone(), Vec::new()),
            "an undecidable move re-verifies a full rejection against the new base"
        );
        assert_eq!(
            choose(rejected, Scope::Draft, MoveReach::Reaches, true),
            (current.clone(), Vec::new()),
            "a rejected draft turned ready never ran the full set"
        );
        assert_eq!(
            choose(rejected, Scope::Draft, MoveReach::Undecidable, true),
            (current, Vec::new()),
            "an undecidable move re-verifies a rejected draft turned ready"
        );
        assert_eq!(
            choose(rejected, Scope::Draft, MoveReach::Disjoint, true),
            (older, Vec::new())
        );
    }

    /// An undecidable moved base must never hold the pull request pending with
    /// an error. It moves verification to the new base so a pipeline runs and
    /// produces a verdict.
    #[test]
    fn an_undecidable_move_re_verifies_on_the_new_base_and_sweeps_normally() {
        let judged = RefCell::new(Vec::new());
        let errors = RefCell::new(Vec::new());
        let live = judge_each(
            &[consts::PULL_HEAD, consts::RETIRED_HEAD],
            |head| {
                let (state, reach) = if *head == consts::PULL_HEAD {
                    (VerificationState::Rejected, MoveReach::Undecidable)
                } else {
                    (VerificationState::Verified, MoveReach::Disjoint)
                };
                moved_base(
                    consts::CURRENT_BASE,
                    latest(consts::OLDER_BASE, state, Scope::Full),
                    reach,
                    || Ok(true),
                    || Ok(()),
                )
            },
            |head, base| {
                judged.borrow_mut().push((*head, base.clone()));
                Ok(Some(LiveRef::Exact(LiveVerification {
                    head_sha: (*head).to_owned(),
                    base_sha: base,
                    scope: Scope::Full,
                    attempt: 1,
                })))
            },
            |head, error| errors.borrow_mut().push((*head, error.to_string())),
        )
        .unwrap();

        assert!(errors.into_inner().is_empty());
        assert_eq!(
            judged.into_inner(),
            [
                (consts::PULL_HEAD, consts::CURRENT_BASE.to_owned()),
                (consts::RETIRED_HEAD, consts::CURRENT_BASE.to_owned()),
            ]
        );
        assert!(
            live.is_some(),
            "all pulls were judged, so sweeping proceeds"
        );
    }

    /// A transient error outside weighing (for example, reading the ledger)
    /// logs the failure and skips sweeping without posting a stuck pending
    /// status on the head.
    #[test]
    fn a_transient_base_resolution_error_skips_sweeping_for_that_tick() {
        let judged = RefCell::new(Vec::new());
        let errors = RefCell::new(Vec::new());
        let live = judge_each(
            &[consts::PULL_HEAD, consts::RETIRED_HEAD],
            |head| {
                if *head == consts::RETIRED_HEAD {
                    Ok(consts::CURRENT_BASE.to_owned())
                } else {
                    bail!("ledger busy")
                }
            },
            |head, base| {
                judged.borrow_mut().push(*head);
                Ok(Some(LiveRef::Exact(LiveVerification {
                    head_sha: (*head).to_owned(),
                    base_sha: base,
                    scope: Scope::Full,
                    attempt: 1,
                })))
            },
            |head, error| errors.borrow_mut().push((*head, error.to_string())),
        )
        .unwrap();

        assert_eq!(judged.into_inner(), [consts::RETIRED_HEAD]);
        assert_eq!(errors.into_inner().len(), 1);
        assert!(live.is_none(), "an unknown live set sweeps no branch");
    }

    #[test]
    fn a_drafts_run_against_its_own_base_survives_a_moved_default_branch() {
        let refs = [quarantine_ref(
            consts::PULL_HEAD,
            consts::OLDER_BASE,
            1,
            Scope::Draft,
        )];

        assert_eq!(
            superseded_quarantine_refs(&refs, &[verification(consts::OLDER_BASE, Scope::Draft)]),
            [] as [&str; 0]
        );
    }

    /// A draft marked ready is judged in full; the narrower run it had is
    /// stopped rather than left holding the Mac.
    #[test]
    fn a_drafts_run_is_superseded_once_it_is_ready() {
        let refs = [quarantine_ref(
            consts::PULL_HEAD,
            consts::CURRENT_BASE,
            1,
            Scope::Draft,
        )];

        assert_eq!(
            superseded_quarantine_refs(&refs, &open_pulls()),
            [refs[0].as_str()]
        );
    }

    #[test]
    fn a_draft_reports_that_it_ran_only_the_draft_scope() {
        assert_eq!(scoped(Scope::Full, "passed".into()), "passed");
        assert!(
            scoped(Scope::Draft, "passed".into())
                .starts_with("Draft, required and named tests only:")
        );
    }

    #[test]
    fn a_quarantine_ref_judged_against_an_older_base_is_superseded() {
        let refs = [quarantine_ref(
            consts::PULL_HEAD,
            consts::OLDER_BASE,
            1,
            Scope::Full,
        )];

        assert_eq!(
            superseded_quarantine_refs(&refs, &open_pulls()),
            [refs[0].as_str()]
        );
    }

    #[test]
    fn a_quarantine_ref_judged_against_the_current_base_is_kept() {
        let refs = [quarantine_ref(
            consts::PULL_HEAD,
            consts::CURRENT_BASE,
            1,
            Scope::Full,
        )];

        assert_eq!(
            superseded_quarantine_refs(&refs, &open_pulls()),
            [] as [&str; 0]
        );
    }

    #[test]
    fn a_retry_cancels_only_superseded_verifications_and_preserves_other_pulls() {
        let mut current = verification(consts::CURRENT_BASE, Scope::Full);
        let LiveRef::Exact(ref mut verification) = current else {
            panic!("expected exact verification");
        };
        verification.attempt = 2;
        let other = LiveRef::Exact(LiveVerification {
            head_sha: consts::RETIRED_HEAD.to_owned(),
            base_sha: consts::CURRENT_BASE.to_owned(),
            scope: Scope::Full,
            attempt: 1,
        });
        let stale = quarantine_ref(consts::PULL_HEAD, consts::CURRENT_BASE, 1, Scope::Full);
        let listed = vec![
            stale.clone(),
            quarantine_ref(consts::PULL_HEAD, consts::CURRENT_BASE, 2, Scope::Full),
            quarantine_ref(consts::RETIRED_HEAD, consts::CURRENT_BASE, 1, Scope::Full),
            "develop".to_owned(),
        ];
        let cancelled = RefCell::new(Vec::new());
        sweep_quarantine_refs(
            &[current, other],
            &[],
            || Ok(listed),
            |reference| {
                cancelled.borrow_mut().push(reference.to_owned());
                Ok(())
            },
            |_| Ok(()),
        )
        .unwrap();
        assert_eq!(*cancelled.borrow(), [stale]);
    }

    #[test]
    fn a_branch_that_is_not_a_verification_run_is_never_swept() {
        let refs = ["develop".to_owned(), "laba/419-connectivity".to_owned()];

        assert_eq!(
            superseded_quarantine_refs(&refs, &open_pulls()),
            [] as [&str; 0]
        );
    }

    #[test]
    fn the_older_quarantine_naming_scheme_is_swept_by_the_same_rule() {
        let refs = [format!(
            "quarantine/github/{PULL_HEAD}/{OLDER_BASE}/attempt-1",
            OLDER_BASE = consts::OLDER_BASE,
            PULL_HEAD = consts::PULL_HEAD
        )];

        assert_eq!(
            superseded_quarantine_refs(&refs, &open_pulls()),
            [refs[0].as_str()]
        );
    }

    #[test]
    fn a_sweep_drops_every_branch_a_moved_base_left_behind() {
        let stale = quarantine_ref(consts::PULL_HEAD, consts::OLDER_BASE, 1, Scope::Full);
        let live = quarantine_ref(consts::PULL_HEAD, consts::CURRENT_BASE, 1, Scope::Full);
        let listed = vec![stale.clone(), live, "develop".to_owned()];
        let deleted = RefCell::new(Vec::new());

        sweep_quarantine_refs(
            &open_pulls(),
            &[],
            || Ok(listed),
            |_| Ok(()),
            |refs| {
                deleted
                    .borrow_mut()
                    .extend(refs.iter().map(|reference| (*reference).to_owned()));
                Ok(())
            },
        )
        .unwrap();

        assert_eq!(*deleted.borrow(), [stale]);
    }

    #[test]
    fn a_sweep_with_nothing_left_behind_never_reaches_the_remote() {
        let called = Cell::new(false);

        sweep_quarantine_refs(
            &open_pulls(),
            &[],
            || {
                Ok(vec![quarantine_ref(
                    consts::PULL_HEAD,
                    consts::CURRENT_BASE,
                    1,
                    Scope::Full,
                )])
            },
            |_| Ok(()),
            |_| {
                called.set(true);
                Ok(())
            },
        )
        .unwrap();

        assert!(!called.get());
    }

    /// The queue this leaves behind. A new commit keeps the previous
    /// verification in the resource group. Nine waited at once on the
    /// single-job mac runner, ahead of active runs. The base rule misses them
    /// because only the head moved.
    #[test]
    fn a_quarantine_ref_for_a_head_no_open_pull_request_names_is_superseded() {
        let refs = [quarantine_ref(
            consts::RETIRED_HEAD,
            consts::CURRENT_BASE,
            1,
            Scope::Full,
        )];

        assert_eq!(
            superseded_quarantine_refs(&refs, &open_pulls()),
            [refs[0].as_str()]
        );
    }

    #[test]
    fn a_quarantine_ref_for_an_open_pull_requests_head_is_kept() {
        let refs = [quarantine_ref(
            consts::PULL_HEAD,
            consts::CURRENT_BASE,
            1,
            Scope::Full,
        )];

        assert_eq!(
            superseded_quarantine_refs(&refs, &open_pulls()),
            [] as [&str; 0]
        );
    }

    /// Deleting the branch does not stop its run. `GitLab` keeps a queued
    /// pipeline in the resource group after its ref is gone, holding the slot
    /// for a dead commit.
    #[test]
    fn a_sweep_cancels_the_run_of_every_branch_it_drops() {
        let stale = quarantine_ref(consts::RETIRED_HEAD, consts::CURRENT_BASE, 1, Scope::Full);
        let live = quarantine_ref(consts::PULL_HEAD, consts::CURRENT_BASE, 1, Scope::Full);
        let listed = vec![stale.clone(), live, "develop".to_owned()];
        let cancelled = RefCell::new(Vec::new());

        sweep_quarantine_refs(
            &open_pulls(),
            &[],
            || Ok(listed),
            |reference| {
                cancelled.borrow_mut().push(reference.to_owned());
                Ok(())
            },
            |_| Ok(()),
        )
        .unwrap();

        assert_eq!(*cancelled.borrow(), [stale]);
    }

    #[derive(Clone)]
    enum FakeVariable {
        Value(Option<String>),
        Error(&'static str),
    }

    type RecordedStatus = (String, String, Option<String>);
    type StatusLogEntry = (String, RecordedStatus);
    type RecordedPullCheck = (String, GitlabTarget, Scope, Option<Repeat>);

    struct FakeBridge {
        config: BridgeConfig,
        pulls: RefCell<Vec<PullRequest>>,
        list_error: Cell<bool>,
        retired_checks: RefCell<Vec<BTreeSet<String>>>,
        variable: RefCell<FakeVariable>,
        source_failed: Cell<bool>,
        review_size_error: Cell<Option<&'static str>>,
        pipeline_state: RefCell<PipelineObservation>,
        next_pipeline_id: Cell<u64>,
        quarantine_refs: RefCell<Vec<String>>,
        fail_next_success: Cell<bool>,
        success_attempts: RefCell<Vec<String>>,
        statuses: RefCell<BTreeMap<String, RecordedStatus>>,
        status_log: RefCell<Vec<StatusLogEntry>>,
        pull_checks: RefCell<Vec<RecordedPullCheck>>,
        pushes: RefCell<Vec<(String, String)>>,
        dispatches: RefCell<Vec<(String, String, String)>>,
        created_pipelines: RefCell<Vec<(String, String, String)>>,
        created_runs: RefCell<Vec<Option<Repeat>>>,
        discovered_pipelines: RefCell<Vec<(String, u64)>>,
        pipeline_draft_tests: RefCell<BTreeMap<u64, BoundDraftTests>>,
        pipeline_recovered_scope: RefCell<BTreeMap<u64, RecoveredScope>>,
        full_scope_error: Cell<bool>,
        lose_create_response: Cell<bool>,
        cancelled_refs: RefCell<Vec<String>>,
        deleted_refs: RefCell<Vec<String>>,
        sweep_list_calls: Cell<usize>,
        review_size_calls: Cell<usize>,
        moved: RefCell<Vec<String>>,
        pull_changed: RefCell<Vec<String>>,
        merge_clean: Cell<bool>,
        judged_conflict: Cell<bool>,
        graph_error: Cell<bool>,
        tree_counter: Cell<u64>,
        tree_per_head: RefCell<BTreeMap<String, String>>,
    }

    impl FakeBridge {
        fn new(trusted_authors: Vec<super::super::command::TrustedAuthorValue>) -> Self {
            let mut config = status_config();
            config.github_repo = "owner/repo".into();
            config.trusted_authors = trusted_authors;
            Self {
                config,
                pulls: RefCell::new(Vec::new()),
                list_error: Cell::new(false),
                retired_checks: RefCell::new(Vec::new()),
                variable: RefCell::new(FakeVariable::Value(None)),
                source_failed: Cell::new(false),
                review_size_error: Cell::new(None),
                pipeline_state: RefCell::new(PipelineObservation::Running),
                next_pipeline_id: Cell::new(42),
                quarantine_refs: RefCell::new(Vec::new()),
                fail_next_success: Cell::new(false),
                success_attempts: RefCell::new(Vec::new()),
                statuses: RefCell::new(BTreeMap::new()),
                status_log: RefCell::new(Vec::new()),
                pull_checks: RefCell::new(Vec::new()),
                pushes: RefCell::new(Vec::new()),
                dispatches: RefCell::new(Vec::new()),
                created_pipelines: RefCell::new(Vec::new()),
                created_runs: RefCell::new(Vec::new()),
                discovered_pipelines: RefCell::new(Vec::new()),
                pipeline_draft_tests: RefCell::new(BTreeMap::new()),
                pipeline_recovered_scope: RefCell::new(BTreeMap::new()),
                full_scope_error: Cell::new(false),
                lose_create_response: Cell::new(false),
                cancelled_refs: RefCell::new(Vec::new()),
                deleted_refs: RefCell::new(Vec::new()),
                sweep_list_calls: Cell::new(0),
                review_size_calls: Cell::new(0),
                moved: RefCell::new(Vec::new()),
                pull_changed: RefCell::new(Vec::new()),
                merge_clean: Cell::new(true),
                judged_conflict: Cell::new(false),
                graph_error: Cell::new(false),
                tree_counter: Cell::new(1),
                tree_per_head: RefCell::new(BTreeMap::new()),
            }
        }
    }

    #[test]
    fn unreadable_trust_retires_placements_without_changing_receipts_or_refs() {
        for (list_error, variable, error) in [
            (false, FakeVariable::Error("HTTP 502"), true),
            (false, FakeVariable::Value(Some("invalid".into())), true),
            (true, FakeVariable::Value(Some("42".into())), true),
            (false, FakeVariable::Value(Some(String::new())), false),
            (false, FakeVariable::Value(None), false),
        ] {
            let directory = tempfile::tempdir().unwrap();
            let ledger = Ledger::new(directory.path()).unwrap();
            let pull = ready_pull();
            let placement = placement_for(&pull);
            ledger.place(placement).unwrap();
            let snapshot =
                std::fs::read(directory.path().join("verification-ledger.json")).unwrap();
            let bridge = FakeBridge::new(vec![super::super::command::TrustedAuthorValue::Text(
                "$AUTHORS".into(),
            )]);
            bridge
                .report_status(&pull.head_sha, "success", "accepted", None)
                .unwrap();
            *bridge.variable.borrow_mut() = variable;
            bridge.list_error.set(list_error);
            *bridge.pulls.borrow_mut() = vec![pull.clone()];
            assert_eq!(
                verify_open_pulls_with(&bridge, &ledger, consts::CURRENT_BASE).is_err(),
                error
            );
            assert_eq!(bridge.statuses.borrow()[&pull.head_sha].0, "pending");
            if error {
                assert_eq!(
                    std::fs::read(directory.path().join("verification-ledger.json")).unwrap(),
                    snapshot
                );
            }
            assert!(
                bridge
                    .retired_checks
                    .borrow()
                    .iter()
                    .any(|ids| ids.contains("linux-lint@merge/linux/x86_64"))
            );
            assert!(bridge.dispatches.borrow().is_empty());
            assert!(bridge.pushes.borrow().is_empty());
            assert!(bridge.cancelled_refs.borrow().is_empty());
            assert!(bridge.deleted_refs.borrow().is_empty());
            assert_eq!(bridge.sweep_list_calls.get(), usize::from(!error));
            if !error {
                let posted = bridge.status_log.borrow().len();
                verify_open_pulls_with(&bridge, &ledger, consts::CURRENT_BASE).unwrap();
                assert_eq!(bridge.status_log.borrow().len(), posted);
                bridge
                    .report_status(&pull.head_sha, "success", "default branch accepted", None)
                    .unwrap();
                for _ in 0..2 {
                    verify_open_pulls_with(&bridge, &ledger, &pull.head_sha).unwrap();
                    assert_eq!(bridge.statuses.borrow()[&pull.head_sha].0, "success");
                }
            }
            ledger
                .record_default_branch(
                    &pull.head_sha,
                    DefaultBranchStatus {
                        pipeline_id: 23,
                        state: "success".into(),
                        description: "main terminal".into(),
                    },
                )
                .unwrap();
            ledger.forget_default_branch(&pull.head_sha).unwrap();
            bridge
                .report_status(&pull.head_sha, "success", "main terminal", None)
                .unwrap();
            if !error {
                verify_open_pulls_with(&bridge, &ledger, consts::CURRENT_BASE).unwrap();
                assert_eq!(bridge.statuses.borrow()[&pull.head_sha].0, "success");
            }
            bridge.list_error.set(true);
            for _ in 0..2 {
                assert!(verify_open_pulls_with(&bridge, &ledger, consts::CURRENT_BASE).is_err());
                assert_eq!(bridge.statuses.borrow()[&pull.head_sha].0, "success");
            }
        }
    }

    #[test]
    fn default_head_size_error_does_not_skip_other_revoked_placements() {
        let directory = tempfile::tempdir().unwrap();
        let ledger = Ledger::new(directory.path()).unwrap();
        let mut main = ready_pull();
        main.head_sha = "f".repeat(40);
        let base = "b".repeat(40);
        let old = ledger.reserve(&main.head_sha, &base, Scope::Full).unwrap();
        ledger
            .attach(&main.head_sha, &base, old.attempt, 11)
            .unwrap();
        ledger
            .finish(
                &main.head_sha,
                &base,
                old.attempt,
                11,
                VerificationState::Verified,
                None,
            )
            .unwrap();
        let mut revoked = ready_pull();
        revoked.number = 8;
        revoked.author_id = 99;
        let placement = placement_for(&revoked);
        let reference = placement.reference(1);
        ledger.place(placement).unwrap();
        let bridge = FakeBridge::new(vec![super::super::command::TrustedAuthorValue::Id(42)]);
        bridge
            .report_status(&main.head_sha, "success", "main accepted", None)
            .unwrap();
        bridge
            .report_status(&revoked.head_sha, "success", "old placement", None)
            .unwrap();
        bridge.review_size_error.set(Some("size unavailable"));
        *bridge.pulls.borrow_mut() = vec![main.clone(), revoked.clone()];
        bridge.quarantine_refs.borrow_mut().push(reference.clone());
        verify_open_pulls_with(&bridge, &ledger, &main.head_sha).unwrap();
        assert_eq!(bridge.statuses.borrow()[&main.head_sha].0, "success");
        assert_eq!(bridge.statuses.borrow()[&revoked.head_sha].0, "pending");
        assert_eq!(
            ledger.get(&main.head_sha, &base).unwrap().unwrap().state,
            VerificationState::Verified
        );
        assert_eq!(bridge.sweep_list_calls.get(), 1);
        assert!(bridge.cancelled_refs.borrow().contains(&reference));
        assert!(bridge.dispatches.borrow().is_empty());
    }

    #[test]
    fn closed_verified_placement_retires_its_checks_without_changing_main_verdict() {
        let directory = tempfile::tempdir().unwrap();
        let ledger = Ledger::new(directory.path()).unwrap();
        let placement = placement_for(&ready_pull());
        let identity = placement.plan.request.identity.clone();
        let entry = ledger.place(placement).unwrap();
        ledger
            .attach(&identity.head, &identity.base, entry.attempt, 11)
            .unwrap();
        let current = ledger.get(&identity.head, &identity.base).unwrap().unwrap();
        ledger
            .finish_placement(
                &current,
                VerificationState::Verified,
                false,
                "accepted".into(),
            )
            .unwrap();
        ledger
            .record_default_branch(
                &identity.head,
                DefaultBranchStatus {
                    pipeline_id: 12,
                    state: "failure".into(),
                    description: "main failed".into(),
                },
            )
            .unwrap();
        let receipt = std::fs::read(directory.path().join("verification-ledger.json")).unwrap();
        let bridge = FakeBridge::new(Vec::new());
        bridge
            .report_status(&identity.head, "failure", "main failed", None)
            .unwrap();
        for _ in 0..2 {
            verify_open_pulls_with(&bridge, &ledger, consts::CURRENT_BASE).unwrap();
            assert_eq!(bridge.statuses.borrow()[&identity.head].0, "failure");
        }
        assert_eq!(bridge.retired_checks.borrow().len(), 2);
        assert!(
            bridge
                .retired_checks
                .borrow()
                .iter()
                .all(|checks| checks.contains("linux-lint@merge/linux/x86_64"))
        );
        assert_eq!(
            std::fs::read(directory.path().join("verification-ledger.json")).unwrap(),
            receipt
        );
    }

    impl PullBridge for FakeBridge {
        type Source = ();

        fn retire_placement(&self, placement: &Placement, preserve_default: bool) -> Result<()> {
            self.retired_checks
                .borrow_mut()
                .push(placement.plan.checks.keys().cloned().collect());
            if preserve_default {
                return Ok(());
            }
            self.report_status(
                &placement.plan.request.identity.head,
                "pending",
                "Placement authorization unavailable",
                None,
            )
        }

        fn judge_placement(&self, _: &Ledger, _: &JudgeInput<'_>, _: &LedgerEntry) -> Result<()> {
            bail!("native fixture cannot dispatch a placement")
        }

        fn config(&self) -> &BridgeConfig {
            &self.config
        }

        fn open_pull_requests(&self) -> Result<Vec<PullRequest>> {
            ensure!(!self.list_error.get(), "cannot read current pulls");
            Ok(self.pulls.borrow().clone())
        }

        fn resolve_trusted_authors(&self) -> Result<TrustedAuthors> {
            TrustedAuthors::resolve(&self.config.trusted_authors, |_| {
                match &*self.variable.borrow() {
                    FakeVariable::Value(value) => Ok(value.clone()),
                    FakeVariable::Error(message) => bail!("{message}"),
                }
            })
        }

        fn observe_source(&self, _pull: &PullRequest) -> (bool, Self::Source) {
            (self.source_failed.get(), ())
        }

        fn report_review_size(&self, _pull: &PullRequest, _target_sha: &str) -> Result<()> {
            self.review_size_calls.set(self.review_size_calls.get() + 1);
            if let Some(error) = self.review_size_error.get() {
                bail!("{error}");
            }
            Ok(())
        }

        fn report_status(
            &self,
            sha: &str,
            state: &str,
            detail: &str,
            url: Option<&str>,
        ) -> Result<()> {
            if state == "success" {
                self.success_attempts.borrow_mut().push(detail.to_owned());
                if self.fail_next_success.replace(false) {
                    bail!("success publication failed");
                }
            }
            let next = (state.to_owned(), detail.to_owned(), url.map(str::to_owned));
            let mut statuses = self.statuses.borrow_mut();
            if statuses.get(sha) == Some(&next) {
                return Ok(());
            }
            statuses.insert(sha.to_owned(), next.clone());
            self.status_log.borrow_mut().push((sha.to_owned(), next));
            Ok(())
        }

        fn report_pull_checks(
            &self,
            pull: &PullRequest,
            _source: Self::Source,
            target: PullTarget<'_>,
        ) -> Result<()> {
            if let Some(placement) = target.placement {
                self.retired_checks
                    .borrow_mut()
                    .push(placement.plan.checks.keys().cloned().collect());
                self.report_status(&pull.head_sha, "pending", "No trusted owner", None)?;
            }
            self.pull_checks.borrow_mut().push((
                pull.head_sha.clone(),
                target.gitlab,
                target.scope,
                target.repeat.cloned(),
            ));
            Ok(())
        }

        fn workspace(&self, _commit: &str) -> Result<Workspace> {
            if self.graph_error.get() {
                bail!("unreadable graph");
            }
            Ok(Workspace {
                members: vec![
                    intersection::Member {
                        name: "kithara-stream".into(),
                        dir: "crates/kithara-stream".into(),
                        dependencies: Vec::new(),
                    },
                    intersection::Member {
                        name: "kithara-signal".into(),
                        dir: "crates/kithara-signal".into(),
                        dependencies: Vec::new(),
                    },
                    intersection::Member {
                        name: "producer".into(),
                        dir: "crates/producer".into(),
                        dependencies: Vec::new(),
                    },
                    intersection::Member {
                        name: "consumer".into(),
                        dir: "crates/consumer".into(),
                        dependencies: vec!["producer".into()],
                    },
                ],
                tooling_paths: Vec::new(),
            })
        }

        fn moved_paths(&self, _from: &str, _to: &str) -> Result<Vec<String>> {
            Ok(self.moved.borrow().clone())
        }

        fn pull_paths(&self, _base: &str, _head: &str) -> Result<Vec<String>> {
            Ok(self.pull_changed.borrow().clone())
        }

        fn fetch_pull_head(&self, _pull_number: u64, _head_sha: &str) -> Result<()> {
            Ok(())
        }

        fn judged_commit(&self, base: &str, head: &str) -> Result<Judged> {
            if self.judged_conflict.get() {
                return Ok(Judged::Conflict);
            }
            Ok(Judged::Commit(format!("{base}:{head}")))
        }

        fn merge_tree(&self, _base: &str, _head: &str) -> Result<Option<String>> {
            Ok(self.merge_clean.get().then(|| "a".repeat(40)))
        }

        fn tree_of(&self, commit: &str) -> Result<String> {
            let (_, head) = commit.split_once(':').unwrap_or((commit, commit));
            if let Some(tree) = self.tree_per_head.borrow().get(head) {
                return Ok(tree.clone());
            }
            let id = self.tree_counter.get();
            self.tree_counter.set(id + 1);
            Ok(format!("tree-{id}"))
        }

        fn push_gitlab(&self, commit: &str, reference: &str) -> Result<()> {
            self.pushes
                .borrow_mut()
                .push((commit.to_owned(), reference.to_owned()));
            self.quarantine_refs.borrow_mut().push(reference.to_owned());
            Ok(())
        }

        fn dispatch_ci(&self, repository: &str, branch: &str, expected_sha: &str) -> Result<()> {
            self.dispatches.borrow_mut().push((
                repository.to_owned(),
                branch.to_owned(),
                expected_sha.to_owned(),
            ));
            Ok(())
        }

        fn pipeline_observation(
            &self,
            _pipeline_id: u64,
            _kind: PipelineKind,
            _required: &[String],
        ) -> Result<PipelineObservation> {
            Ok(self.pipeline_state.borrow().clone())
        }

        fn verification_pipelines(
            &self,
            reference: &str,
            _head_sha: &str,
            _base_sha: &str,
        ) -> Result<Vec<u64>> {
            Ok(self
                .discovered_pipelines
                .borrow()
                .iter()
                .filter(|(found, _)| found == reference)
                .map(|(_, id)| *id)
                .collect())
        }

        fn bound_draft_tests(&self, pipeline_id: u64) -> Result<BoundDraftTests> {
            Ok(self
                .pipeline_draft_tests
                .borrow()
                .get(&pipeline_id)
                .cloned()
                .unwrap_or(BoundDraftTests::Unknown))
        }

        fn recovered_scope(&self, pipeline_id: u64) -> Result<RecoveredScope> {
            if self.full_scope_error.get() {
                bail!("pipeline scope evidence is unavailable");
            }
            if let Some(scope) = self.pipeline_recovered_scope.borrow().get(&pipeline_id) {
                return Ok(scope.clone());
            }
            Ok(RecoveredScope::Whole {
                draft: matches!(
                    self.pipeline_draft_tests.borrow().get(&pipeline_id),
                    Some(BoundDraftTests::Absent | BoundDraftTests::Block(_))
                ),
            })
        }

        fn proven_draft_jobs(&self, run: Run<'_>) -> Vec<String> {
            match run.repeat {
                Some(Repeat::RestOfDraft {
                    pipeline: Some(_), ..
                }) => vec!["linux:lint".to_owned()],
                _ => Vec::new(),
            }
        }

        fn create_pipeline(
            &self,
            reference: &str,
            (head_sha, base_sha): (&str, &str),
            run: Run<'_>,
        ) -> Result<u64> {
            let id = self.next_pipeline_id.get();
            self.next_pipeline_id.set(id + 1);
            self.created_pipelines.borrow_mut().push((
                reference.to_owned(),
                head_sha.to_owned(),
                base_sha.to_owned(),
            ));
            self.created_runs.borrow_mut().push(run.repeat.cloned());
            let recovered = match (run.scope, run.repeat) {
                (
                    Scope::Full,
                    Some(Repeat::RestOfDraft {
                        tests,
                        pipeline: Some(_),
                    }),
                ) => RecoveredScope::Rest {
                    tests: match tests.as_deref() {
                        None | Some("") => BoundDraftTests::Absent,
                        Some(block) => BoundDraftTests::Block(block.to_owned()),
                    },
                    draft_jobs: crate::ci::partial::pattern(&["linux:lint".to_owned()]),
                },
                (scope, _) => RecoveredScope::Whole {
                    draft: scope == Scope::Draft,
                },
            };
            self.pipeline_recovered_scope
                .borrow_mut()
                .insert(id, recovered);
            let evidence = match (run.scope, run.pr_tests) {
                (Scope::Draft, Some(block)) if !block.is_empty() => {
                    BoundDraftTests::Block(block.to_owned())
                }
                (Scope::Draft, _) => BoundDraftTests::Absent,
                (Scope::Full, _) => BoundDraftTests::Unknown,
            };
            self.pipeline_draft_tests.borrow_mut().insert(id, evidence);
            if self.lose_create_response.replace(false) {
                self.discovered_pipelines
                    .borrow_mut()
                    .push((reference.to_owned(), id));
                bail!("pipeline was created but its response was lost");
            }
            Ok(id)
        }

        fn cancel_pipelines(&self, reference: &str) -> Result<()> {
            self.cancelled_refs.borrow_mut().push(reference.to_owned());
            Ok(())
        }

        fn gitlab_quarantine_refs(&self) -> Result<Vec<String>> {
            self.sweep_list_calls.set(self.sweep_list_calls.get() + 1);
            Ok(self.quarantine_refs.borrow().clone())
        }

        fn delete_gitlab(&self, refs: &[&str]) -> Result<()> {
            self.deleted_refs
                .borrow_mut()
                .extend(refs.iter().map(|reference| (*reference).to_owned()));
            self.quarantine_refs
                .borrow_mut()
                .retain(|existing| !refs.contains(&existing.as_str()));
            Ok(())
        }
    }

    fn pull_with(
        number: u64,
        head_sha: &str,
        author_id: u64,
        author: &str,
        head_repository: Option<&str>,
        head_repository_owner_id: Option<u64>,
        head_is_base_repository: bool,
    ) -> PullRequest {
        PullRequest {
            number,
            head_sha: head_sha.to_owned(),
            head_repository: head_repository.map(str::to_owned),
            head_repository_owner_id,
            head_is_base_repository,
            head_branch: format!("feature-{number}"),
            scope: Scope::Full,
            author_id,
            author: author.to_owned(),
            tests: Ok(None),
        }
    }

    #[test]
    fn a_green_head_reruns_when_main_changes_a_shared_input() {
        for path in [
            "Cargo.lock",
            "Cargo.toml",
            ".config/ci-pins.toml",
            "crates/kithara-stream/src/lib.rs",
            "crates/kithara-signal/src/lib.rs",
            "xtask/src/affected/command.rs",
            "README.md",
            "crates/producer/src/lib.rs",
        ] {
            let directory = tempfile::tempdir().unwrap();
            let ledger = Ledger::new(directory.path()).unwrap();
            let bridge = green_pull(&ledger);
            bridge.moved.borrow_mut().push(path.into());
            bridge
                .pull_changed
                .borrow_mut()
                .extend(["README.md".into(), "crates/consumer/src/lib.rs".into()]);

            verify_open_pulls_with(&bridge, &ledger, consts::CURRENT_BASE).unwrap();

            assert_eq!(bridge.created_pipelines.borrow().len(), 1, "{path}");
            let entry = ledger
                .get(consts::PULL_HEAD, consts::CURRENT_BASE)
                .unwrap()
                .unwrap();
            assert_eq!(entry.state, VerificationState::Testing, "{path}");
            assert_eq!(entry.carried_from, None);
            assert_eq!(entry.repeats, None);
            assert_eq!(bridge.statuses.borrow()[consts::PULL_HEAD].0, "pending");
        }
    }

    fn green_pull(ledger: &Ledger) -> FakeBridge {
        let bridge = FakeBridge::new(vec![super::super::command::TrustedAuthorValue::Id(1001)]);
        let head = consts::PULL_HEAD;
        bridge.pulls.borrow_mut().push(pull_with(
            1,
            head,
            1001,
            "owner",
            Some("owner/repo"),
            Some(1001),
            true,
        ));
        ledger
            .reserve(head, consts::OLDER_BASE, Scope::Full)
            .unwrap();
        ledger.attach(head, consts::OLDER_BASE, 1, 41).unwrap();
        ledger
            .record_tree(head, consts::OLDER_BASE, 1, "prior-tree")
            .unwrap();
        ledger
            .finish(
                head,
                consts::OLDER_BASE,
                1,
                41,
                VerificationState::Verified,
                None,
            )
            .unwrap();
        bridge
    }

    #[test]
    fn a_required_rerun_removes_old_green_even_if_admission_fails() {
        for repeats in [
            None,
            Some(
                serde_json::json!({"failed": {"from": format!("{}:{}", consts::PULL_HEAD, consts::OLDER_BASE), "jobs": ["linux:lint"], "pipeline": 41}}),
            ),
            Some(serde_json::json!({"rest_of_draft": {"tests": null}})),
        ] {
            let directory = tempfile::tempdir().unwrap();
            let ledger = Ledger::new(directory.path()).unwrap();
            let bridge = green_pull(&ledger);
            if let Some(repeats) = repeats {
                mutate_ledger_entry(
                    directory.path(),
                    consts::PULL_HEAD,
                    consts::OLDER_BASE,
                    |entry| {
                        entry.insert("repeats".to_owned(), repeats);
                    },
                );
            }
            bridge
                .report_status(consts::PULL_HEAD, "success", "old green", None)
                .unwrap();
            bridge.moved.borrow_mut().push("Cargo.lock".into());
            bridge
                .review_size_error
                .set(Some("review-size read failed"));
            verify_open_pulls_with(&bridge, &ledger, consts::CURRENT_BASE).unwrap();
            assert_eq!(bridge.statuses.borrow()[consts::PULL_HEAD].0, "pending");
            assert!(bridge.created_pipelines.borrow().is_empty());
        }
    }

    #[test]
    fn a_moved_unproven_carry_publishes_one_pending_across_repeated_size_errors() {
        let directory = tempfile::tempdir().unwrap();
        let ledger = Ledger::new(directory.path()).unwrap();
        let bridge = green_pull(&ledger);
        let head = consts::PULL_HEAD;
        mutate_ledger_entry(directory.path(), head, consts::OLDER_BASE, |entry| {
            entry.insert("pipeline_id".to_owned(), serde_json::Value::Null);
            entry.insert(
                "carried_from".to_owned(),
                serde_json::json!("missing-proof"),
            );
        });
        bridge
            .report_status(head, "success", "old green", None)
            .unwrap();
        bridge.status_log.borrow_mut().clear();
        bridge
            .review_size_error
            .set(Some("review-size read failed"));
        for _ in 0..2 {
            verify_open_pulls_with(&bridge, &ledger, consts::CURRENT_BASE).unwrap();
        }
        assert_eq!(bridge.statuses.borrow()[head].0, "pending");
        assert_eq!(bridge.status_log.borrow().len(), 1);
        assert!(bridge.created_pipelines.borrow().is_empty());
    }

    #[test]
    fn an_intersecting_advance_cannot_reuse_an_equal_verified_tree() {
        let directory = tempfile::tempdir().unwrap();
        let ledger = Ledger::new(directory.path()).unwrap();
        let bridge = green_pull(&ledger);
        bridge.moved.borrow_mut().push("Cargo.lock".into());
        bridge
            .tree_per_head
            .borrow_mut()
            .insert(consts::PULL_HEAD.into(), "prior-tree".into());
        verify_open_pulls_with(&bridge, &ledger, consts::CURRENT_BASE).unwrap();
        assert_eq!(bridge.created_pipelines.borrow().len(), 1);
        let entry = ledger
            .get(consts::PULL_HEAD, consts::CURRENT_BASE)
            .unwrap()
            .unwrap();
        assert_eq!(entry.state, VerificationState::Testing);
        assert_eq!(entry.carried_from, None);
    }

    fn disjoint_green_pull() -> (tempfile::TempDir, Ledger, FakeBridge) {
        let directory = tempfile::tempdir().unwrap();
        let ledger = Ledger::new(directory.path()).unwrap();
        let bridge = green_pull(&ledger);
        bridge.moved.borrow_mut().push("CHANGELOG.md".into());
        bridge
            .pull_changed
            .borrow_mut()
            .push("crates/consumer/src/lib.rs".into());
        (directory, ledger, bridge)
    }

    fn assert_no_verification_started(bridge: &FakeBridge) {
        assert!(bridge.created_pipelines.borrow().is_empty());
        assert!(bridge.pushes.borrow().is_empty());
        assert!(bridge.dispatches.borrow().is_empty());
    }

    #[test]
    fn carry_publication_skips_an_occupied_destination() {
        let (directory, ledger, bridge) = disjoint_green_pull();
        let head = consts::PULL_HEAD;
        let current = consts::CURRENT_BASE;
        let latest = ledger.latest_base(head).unwrap().unwrap();
        let other = Ledger::new(directory.path()).unwrap();
        let reserved = other.reserve(head, current, Scope::Full).unwrap();

        let pull = &bridge.pulls.borrow()[0];
        let error = moved_base_for(&bridge, &ledger, &mut None, pull, latest, current).unwrap_err();
        assert_eq!(
            error.to_string(),
            format!("verification {head}:{current} is already open")
        );
        assert_eq!(other.get(head, current).unwrap(), Some(reserved));
        assert_no_verification_started(&bridge);
        assert!(bridge.success_attempts.borrow().is_empty());
        assert!(bridge.statuses.borrow().is_empty());
    }

    #[test]
    fn carry_publication_retries_the_committed_verdict_after_restart() {
        let (directory, ledger, bridge) = disjoint_green_pull();
        let head = consts::PULL_HEAD;
        let current = consts::CURRENT_BASE;
        bridge.fail_next_success.set(true);
        verify_open_pulls_with(&bridge, &ledger, current).unwrap();
        assert_eq!(bridge.success_attempts.borrow().len(), 1);
        assert!(bridge.statuses.borrow().is_empty());
        assert_no_verification_started(&bridge);

        let reopened = Ledger::new(directory.path()).unwrap();
        let entry = reopened
            .get(head, current)
            .unwrap()
            .expect("carry must be durable before success publication");
        assert_eq!(entry.state, VerificationState::Verified);
        assert_eq!(entry.scope, Scope::Full);
        assert_eq!(entry.attempt, 1);
        assert_eq!(entry.pipeline_id, None);
        assert!(entry.base_advance.is_some());
        assert_eq!(
            entry.carried_from,
            Some(format!("{head}:{}", consts::OLDER_BASE))
        );
        assert_eq!(
            reopened.answering_pipeline(head, current).unwrap(),
            Some(41)
        );
        let detail = entry.detail.as_deref().unwrap();
        assert_eq!(bridge.success_attempts.borrow()[0], detail);

        verify_open_pulls_with(&bridge, &reopened, current).unwrap();
        assert_eq!(bridge.success_attempts.borrow().len(), 2);
        assert_eq!(bridge.success_attempts.borrow()[1], detail);
        assert_eq!(bridge.statuses.borrow()[head].0, "success");
        assert_eq!(bridge.statuses.borrow()[head].1, detail);
        assert_eq!(reopened.get(head, current).unwrap(), Some(entry));
        assert_no_verification_started(&bridge);
    }

    #[test]
    fn a_disjoint_green_head_keeps_success_and_records_exact_audit_receipt() {
        let (_directory, ledger, bridge) = disjoint_green_pull();
        let head = consts::PULL_HEAD;
        verify_open_pulls_with(&bridge, &ledger, consts::CURRENT_BASE).unwrap();
        verify_open_pulls_with(&bridge, &ledger, consts::CURRENT_BASE).unwrap();
        assert_eq!(bridge.pull_checks.borrow().len(), 2);
        assert_no_verification_started(&bridge);
        assert_eq!(bridge.statuses.borrow()[head].0, "success");
        let entry = ledger.get(head, consts::CURRENT_BASE).unwrap().unwrap();
        let receipt = entry.base_advance.unwrap();
        assert_eq!(receipt.head_sha, head);
        assert_eq!(receipt.base_1, consts::OLDER_BASE);
        assert_eq!(receipt.base_2, consts::CURRENT_BASE);
        assert_eq!(receipt.disjoint_check.classification(), "LOW_RISK_DISJOINT");
        assert_eq!(receipt.disjoint_check.merge_tree, Some("a".repeat(40)));
        assert_eq!(
            ledger
                .answering_pipeline(head, consts::CURRENT_BASE)
                .unwrap(),
            Some(41)
        );
        assert_eq!(
            bridge.pull_checks.borrow().last().unwrap().1,
            GitlabTarget::Pipeline(41)
        );
    }

    #[test]
    fn missing_graph_or_merge_proof_requires_a_fresh_whole_scope() {
        for graph_error in [true, false] {
            let directory = tempfile::tempdir().unwrap();
            let ledger = Ledger::new(directory.path()).unwrap();
            let bridge = green_pull(&ledger);
            bridge.graph_error.set(graph_error);
            bridge.merge_clean.set(graph_error);
            verify_open_pulls_with(&bridge, &ledger, consts::CURRENT_BASE).unwrap();
            let entry = ledger
                .get(consts::PULL_HEAD, consts::CURRENT_BASE)
                .unwrap()
                .unwrap();
            assert_eq!(entry.state, VerificationState::Testing);
            assert_eq!(entry.base_advance, None);
            assert_eq!(entry.repeats, None);
            assert_eq!(bridge.created_pipelines.borrow().len(), 1);
        }
    }

    #[test]
    fn a_missing_prior_green_starts_a_fresh_verification_on_current_base() {
        let directory = tempfile::tempdir().unwrap();
        let ledger = Ledger::new(directory.path()).unwrap();
        let bridge = FakeBridge::new(vec![super::super::command::TrustedAuthorValue::Id(1001)]);
        bridge.pulls.borrow_mut().push(pull_with(
            1,
            consts::PULL_HEAD,
            1001,
            "owner",
            Some("owner/repo"),
            Some(1001),
            true,
        ));
        verify_open_pulls_with(&bridge, &ledger, consts::CURRENT_BASE).unwrap();
        let entry = ledger
            .get(consts::PULL_HEAD, consts::CURRENT_BASE)
            .unwrap()
            .unwrap();
        assert_eq!(entry.state, VerificationState::Testing);
        assert_eq!(entry.repeats, None);
        assert_eq!(entry.base_advance, None);
        assert_eq!(bridge.created_pipelines.borrow().len(), 1);
    }

    #[test]
    fn a_passed_draft_still_dispatches_the_ready_github_run() {
        let directory = tempfile::tempdir().unwrap();
        let ledger = Ledger::new(directory.path()).unwrap();
        let pull = ready_pull();
        ledger
            .reserve(&pull.head_sha, "base", Scope::Draft)
            .unwrap();
        ledger.attach(&pull.head_sha, "base", 1, 41).unwrap();
        ledger
            .finish(
                &pull.head_sha,
                "base",
                1,
                41,
                VerificationState::Verified,
                None,
            )
            .unwrap();
        let dispatched = RefCell::new(Vec::new());
        let entry = admit_pull(&ledger, &pull, "base", |repository, branch, sha| {
            dispatched.borrow_mut().push((
                repository.to_owned(),
                branch.to_owned(),
                sha.to_owned(),
            ));
            Ok(())
        })
        .unwrap();
        assert_eq!(
            dispatched.borrow().as_slice(),
            [(
                "fork/kithara".to_owned(),
                "feature".to_owned(),
                pull.head_sha.clone(),
            )]
        );
        assert_eq!(entry.scope, Scope::Full);
        assert!(matches!(entry.repeats, Some(Repeat::RestOfDraft { .. })));
        admit_pull(&ledger, &pull, "base", |_, _, _| {
            panic!("a second tick must not dispatch another ready run")
        })
        .unwrap();
    }

    #[test]
    fn a_changed_head_or_base_does_not_reuse_draft_proof() {
        for (same_head, same_base) in [(false, true), (true, false)] {
            let directory = tempfile::tempdir().unwrap();
            let ledger = Ledger::new(directory.path()).unwrap();
            let mut pull = ready_pull();
            ledger
                .reserve(&pull.head_sha, "base", Scope::Draft)
                .unwrap();
            ledger.attach(&pull.head_sha, "base", 1, 41).unwrap();
            ledger
                .finish(
                    &pull.head_sha,
                    "base",
                    1,
                    41,
                    VerificationState::Verified,
                    None,
                )
                .unwrap();
            if !same_head {
                pull.head_sha = "b".repeat(40);
            }
            let base = if same_base { "base" } else { "new-base" };
            let entry = admit_pull(&ledger, &pull, base, |_, _, _| {
                panic!("a new key has no draft-to-ready transition")
            })
            .unwrap();
            assert_eq!(
                entry.repeats, None,
                "a different key cannot reuse draft proof"
            );
            assert_eq!(entry.attempt, 1);
        }
    }

    /// A `Draft -> Ready` move on unchanged `(head_sha, base_sha)` reuses
    /// answered draft jobs instead of recreating them. Only the ready run
    /// owned by the ready gate starts. Draft green totals do not identify ready
    /// scope, so that run is mandatory. Work is preserved, not the gate.
    #[test]
    fn a_same_head_ready_move_dispatches_once_and_reuses_every_job_the_draft_answered() {
        let directory = tempfile::tempdir().unwrap();
        let ledger = Ledger::new(directory.path()).unwrap();
        let bridge = FakeBridge::new(vec![super::super::command::TrustedAuthorValue::Id(1001)]);
        let head = consts::PULL_HEAD;
        bridge.pulls.borrow_mut().push(pull_with(
            1,
            head,
            1001,
            "owner",
            Some("owner/repo"),
            Some(1001),
            true,
        ));
        ledger
            .reserve(head, consts::CURRENT_BASE, Scope::Draft)
            .unwrap();
        ledger.attach(head, consts::CURRENT_BASE, 1, 41).unwrap();
        ledger
            .record_tests(head, consts::CURRENT_BASE, 1, "nightly")
            .unwrap();
        ledger
            .record_tree(head, consts::CURRENT_BASE, 1, "prior-tree")
            .unwrap();
        ledger
            .finish(
                head,
                consts::CURRENT_BASE,
                1,
                41,
                VerificationState::Verified,
                None,
            )
            .unwrap();
        bridge
            .tree_per_head
            .borrow_mut()
            .insert(head.to_owned(), "prior-tree".to_owned());

        verify_open_pulls_with(&bridge, &ledger, consts::CURRENT_BASE).unwrap();
        verify_open_pulls_with(&bridge, &ledger, consts::CURRENT_BASE).unwrap();
        *bridge.pipeline_state.borrow_mut() = PipelineObservation::Succeeded;
        verify_open_pulls_with(&bridge, &ledger, consts::CURRENT_BASE).unwrap();
        verify_open_pulls_with(&bridge, &ledger, consts::CURRENT_BASE).unwrap();

        assert_eq!(
            *bridge.dispatches.borrow(),
            [(
                "owner/repo".to_owned(),
                "feature-1".to_owned(),
                head.to_owned()
            )]
        );
        assert_eq!(bridge.pushes.borrow().len(), 1);
        assert_eq!(bridge.created_pipelines.borrow().len(), 1);
        assert_eq!(
            *bridge.created_runs.borrow(),
            [Some(Repeat::RestOfDraft {
                tests: Some("nightly".to_owned()),
                pipeline: Some(41),
            })]
        );
        let entry = ledger.get(head, consts::CURRENT_BASE).unwrap().unwrap();
        assert_eq!(entry.scope, Scope::Full);
        assert_eq!(entry.tree.as_deref(), Some("prior-tree"));
        assert_eq!(
            entry.repeats,
            Some(Repeat::RestOfDraft {
                tests: Some("nightly".to_owned()),
                pipeline: Some(41),
            })
        );
        assert_eq!(entry.state, VerificationState::Verified);
        assert_eq!(bridge.created_pipelines.borrow().len(), 1);
        assert_eq!(bridge.statuses.borrow()[head].0, "success");
    }

    #[test]
    fn a_successful_failed_retry_does_not_reopen_on_the_same_base() {
        let directory = tempfile::tempdir().unwrap();
        let ledger = Ledger::new(directory.path()).unwrap();
        let bridge = FakeBridge::new(vec![super::super::command::TrustedAuthorValue::Id(1001)]);
        let head = consts::PULL_HEAD;
        bridge.pulls.borrow_mut().push(pull_with(
            1,
            head,
            1001,
            "owner",
            Some("owner/repo"),
            Some(1001),
            true,
        ));
        ledger
            .reserve(head, consts::CURRENT_BASE, Scope::Full)
            .unwrap();
        ledger.attach(head, consts::CURRENT_BASE, 1, 41).unwrap();
        ledger.release(head, consts::CURRENT_BASE, 1, 41).unwrap();
        bridge
            .tree_per_head
            .borrow_mut()
            .insert(head.to_owned(), "retry-tree".to_owned());

        verify_open_pulls_with(&bridge, &ledger, consts::CURRENT_BASE).unwrap();
        *bridge.pipeline_state.borrow_mut() = PipelineObservation::Succeeded;
        verify_open_pulls_with(&bridge, &ledger, consts::CURRENT_BASE).unwrap();
        verify_open_pulls_with(&bridge, &ledger, consts::CURRENT_BASE).unwrap();

        let entry = ledger.get(head, consts::CURRENT_BASE).unwrap().unwrap();
        assert_eq!(entry.state, VerificationState::Verified);
        assert_eq!(entry.repeats, None);
        assert_eq!(*bridge.created_runs.borrow(), [None]);
        assert_eq!(bridge.created_pipelines.borrow().len(), 1);
        assert_eq!(bridge.statuses.borrow()[head].0, "success");
        assert!(ledger.whole_proof(head, consts::CURRENT_BASE).unwrap());
    }

    #[test]
    fn a_known_rest_of_draft_carries_across_a_disjoint_unchanged_tree() {
        let directory = tempfile::tempdir().unwrap();
        let ledger = Ledger::new(directory.path()).unwrap();
        let bridge = FakeBridge::new(vec![super::super::command::TrustedAuthorValue::Id(1001)]);
        let head = consts::PULL_HEAD;
        bridge.pulls.borrow_mut().push(pull_with(
            1,
            head,
            1001,
            "owner",
            Some("owner/repo"),
            Some(1001),
            true,
        ));
        ledger
            .reserve(head, consts::OLDER_BASE, Scope::Full)
            .unwrap();
        ledger
            .record_tree(head, consts::OLDER_BASE, 1, "prior-tree")
            .unwrap();
        ledger.attach(head, consts::OLDER_BASE, 1, 42).unwrap();
        ledger
            .finish(
                head,
                consts::OLDER_BASE,
                1,
                42,
                VerificationState::Verified,
                None,
            )
            .unwrap();
        mutate_ledger_entry(directory.path(), head, consts::OLDER_BASE, |entry| {
            entry.insert(
                "repeats".to_owned(),
                serde_json::json!({"rest_of_draft": {"tests": "nightly", "pipeline": 41}}),
            );
        });
        bridge.pipeline_recovered_scope.borrow_mut().insert(
            42,
            RecoveredScope::Rest {
                tests: BoundDraftTests::Block("nightly".into()),
                draft_jobs: crate::ci::partial::pattern(&["linux:lint".to_owned()]),
            },
        );
        bridge.moved.borrow_mut().push("CHANGELOG.md".into());
        bridge
            .pull_changed
            .borrow_mut()
            .push("crates/consumer/src/lib.rs".into());
        bridge
            .tree_per_head
            .borrow_mut()
            .insert(head.to_owned(), "prior-tree".to_owned());

        verify_open_pulls_with(&bridge, &ledger, consts::CURRENT_BASE).unwrap();

        let entry = ledger.get(head, consts::CURRENT_BASE).unwrap().unwrap();
        assert_eq!(entry.state, VerificationState::Verified);
        assert_eq!(
            entry.carried_from.as_deref(),
            Some(format!("{head}:{}", consts::OLDER_BASE).as_str())
        );
        assert!(bridge.created_pipelines.borrow().is_empty());
        assert_eq!(bridge.statuses.borrow()[head].0, "success");
        assert_eq!(
            bridge.pull_checks.borrow().last().unwrap().3,
            Some(Repeat::RestOfDraft {
                tests: Some("nightly".to_owned()),
                pipeline: Some(41),
            })
        );
        assert_eq!(
            bridge.pull_checks.borrow().last().unwrap().1,
            GitlabTarget::Pipeline(42)
        );

        for unavailable in [false, true] {
            let directory = tempfile::tempdir().unwrap();
            let ledger = Ledger::new(directory.path()).unwrap();
            let bridge = FakeBridge::new(vec![super::super::command::TrustedAuthorValue::Id(1001)]);
            let head = consts::PULL_HEAD;
            bridge.pulls.borrow_mut().push(pull_with(
                1,
                head,
                1001,
                "owner",
                Some("owner/repo"),
                Some(1001),
                true,
            ));
            ledger
                .reserve(head, consts::OLDER_BASE, Scope::Full)
                .unwrap();
            ledger
                .record_tree(head, consts::OLDER_BASE, 1, "prior-tree")
                .unwrap();
            ledger.attach(head, consts::OLDER_BASE, 1, 42).unwrap();
            ledger
                .finish(
                    head,
                    consts::OLDER_BASE,
                    1,
                    42,
                    VerificationState::Verified,
                    None,
                )
                .unwrap();
            if unavailable {
                bridge.full_scope_error.set(true);
            } else {
                bridge
                    .pipeline_recovered_scope
                    .borrow_mut()
                    .insert(42, RecoveredScope::Jobs);
            }
            bridge.moved.borrow_mut().push("CHANGELOG.md".into());
            bridge
                .pull_changed
                .borrow_mut()
                .push("crates/consumer/src/lib.rs".into());
            bridge
                .tree_per_head
                .borrow_mut()
                .insert(head.to_owned(), "prior-tree".to_owned());
            bridge
                .report_status(head, "success", "old green", None)
                .unwrap();
            verify_open_pulls_with(&bridge, &ledger, consts::CURRENT_BASE).unwrap();
            assert_eq!(bridge.statuses.borrow()[head].0, "pending");
            assert!(
                ledger
                    .get(head, consts::CURRENT_BASE)
                    .unwrap()
                    .is_none_or(|entry| entry.carried_from.is_none())
            );
        }
    }

    fn draft_pull(tests: Option<&str>) -> PullRequest {
        let mut pull = pull_with(
            1,
            consts::PULL_HEAD,
            1001,
            "owner",
            Some("owner/repo"),
            Some(1001),
            true,
        );
        pull.scope = Scope::Draft;
        pull.tests = Ok(tests.map(str::to_owned));
        pull
    }

    #[test]
    fn lost_draft_create_binds_pipeline_tests_after_the_pull_request_block_changes() {
        let directory = tempfile::tempdir().unwrap();
        let ledger = Ledger::new(directory.path()).unwrap();
        let bridge = FakeBridge::new(vec![super::super::command::TrustedAuthorValue::Id(1001)]);
        let head = consts::PULL_HEAD;
        bridge
            .tree_per_head
            .borrow_mut()
            .insert(head.to_owned(), "draft-tree".to_owned());
        *bridge.pulls.borrow_mut() = vec![draft_pull(Some("filter = \"x\""))];
        bridge.lose_create_response.set(true);

        verify_open_pulls_with(&bridge, &ledger, consts::CURRENT_BASE).unwrap();
        let lost = ledger.get(head, consts::CURRENT_BASE).unwrap().unwrap();
        assert_eq!(lost.pipeline_id, None);
        assert_eq!(lost.tests, None);
        assert_eq!(bridge.created_pipelines.borrow().len(), 1);

        *bridge.pulls.borrow_mut() = vec![draft_pull(Some("filter = \"all()\""))];
        verify_open_pulls_with(&bridge, &ledger, consts::CURRENT_BASE).unwrap();

        let recovered = ledger.get(head, consts::CURRENT_BASE).unwrap().unwrap();
        assert_eq!(recovered.pipeline_id, Some(42));
        assert_eq!(recovered.tests.as_deref(), Some("filter = \"x\""));
        assert_eq!(bridge.created_pipelines.borrow().len(), 1);

        ledger
            .finish(
                head,
                consts::CURRENT_BASE,
                recovered.attempt,
                42,
                VerificationState::Verified,
                None,
            )
            .unwrap();
        *bridge.pulls.borrow_mut() = vec![{
            let mut ready = draft_pull(Some("filter = \"all()\""));
            ready.scope = Scope::Full;
            ready
        }];
        *bridge.pipeline_state.borrow_mut() = PipelineObservation::Succeeded;
        verify_open_pulls_with(&bridge, &ledger, consts::CURRENT_BASE).unwrap();
        let full = ledger.get(head, consts::CURRENT_BASE).unwrap().unwrap();
        assert_eq!(
            full.repeats,
            Some(Repeat::RestOfDraft {
                tests: Some("filter = \"x\"".into()),
                pipeline: Some(42),
            }),
            "ready reuse keeps the pipeline block, not the edited pull request"
        );
    }

    #[test]
    fn same_scope_draft_recovery_reuses_the_pipeline_block() {
        let directory = tempfile::tempdir().unwrap();
        let ledger = Ledger::new(directory.path()).unwrap();
        let bridge = FakeBridge::new(vec![super::super::command::TrustedAuthorValue::Id(1001)]);
        bridge
            .tree_per_head
            .borrow_mut()
            .insert(consts::PULL_HEAD.to_owned(), "draft-tree".to_owned());
        *bridge.pulls.borrow_mut() = vec![draft_pull(Some("filter = \"x\""))];
        bridge.lose_create_response.set(true);

        verify_open_pulls_with(&bridge, &ledger, consts::CURRENT_BASE).unwrap();
        verify_open_pulls_with(&bridge, &ledger, consts::CURRENT_BASE).unwrap();

        let recovered = ledger
            .get(consts::PULL_HEAD, consts::CURRENT_BASE)
            .unwrap()
            .unwrap();
        assert_eq!(recovered.pipeline_id, Some(42));
        assert_eq!(recovered.tests.as_deref(), Some("filter = \"x\""));
        assert_eq!(bridge.created_pipelines.borrow().len(), 1);

        bridge
            .pipeline_recovered_scope
            .borrow_mut()
            .insert(42, RecoveredScope::Jobs);
        bridge
            .report_status(consts::PULL_HEAD, "success", "old green", None)
            .unwrap();
        *bridge.pipeline_state.borrow_mut() = PipelineObservation::Succeeded;
        verify_open_pulls_with(&bridge, &ledger, consts::CURRENT_BASE).unwrap();
        let reopened = ledger
            .get(consts::PULL_HEAD, consts::CURRENT_BASE)
            .unwrap()
            .unwrap();
        assert_eq!(reopened.state, VerificationState::Testing);
        assert_eq!(reopened.pipeline_id, None);
        assert_eq!(bridge.statuses.borrow()[consts::PULL_HEAD].0, "pending");
    }

    #[test]
    fn missing_draft_pipeline_variables_leave_scope_unbound() {
        let directory = tempfile::tempdir().unwrap();
        let ledger = Ledger::new(directory.path()).unwrap();
        let bridge = FakeBridge::new(vec![super::super::command::TrustedAuthorValue::Id(1001)]);
        bridge
            .tree_per_head
            .borrow_mut()
            .insert(consts::PULL_HEAD.to_owned(), "draft-tree".to_owned());
        *bridge.pulls.borrow_mut() = vec![draft_pull(Some("filter = \"x\""))];
        bridge.lose_create_response.set(true);

        verify_open_pulls_with(&bridge, &ledger, consts::CURRENT_BASE).unwrap();
        bridge
            .pipeline_draft_tests
            .borrow_mut()
            .insert(42, BoundDraftTests::Unknown);
        verify_open_pulls_with(&bridge, &ledger, consts::CURRENT_BASE).unwrap();

        let recovered = ledger
            .get(consts::PULL_HEAD, consts::CURRENT_BASE)
            .unwrap()
            .unwrap();
        assert_eq!(recovered.pipeline_id, Some(42));
        assert_eq!(recovered.tests, None);
    }

    #[test]
    fn a_draft_with_no_block_binds_proven_empty_pipeline_tests() {
        let directory = tempfile::tempdir().unwrap();
        let ledger = Ledger::new(directory.path()).unwrap();
        let bridge = FakeBridge::new(vec![super::super::command::TrustedAuthorValue::Id(1001)]);
        *bridge.pulls.borrow_mut() = vec![draft_pull(None)];

        verify_open_pulls_with(&bridge, &ledger, consts::CURRENT_BASE).unwrap();

        let entry = ledger
            .get(consts::PULL_HEAD, consts::CURRENT_BASE)
            .unwrap()
            .unwrap();
        assert_eq!(entry.pipeline_id, Some(42));
        assert_eq!(entry.tests.as_deref(), Some(""));
    }

    fn preserved_disjoint_pull(ledger: &Ledger) -> FakeBridge {
        let bridge = green_pull(ledger);
        let head = consts::PULL_HEAD;
        bridge.moved.borrow_mut().push("CHANGELOG.md".into());
        bridge
            .pull_changed
            .borrow_mut()
            .push("crates/consumer/src/lib.rs".into());
        verify_open_pulls_with(&bridge, ledger, consts::CURRENT_BASE).unwrap();
        assert_eq!(bridge.statuses.borrow()[head].0, "success");
        let preserved = ledger.get(head, consts::CURRENT_BASE).unwrap().unwrap();
        let receipt = preserved.base_advance.unwrap();
        assert_eq!(receipt.disjoint_check.classification(), "LOW_RISK_DISJOINT");
        assert_eq!(receipt.disjoint_check.merge_tree, Some("a".repeat(40)));
        bridge
    }

    fn mutate_ledger_entry(
        state_dir: &Path,
        head: &str,
        base: &str,
        mutate: impl FnOnce(&mut serde_json::Map<String, serde_json::Value>),
    ) {
        let path = state_dir.join("verification-ledger.json");
        let mut persisted: serde_json::Value =
            serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        let key = format!("{head}:{base}");
        let entry = persisted["verifications"][key.as_str()]
            .as_object_mut()
            .expect("ledger entry exists");
        mutate(entry);
        fs::write(&path, serde_json::to_vec_pretty(&persisted).unwrap()).unwrap();
    }

    /// A preserved `LOW_RISK_DISJOINT` receipt on `(PULL_HEAD, CURRENT_BASE)`
    /// does not satisfy the ready gate if independent Ready scope is withheld.
    /// That holds even when `merge_tree` matches.
    #[test]
    fn a_preserved_low_risk_disjoint_status_does_not_satisfy_the_ready_gate() {
        let directory = tempfile::tempdir().unwrap();
        let ledger = Ledger::new(directory.path()).unwrap();
        let bridge = preserved_disjoint_pull(&ledger);
        let head = consts::PULL_HEAD;
        let preserved_tree = "a".repeat(40);
        mutate_ledger_entry(directory.path(), head, consts::CURRENT_BASE, |entry| {
            entry.insert("scope".to_owned(), serde_json::json!("draft"));
        });
        let before = ledger.get(head, consts::CURRENT_BASE).unwrap().unwrap();
        assert_eq!(before.scope, Scope::Draft);
        assert_eq!(before.state, VerificationState::Verified);
        assert_eq!(
            before.base_advance.unwrap().disjoint_check.classification(),
            "LOW_RISK_DISJOINT"
        );
        bridge
            .tree_per_head
            .borrow_mut()
            .insert(head.to_owned(), preserved_tree.clone());

        verify_open_pulls_with(&bridge, &ledger, consts::CURRENT_BASE).unwrap();

        assert!(ledger.verified_tree(&preserved_tree).unwrap().is_none());
        assert_eq!(
            *bridge.dispatches.borrow(),
            [(
                "owner/repo".to_owned(),
                "feature-1".to_owned(),
                head.to_owned()
            )]
        );
        assert_eq!(bridge.created_pipelines.borrow().len(), 1);
        assert_eq!(bridge.created_pipelines.borrow()[0].1, head);
        assert_eq!(bridge.created_pipelines.borrow()[0].2, consts::CURRENT_BASE);
        assert_eq!(*bridge.created_runs.borrow(), [None]);
        assert_eq!(bridge.statuses.borrow()[head].0, "pending");
        let entry = ledger.get(head, consts::CURRENT_BASE).unwrap().unwrap();
        assert_eq!(entry.attempt, 2);
        assert_eq!(entry.scope, Scope::Full);
        assert_eq!(entry.state, VerificationState::Testing);
        assert_eq!(entry.repeats, None);
        assert_eq!(entry.carried_from, None);
        assert_eq!(entry.base_advance, None);
        assert_eq!(entry.tree.as_deref(), Some(preserved_tree.as_str()));
    }

    #[test]
    fn verified_rest_of_draft_without_source_pipeline_reopens_full() {
        let directory = tempfile::tempdir().unwrap();
        let ledger = Ledger::new(directory.path()).unwrap();
        let bridge = FakeBridge::new(vec![super::super::command::TrustedAuthorValue::Id(1001)]);
        let head = consts::PULL_HEAD;
        bridge.pulls.borrow_mut().push(pull_with(
            1,
            head,
            1001,
            "owner",
            Some("owner/repo"),
            Some(1001),
            true,
        ));
        ledger
            .reserve(head, consts::CURRENT_BASE, Scope::Full)
            .unwrap();
        ledger.attach(head, consts::CURRENT_BASE, 1, 42).unwrap();
        ledger
            .finish(
                head,
                consts::CURRENT_BASE,
                1,
                42,
                VerificationState::Verified,
                None,
            )
            .unwrap();
        mutate_ledger_entry(directory.path(), head, consts::CURRENT_BASE, |entry| {
            entry.insert(
                "repeats".to_owned(),
                serde_json::json!({"rest_of_draft": {"tests": null}}),
            );
        });
        bridge.pipeline_recovered_scope.borrow_mut().insert(
            42,
            RecoveredScope::Rest {
                tests: BoundDraftTests::Absent,
                draft_jobs: "/^(linux:lint)$/".into(),
            },
        );
        bridge
            .tree_per_head
            .borrow_mut()
            .insert(head.to_owned(), "ready-tree".to_owned());
        *bridge.pipeline_state.borrow_mut() = PipelineObservation::Succeeded;

        verify_open_pulls_with(&bridge, &ledger, consts::CURRENT_BASE).unwrap();

        let entry = ledger.get(head, consts::CURRENT_BASE).unwrap().unwrap();
        assert_eq!(entry.state, VerificationState::Testing);
        assert_eq!(entry.repeats, None);
        assert!(bridge.created_pipelines.borrow().is_empty());
        assert_eq!(bridge.statuses.borrow()[head].0, "pending");

        verify_open_pulls_with(&bridge, &ledger, consts::CURRENT_BASE).unwrap();

        let entry = ledger.get(head, consts::CURRENT_BASE).unwrap().unwrap();
        assert_eq!(entry.state, VerificationState::Testing);
        assert_eq!(entry.repeats, None);
        assert_eq!(bridge.created_pipelines.borrow().len(), 1);
        assert_eq!(*bridge.created_runs.borrow(), [None]);
        assert_eq!(bridge.statuses.borrow()[head].0, "pending");
    }

    #[test]
    fn running_failed_repeat_without_source_pipeline_reopens_full() {
        let directory = tempfile::tempdir().unwrap();
        let ledger = Ledger::new(directory.path()).unwrap();
        let bridge = FakeBridge::new(vec![super::super::command::TrustedAuthorValue::Id(1001)]);
        let head = consts::PULL_HEAD;
        bridge.pulls.borrow_mut().push(pull_with(
            1,
            head,
            1001,
            "owner",
            Some("owner/repo"),
            Some(1001),
            true,
        ));
        ledger
            .reserve(head, consts::CURRENT_BASE, Scope::Full)
            .unwrap();
        ledger.attach(head, consts::CURRENT_BASE, 1, 42).unwrap();
        mutate_ledger_entry(directory.path(), head, consts::CURRENT_BASE, |entry| {
            entry.insert(
                "repeats".to_owned(),
                serde_json::json!({"failed": {"from": format!("{head}:{}", consts::CURRENT_BASE), "jobs": ["linux:lint"], "pipeline": 41}}),
            );
        });
        bridge
            .pipeline_recovered_scope
            .borrow_mut()
            .insert(42, RecoveredScope::Jobs);
        bridge
            .tree_per_head
            .borrow_mut()
            .insert(head.to_owned(), "ready-tree".to_owned());

        verify_open_pulls_with(&bridge, &ledger, consts::CURRENT_BASE).unwrap();

        let entry = ledger.get(head, consts::CURRENT_BASE).unwrap().unwrap();
        assert_eq!(entry.state, VerificationState::Testing);
        assert_eq!(entry.repeats, None);
        assert!(bridge.created_pipelines.borrow().is_empty());
        assert_eq!(bridge.statuses.borrow()[head].0, "pending");

        verify_open_pulls_with(&bridge, &ledger, consts::CURRENT_BASE).unwrap();

        let entry = ledger.get(head, consts::CURRENT_BASE).unwrap().unwrap();
        assert_eq!(entry.state, VerificationState::Testing);
        assert_eq!(entry.repeats, None);
        assert_eq!(bridge.created_pipelines.borrow().len(), 1);
        assert_eq!(*bridge.created_runs.borrow(), [None]);
    }

    #[test]
    fn resume_under_a_changed_profile_runs_the_whole_current_plan() {
        let directory = tempfile::tempdir().unwrap();
        let ledger = Ledger::new(directory.path()).unwrap();
        let bridge = FakeBridge::new(vec![super::super::command::TrustedAuthorValue::Id(1001)]);
        let head = consts::PULL_HEAD;
        bridge.pulls.borrow_mut().push(pull_with(
            1,
            head,
            1001,
            "owner",
            Some("owner/repo"),
            Some(1001),
            true,
        ));
        ledger
            .reserve(head, consts::CURRENT_BASE, Scope::Full)
            .unwrap();
        ledger.attach(head, consts::CURRENT_BASE, 1, 42).unwrap();
        mutate_ledger_entry(directory.path(), head, consts::CURRENT_BASE, |entry| {
            entry.insert(
                "repeats".to_owned(),
                serde_json::json!({"failed": {"from": format!("{head}:{}", consts::CURRENT_BASE), "jobs": ["linux:lint"], "pipeline": 42}}),
            );
        });
        bridge
            .pipeline_recovered_scope
            .borrow_mut()
            .insert(42, RecoveredScope::Jobs);
        bridge
            .tree_per_head
            .borrow_mut()
            .insert(head.to_owned(), "ready-tree".to_owned());

        verify_open_pulls_with(&bridge, &ledger, consts::CURRENT_BASE).unwrap();
        verify_open_pulls_with(&bridge, &ledger, consts::CURRENT_BASE).unwrap();

        assert_eq!(*bridge.created_runs.borrow(), [None]);
        assert_eq!(
            ledger
                .get(head, consts::CURRENT_BASE)
                .unwrap()
                .unwrap()
                .repeats,
            None
        );
    }

    #[test]
    fn actual_full_scope_clears_obsolete_repeat_intent() {
        let directory = tempfile::tempdir().unwrap();
        let ledger = Ledger::new(directory.path()).unwrap();
        let bridge = FakeBridge::new(vec![super::super::command::TrustedAuthorValue::Id(1001)]);
        let head = consts::PULL_HEAD;
        bridge.pulls.borrow_mut().push(pull_with(
            1,
            head,
            1001,
            "owner",
            Some("owner/repo"),
            Some(1001),
            true,
        ));
        ledger
            .reserve(head, consts::CURRENT_BASE, Scope::Full)
            .unwrap();
        ledger.attach(head, consts::CURRENT_BASE, 1, 42).unwrap();
        mutate_ledger_entry(directory.path(), head, consts::CURRENT_BASE, |entry| {
            entry.insert(
                "repeats".to_owned(),
                serde_json::json!({"rest_of_draft": {"tests": null, "pipeline": 41}}),
            );
        });
        bridge
            .pipeline_recovered_scope
            .borrow_mut()
            .insert(42, RecoveredScope::Whole { draft: false });
        bridge
            .tree_per_head
            .borrow_mut()
            .insert(head.to_owned(), "ready-tree".to_owned());
        *bridge.pipeline_state.borrow_mut() = PipelineObservation::Succeeded;

        verify_open_pulls_with(&bridge, &ledger, consts::CURRENT_BASE).unwrap();
        verify_open_pulls_with(&bridge, &ledger, consts::CURRENT_BASE).unwrap();

        let entry = ledger.get(head, consts::CURRENT_BASE).unwrap().unwrap();
        assert_eq!(entry.repeats, None);
        assert_eq!(entry.state, VerificationState::Verified);
        assert!(ledger.whole_proof(head, consts::CURRENT_BASE).unwrap());
        assert!(bridge.created_pipelines.borrow().is_empty());

        ledger.retry(head, consts::CURRENT_BASE).unwrap();
        ledger.attach(head, consts::CURRENT_BASE, 2, 43).unwrap();
        bridge
            .pipeline_recovered_scope
            .borrow_mut()
            .insert(43, RecoveredScope::Jobs);
        bridge
            .report_status(head, "success", "old green", None)
            .unwrap();
        *bridge.pipeline_state.borrow_mut() = PipelineObservation::Succeeded;
        verify_open_pulls_with(&bridge, &ledger, consts::CURRENT_BASE).unwrap();
        let rejected = ledger.get(head, consts::CURRENT_BASE).unwrap().unwrap();
        assert_eq!(rejected.state, VerificationState::Testing);
        assert_eq!(rejected.pipeline_id, None);
        assert_eq!(bridge.statuses.borrow()[head].0, "pending");
        assert!(!ledger.whole_proof(head, consts::CURRENT_BASE).unwrap());

        let attempt = rejected.attempt;
        ledger
            .attach(head, consts::CURRENT_BASE, attempt, 44)
            .unwrap();
        mutate_ledger_entry(directory.path(), head, consts::CURRENT_BASE, |entry| {
            entry.insert(
                "repeats".to_owned(),
                serde_json::json!({"rest_of_draft": {"tests": "nightly", "pipeline": 41}}),
            );
        });
        bridge.pipeline_recovered_scope.borrow_mut().insert(
            44,
            RecoveredScope::Rest {
                tests: BoundDraftTests::Block("nightly".into()),
                draft_jobs: "/^(apple:ios-test)$/".into(),
            },
        );
        *bridge.pipeline_state.borrow_mut() = PipelineObservation::Succeeded;
        verify_open_pulls_with(&bridge, &ledger, consts::CURRENT_BASE).unwrap();
        let rest_rejected = ledger.get(head, consts::CURRENT_BASE).unwrap().unwrap();
        assert_eq!(rest_rejected.state, VerificationState::Testing);
        assert_eq!(rest_rejected.pipeline_id, None);
        assert_eq!(bridge.statuses.borrow()[head].0, "pending");
        assert!(!ledger.whole_proof(head, consts::CURRENT_BASE).unwrap());
    }

    #[test]
    fn unproven_verified_partial_publishes_pending_before_size_or_scope_errors() {
        for (size_error, scope_error) in [(true, false), (false, true)] {
            let directory = tempfile::tempdir().unwrap();
            let ledger = Ledger::new(directory.path()).unwrap();
            let bridge = FakeBridge::new(vec![super::super::command::TrustedAuthorValue::Id(1001)]);
            let head = consts::PULL_HEAD;
            bridge.pulls.borrow_mut().push(pull_with(
                1,
                head,
                1001,
                "owner",
                Some("owner/repo"),
                Some(1001),
                true,
            ));
            ledger
                .reserve(head, consts::CURRENT_BASE, Scope::Full)
                .unwrap();
            ledger.attach(head, consts::CURRENT_BASE, 1, 42).unwrap();
            ledger
                .finish(
                    head,
                    consts::CURRENT_BASE,
                    1,
                    42,
                    VerificationState::Verified,
                    None,
                )
                .unwrap();
            mutate_ledger_entry(directory.path(), head, consts::CURRENT_BASE, |entry| {
                entry.insert(
                    "repeats".to_owned(),
                    serde_json::json!({"failed": {"from": format!("{head}:{}", consts::CURRENT_BASE), "jobs": ["linux:lint"], "pipeline": 41}}),
                );
            });
            bridge
                .report_status(head, "success", "old green", None)
                .unwrap();
            if size_error {
                bridge
                    .review_size_error
                    .set(Some("review-size read failed"));
            }
            if scope_error {
                bridge.full_scope_error.set(true);
            }

            verify_open_pulls_with(&bridge, &ledger, consts::CURRENT_BASE).unwrap();

            assert_eq!(bridge.statuses.borrow()[head].0, "pending");
            assert_eq!(
                ledger
                    .get(head, consts::CURRENT_BASE)
                    .unwrap()
                    .unwrap()
                    .state,
                VerificationState::Verified
            );
        }

        for scope in [Scope::Full, Scope::Draft] {
            for unavailable in [false, true] {
                let directory = tempfile::tempdir().unwrap();
                let ledger = Ledger::new(directory.path()).unwrap();
                let bridge = green_pull(&ledger);
                let head = consts::PULL_HEAD;
                bridge.pulls.borrow_mut()[0].scope = scope;
                mutate_ledger_entry(directory.path(), head, consts::OLDER_BASE, |entry| {
                    entry.insert("scope".to_owned(), serde_json::to_value(scope).unwrap());
                    entry.insert("detail".to_owned(), serde_json::json!("cached success"));
                });
                if unavailable {
                    bridge.full_scope_error.set(true);
                } else {
                    bridge
                        .pipeline_recovered_scope
                        .borrow_mut()
                        .insert(41, RecoveredScope::Jobs);
                }
                bridge
                    .report_status(head, "success", "old green", None)
                    .unwrap();
                bridge.success_attempts.borrow_mut().clear();
                bridge
                    .review_size_error
                    .set(Some("review-size read failed"));
                verify_open_pulls_with(&bridge, &ledger, consts::OLDER_BASE).unwrap();
                assert_eq!(bridge.statuses.borrow()[head].0, "pending");
                assert_ne!(bridge.statuses.borrow()[head].0, "success");
                assert!(bridge.success_attempts.borrow().is_empty());
            }
        }

        let directory = tempfile::tempdir().unwrap();
        let ledger = Ledger::new(directory.path()).unwrap();
        let bridge = FakeBridge::new(vec![super::super::command::TrustedAuthorValue::Id(1001)]);
        let head = consts::PULL_HEAD;
        bridge.pulls.borrow_mut().push(pull_with(
            1,
            head,
            1001,
            "owner",
            Some("owner/repo"),
            Some(1001),
            true,
        ));
        ledger
            .reserve(head, consts::CURRENT_BASE, Scope::Full)
            .unwrap();
        ledger.attach(head, consts::CURRENT_BASE, 1, 42).unwrap();
        ledger
            .finish(
                head,
                consts::CURRENT_BASE,
                1,
                42,
                VerificationState::Verified,
                None,
            )
            .unwrap();
        mutate_ledger_entry(directory.path(), head, consts::CURRENT_BASE, |entry| {
            entry.insert(
                "repeats".to_owned(),
                serde_json::json!({"rest_of_draft": {"tests": null}}),
            );
        });
        bridge
            .report_status(head, "success", "old green", None)
            .unwrap();
        bridge
            .review_size_error
            .set(Some("review-size read failed"));

        verify_open_pulls_with(&bridge, &ledger, consts::CURRENT_BASE).unwrap();

        assert_eq!(bridge.statuses.borrow()[head].0, "pending");
    }

    #[test]
    fn same_tree_carry_keeps_answering_rest_repeats() {
        let directory = tempfile::tempdir().unwrap();
        let ledger = Ledger::new(directory.path()).unwrap();
        let bridge = FakeBridge::new(vec![super::super::command::TrustedAuthorValue::Id(1001)]);
        let source = consts::PULL_HEAD;
        let carried = consts::RETIRED_HEAD;
        *bridge.pulls.borrow_mut() = vec![
            pull_with(
                1,
                source,
                1001,
                "owner",
                Some("owner/repo"),
                Some(1001),
                true,
            ),
            pull_with(
                2,
                carried,
                1001,
                "owner",
                Some("owner/repo"),
                Some(1001),
                true,
            ),
        ];
        ledger
            .reserve(source, consts::CURRENT_BASE, Scope::Full)
            .unwrap();
        ledger
            .record_tree(source, consts::CURRENT_BASE, 1, "shared-tree")
            .unwrap();
        ledger.attach(source, consts::CURRENT_BASE, 1, 42).unwrap();
        ledger
            .finish(
                source,
                consts::CURRENT_BASE,
                1,
                42,
                VerificationState::Verified,
                None,
            )
            .unwrap();
        mutate_ledger_entry(directory.path(), source, consts::CURRENT_BASE, |entry| {
            entry.insert(
                "repeats".to_owned(),
                serde_json::json!({"rest_of_draft": {"tests": "nightly", "pipeline": 41}}),
            );
        });
        bridge.pipeline_recovered_scope.borrow_mut().insert(
            42,
            RecoveredScope::Rest {
                tests: BoundDraftTests::Block("nightly".into()),
                draft_jobs: crate::ci::partial::pattern(&["linux:lint".to_owned()]),
            },
        );
        bridge
            .tree_per_head
            .borrow_mut()
            .insert(carried.to_owned(), "shared-tree".to_owned());

        verify_open_pulls_with(&bridge, &ledger, consts::CURRENT_BASE).unwrap();

        let entry = ledger.get(carried, consts::CURRENT_BASE).unwrap().unwrap();
        assert_eq!(entry.state, VerificationState::Verified);
        assert_eq!(
            entry.carried_from.as_deref(),
            Some(format!("{source}:{}", consts::CURRENT_BASE).as_str())
        );
        assert_eq!(entry.repeats, None);
        assert_eq!(
            bridge.pull_checks.borrow().last().unwrap().3,
            Some(Repeat::RestOfDraft {
                tests: Some("nightly".to_owned()),
                pipeline: Some(41),
            })
        );
        assert_eq!(
            bridge.pull_checks.borrow().last().unwrap().1,
            GitlabTarget::Pipeline(42)
        );
        assert!(bridge.created_pipelines.borrow().is_empty());

        for (unavailable, cached_draft) in
            [(false, false), (true, false), (false, true), (true, true)]
        {
            let directory = tempfile::tempdir().unwrap();
            let ledger = Ledger::new(directory.path()).unwrap();
            let bridge = green_pull(&ledger);
            let source = consts::PULL_HEAD;
            let carried = consts::RETIRED_HEAD;
            *bridge.pulls.borrow_mut() = vec![pull_with(
                2,
                carried,
                1001,
                "owner",
                Some("owner/repo"),
                Some(1001),
                true,
            )];
            mutate_ledger_entry(directory.path(), source, consts::OLDER_BASE, |entry| {
                entry.insert("tree".to_owned(), serde_json::json!("shared-tree"));
            });
            if cached_draft {
                bridge.pulls.borrow_mut()[0].scope = Scope::Draft;
                ledger
                    .reserve(carried, consts::CURRENT_BASE, Scope::Draft)
                    .unwrap();
                ledger
                    .carry(
                        carried,
                        consts::CURRENT_BASE,
                        1,
                        &format!("{source}:{}", consts::OLDER_BASE),
                        "cached Full tree".to_owned(),
                    )
                    .unwrap();
                bridge
                    .report_status(carried, "success", "old green", None)
                    .unwrap();
                bridge.success_attempts.borrow_mut().clear();
                bridge
                    .review_size_error
                    .set(Some("review-size read failed"));
            }
            if unavailable {
                bridge.full_scope_error.set(true);
            } else {
                bridge
                    .pipeline_recovered_scope
                    .borrow_mut()
                    .insert(41, RecoveredScope::Jobs);
            }
            bridge
                .tree_per_head
                .borrow_mut()
                .insert(carried.to_owned(), "shared-tree".to_owned());
            verify_open_pulls_with(&bridge, &ledger, consts::CURRENT_BASE).unwrap();
            assert_eq!(bridge.statuses.borrow()[carried].0, "pending");
            if cached_draft {
                assert!(bridge.success_attempts.borrow().is_empty());
            } else {
                assert!(
                    ledger
                        .get(carried, consts::CURRENT_BASE)
                        .unwrap()
                        .is_none_or(|entry| entry.carried_from.is_none())
                );
            }
        }
    }

    #[test]
    fn carried_verified_row_reopens_when_source_partial_proof_is_unproven() {
        let (directory, ledger, bridge) = disjoint_green_pull();
        let head = consts::PULL_HEAD;
        verify_open_pulls_with(&bridge, &ledger, consts::CURRENT_BASE).unwrap();
        let carried = ledger.get(head, consts::CURRENT_BASE).unwrap().unwrap();
        assert_eq!(carried.state, VerificationState::Verified);
        assert_eq!(
            carried.carried_from.as_deref(),
            Some(format!("{head}:{}", consts::OLDER_BASE).as_str())
        );
        mutate_ledger_entry(directory.path(), head, consts::OLDER_BASE, |entry| {
            entry.insert(
                "repeats".to_owned(),
                serde_json::json!({"rest_of_draft": {"tests": null}}),
            );
        });
        bridge.created_pipelines.borrow_mut().clear();
        bridge.created_runs.borrow_mut().clear();
        bridge.pushes.borrow_mut().clear();
        bridge
            .tree_per_head
            .borrow_mut()
            .insert(head.to_owned(), "prior-tree".to_owned());
        bridge
            .report_status(head, "success", "old green", None)
            .unwrap();
        bridge
            .review_size_error
            .set(Some("review-size read failed"));

        verify_open_pulls_with(&bridge, &ledger, consts::CURRENT_BASE).unwrap();
        assert_eq!(bridge.statuses.borrow()[head].0, "pending");

        verify_open_pulls_with(&bridge, &ledger, consts::CURRENT_BASE).unwrap();
        assert_eq!(bridge.statuses.borrow()[head].0, "pending");

        let entry = ledger.get(head, consts::CURRENT_BASE).unwrap().unwrap();
        assert_eq!(entry.state, VerificationState::Testing);
        assert_eq!(entry.carried_from, None);
    }

    /// A `LOW_RISK_DISJOINT` check cannot promote a draft past the ready gate.
    /// `carry_forward` refuses draft-only proof. A draft turning ready across a
    /// disjoint base still dispatches the ready run and opens a full pipeline.
    #[test]
    fn a_disjoint_base_advance_cannot_promote_a_draft_past_the_ready_gate() {
        let directory = tempfile::tempdir().unwrap();
        let ledger = Ledger::new(directory.path()).unwrap();
        let bridge = FakeBridge::new(vec![super::super::command::TrustedAuthorValue::Id(1001)]);
        let head = consts::PULL_HEAD;
        bridge.pulls.borrow_mut().push(pull_with(
            1,
            head,
            1001,
            "owner",
            Some("owner/repo"),
            Some(1001),
            true,
        ));
        bridge.moved.borrow_mut().push("CHANGELOG.md".into());
        bridge
            .pull_changed
            .borrow_mut()
            .push("crates/consumer/src/lib.rs".into());
        ledger
            .reserve(head, consts::OLDER_BASE, Scope::Draft)
            .unwrap();
        ledger.attach(head, consts::OLDER_BASE, 1, 41).unwrap();
        ledger
            .finish(
                head,
                consts::OLDER_BASE,
                1,
                41,
                VerificationState::Verified,
                None,
            )
            .unwrap();
        let disjoint = crate::affected::DisjointCheck {
            domains_disjoint: true,
            merge_tree: Some("a".repeat(40)),
        };
        assert_eq!(disjoint.classification(), "LOW_RISK_DISJOINT");
        assert!(
            ledger
                .carry_forward(
                    head,
                    consts::OLDER_BASE,
                    consts::CURRENT_BASE,
                    "disjoint".to_owned(),
                    &disjoint,
                )
                .is_err()
        );

        verify_open_pulls_with(&bridge, &ledger, consts::CURRENT_BASE).unwrap();

        assert_eq!(
            *bridge.dispatches.borrow(),
            [(
                "owner/repo".to_owned(),
                "feature-1".to_owned(),
                head.to_owned()
            )]
        );
        assert_eq!(bridge.created_pipelines.borrow().len(), 1);
        assert!(ledger.get(head, consts::CURRENT_BASE).unwrap().is_none());
        let entry = ledger.get(head, consts::OLDER_BASE).unwrap().unwrap();
        assert_eq!(entry.scope, Scope::Full);
        assert_eq!(entry.state, VerificationState::Testing);
        assert_eq!(entry.base_advance, None);
    }

    /// A preserved `LOW_RISK_DISJOINT` receipt on `(PULL_HEAD, CURRENT_BASE)`
    /// does not satisfy full CI if an independent full-CI pipeline is withheld.
    /// That holds even when `merge_tree` matches. Red GitHub CI stays pending;
    /// green starts a fresh whole run.
    #[test]
    fn a_preserved_low_risk_disjoint_status_does_not_satisfy_full_ci() {
        for source_failed in [true, false] {
            let directory = tempfile::tempdir().unwrap();
            let ledger = Ledger::new(directory.path()).unwrap();
            let bridge = preserved_disjoint_pull(&ledger);
            let head = consts::PULL_HEAD;
            let preserved_tree = "a".repeat(40);
            mutate_ledger_entry(directory.path(), head, consts::CURRENT_BASE, |entry| {
                entry.remove("carried_from");
            });
            let before = ledger.get(head, consts::CURRENT_BASE).unwrap().unwrap();
            assert_eq!(before.state, VerificationState::Verified, "{source_failed}");
            assert_eq!(
                before.base_advance.unwrap().disjoint_check.classification(),
                "LOW_RISK_DISJOINT",
                "{source_failed}"
            );
            assert_eq!(
                ledger
                    .answering_pipeline(head, consts::CURRENT_BASE)
                    .unwrap(),
                None,
                "{source_failed}"
            );
            bridge
                .tree_per_head
                .borrow_mut()
                .insert(head.to_owned(), preserved_tree.clone());
            bridge.source_failed.set(source_failed);

            verify_open_pulls_with(&bridge, &ledger, consts::CURRENT_BASE).unwrap();

            if source_failed {
                assert!(
                    bridge.created_pipelines.borrow().is_empty(),
                    "{source_failed}"
                );
                assert!(bridge.pushes.borrow().is_empty(), "{source_failed}");
                let statuses = bridge.statuses.borrow();
                let (state, detail, _) = &statuses[head];
                assert_eq!(*state, "pending", "{source_failed}");
                assert!(detail.contains("GitHub CI failed"), "{detail}");
                assert_eq!(
                    bridge.pull_checks.borrow().last().unwrap().1,
                    GitlabTarget::Pending,
                    "{source_failed}"
                );
            } else {
                assert_eq!(
                    bridge.created_pipelines.borrow().len(),
                    1,
                    "{source_failed}"
                );
                assert_eq!(
                    bridge.created_pipelines.borrow()[0].1,
                    head,
                    "{source_failed}"
                );
                assert_eq!(
                    bridge.created_pipelines.borrow()[0].2,
                    consts::CURRENT_BASE,
                    "{source_failed}"
                );
                assert_eq!(*bridge.created_runs.borrow(), [None], "{source_failed}");
                assert_eq!(bridge.pushes.borrow().len(), 1, "{source_failed}");
                assert_eq!(
                    bridge.statuses.borrow()[head].0,
                    "pending",
                    "{source_failed}"
                );
            }
            let entry = ledger.get(head, consts::CURRENT_BASE).unwrap().unwrap();
            assert_eq!(entry.attempt, 2, "{source_failed}");
            assert_eq!(entry.state, VerificationState::Testing, "{source_failed}");
            assert_eq!(entry.repeats, None, "{source_failed}");
            assert_eq!(entry.carried_from, None, "{source_failed}");
            assert_eq!(entry.base_advance, None, "{source_failed}");
            if !source_failed {
                assert_eq!(
                    entry.tree.as_deref(),
                    Some(preserved_tree.as_str()),
                    "{source_failed}"
                );
            }
        }
    }

    /// Even on a disjoint base advance with a clean tree, withholding an
    /// independent full-CI pipeline blocks `LOW_RISK_DISJOINT` carry-forward.
    /// The full-CI gate stays in charge.
    #[test]
    fn a_disjoint_advance_without_an_answering_pipeline_does_not_satisfy_full_ci() {
        for source_failed in [true, false] {
            let directory = tempfile::tempdir().unwrap();
            let ledger = Ledger::new(directory.path()).unwrap();
            let bridge = FakeBridge::new(vec![super::super::command::TrustedAuthorValue::Id(1001)]);
            let head = consts::PULL_HEAD;
            bridge.pulls.borrow_mut().push(pull_with(
                1,
                head,
                1001,
                "owner",
                Some("owner/repo"),
                Some(1001),
                true,
            ));
            bridge.moved.borrow_mut().push("CHANGELOG.md".into());
            bridge
                .pull_changed
                .borrow_mut()
                .push("crates/consumer/src/lib.rs".into());
            ledger
                .reserve(head, consts::OLDER_BASE, Scope::Full)
                .unwrap();
            mutate_ledger_entry(directory.path(), head, consts::OLDER_BASE, |entry| {
                entry.insert("state".to_owned(), serde_json::json!("verified"));
                entry.insert(
                    "carried_from".to_owned(),
                    serde_json::json!("missing-proof"),
                );
                entry.insert(
                    "detail".to_owned(),
                    serde_json::json!("legacy carried result"),
                );
            });
            assert_eq!(
                ledger.answering_pipeline(head, consts::OLDER_BASE).unwrap(),
                None
            );
            let disjoint = crate::affected::DisjointCheck {
                domains_disjoint: true,
                merge_tree: Some("a".repeat(40)),
            };
            assert_eq!(disjoint.classification(), "LOW_RISK_DISJOINT");
            assert!(
                ledger
                    .carry_forward(
                        head,
                        consts::OLDER_BASE,
                        consts::CURRENT_BASE,
                        "disjoint".to_owned(),
                        &disjoint,
                    )
                    .is_err()
            );

            bridge.source_failed.set(source_failed);
            verify_open_pulls_with(&bridge, &ledger, consts::CURRENT_BASE).unwrap();

            if source_failed {
                assert!(
                    bridge.created_pipelines.borrow().is_empty(),
                    "{source_failed}"
                );
                assert!(bridge.pushes.borrow().is_empty(), "{source_failed}");
                let statuses = bridge.statuses.borrow();
                let (state, detail, _) = &statuses[head];
                assert_eq!(*state, "pending", "{source_failed}");
                assert!(detail.contains("GitHub CI failed"), "{detail}");
            } else {
                assert_eq!(
                    bridge.created_pipelines.borrow().len(),
                    1,
                    "{source_failed}"
                );
                assert_eq!(*bridge.created_runs.borrow(), [None], "{source_failed}");
                assert_eq!(bridge.pushes.borrow().len(), 1, "{source_failed}");
            }
            let entry = ledger.get(head, consts::CURRENT_BASE).unwrap().unwrap();
            assert_eq!(entry.repeats, None, "{source_failed}");
            assert_eq!(entry.carried_from, None, "{source_failed}");
            assert_eq!(entry.base_advance, None, "{source_failed}");
        }
    }

    /// A preserved `LOW_RISK_DISJOINT` receipt on `(PULL_HEAD, CURRENT_BASE)`
    /// cannot waive a merge conflict on that same pair when clean mergeability
    /// is withheld.
    #[test]
    fn a_preserved_low_risk_disjoint_status_does_not_waive_a_merge_conflict() {
        let directory = tempfile::tempdir().unwrap();
        let ledger = Ledger::new(directory.path()).unwrap();
        let bridge = preserved_disjoint_pull(&ledger);
        let head = consts::PULL_HEAD;
        let before = ledger.get(head, consts::CURRENT_BASE).unwrap().unwrap();
        assert_eq!(before.state, VerificationState::Verified);
        assert_eq!(
            before.base_advance.unwrap().disjoint_check.classification(),
            "LOW_RISK_DISJOINT"
        );

        bridge.merge_clean.set(false);
        bridge.judged_conflict.set(true);
        verify_open_pulls_with(&bridge, &ledger, consts::CURRENT_BASE).unwrap();

        let statuses = bridge.statuses.borrow();
        let (state, detail, _) = &statuses[head];
        assert_eq!(*state, "failure");
        assert!(
            detail.contains("does not merge into the verified base"),
            "{detail}"
        );
        assert!(bridge.created_pipelines.borrow().is_empty());
        assert!(bridge.pushes.borrow().is_empty());
        let entry = ledger.get(head, consts::CURRENT_BASE).unwrap().unwrap();
        assert_eq!(entry.attempt, 2);
        assert_eq!(entry.state, VerificationState::Rejected);
        assert_eq!(entry.carried_from, None);
        assert_eq!(entry.base_advance, None);
        assert_eq!(
            ledger
                .answering_pipeline(head, consts::CURRENT_BASE)
                .unwrap(),
            None
        );
        assert_eq!(
            bridge.pull_checks.borrow().last().unwrap().1,
            GitlabTarget::Pending
        );
    }

    #[test]
    fn verify_open_pulls_blocks_untrusted_author_id_even_if_login_matches() {
        let directory = tempfile::tempdir().unwrap();
        let ledger = Ledger::new(directory.path()).unwrap();
        let bridge = FakeBridge::new(vec![super::super::command::TrustedAuthorValue::Id(1001)]);
        let head = consts::PULL_HEAD;
        *bridge.pulls.borrow_mut() = vec![pull_with(
            1,
            head,
            2002,
            "trusted_login",
            Some("attacker/kithara"),
            Some(2002),
            false,
        )];

        verify_open_pulls_with(&bridge, &ledger, consts::CURRENT_BASE).unwrap();

        assert!(bridge.pushes.borrow().is_empty());
        assert!(bridge.dispatches.borrow().is_empty());
        assert!(bridge.created_pipelines.borrow().is_empty());
        assert!(ledger.get(head, consts::CURRENT_BASE).unwrap().is_none());
        let (state, detail, url) = &bridge.statuses.borrow()[head];
        assert_eq!(state, "pending");
        assert!(
            detail.contains("trusted_login") && detail.contains("id 2002"),
            "{detail}"
        );
        assert_eq!(*url, None);
        assert_eq!(
            *bridge.pull_checks.borrow(),
            [(head.to_owned(), GitlabTarget::Untrusted, Scope::Full, None)]
        );
    }

    #[test]
    fn verify_open_pulls_requires_trusted_head_repository_and_dispatches_exact_sha() {
        let directory = tempfile::tempdir().unwrap();
        let ledger = Ledger::new(directory.path()).unwrap();
        let bridge = FakeBridge::new(vec![super::super::command::TrustedAuthorValue::Id(1001)]);
        let third_party_sha = "1111111111111111111111111111111111111111";
        let deleted_fork_sha = "2222222222222222222222222222222222222222";
        let own_fork_sha = "3333333333333333333333333333333333333333";
        let upstream_sha = "4444444444444444444444444444444444444444";

        *bridge.pulls.borrow_mut() = vec![
            pull_with(
                10,
                third_party_sha,
                1001,
                "trusted",
                Some("stranger/kithara"),
                Some(9999),
                false,
            ),
            pull_with(11, deleted_fork_sha, 1001, "trusted", None, None, false),
            pull_with(
                12,
                own_fork_sha,
                1001,
                "trusted",
                Some("trusted/kithara"),
                Some(1001),
                false,
            ),
            pull_with(
                13,
                upstream_sha,
                1001,
                "trusted",
                Some("owner/repo"),
                Some(500),
                true,
            ),
        ];
        ledger
            .reserve(own_fork_sha, consts::CURRENT_BASE, Scope::Draft)
            .unwrap();

        verify_open_pulls_with(&bridge, &ledger, consts::CURRENT_BASE).unwrap();

        assert!(
            ledger
                .get(third_party_sha, consts::CURRENT_BASE)
                .unwrap()
                .is_none()
        );
        assert!(
            ledger
                .get(deleted_fork_sha, consts::CURRENT_BASE)
                .unwrap()
                .is_none()
        );
        assert_eq!(bridge.statuses.borrow()[third_party_sha].0, "pending");
        assert_eq!(bridge.statuses.borrow()[deleted_fork_sha].0, "pending");
        assert_eq!(
            *bridge.dispatches.borrow(),
            [(
                "trusted/kithara".to_owned(),
                "feature-12".to_owned(),
                own_fork_sha.to_owned(),
            )]
        );
        assert_eq!(bridge.created_pipelines.borrow().len(), 2);
        assert!(
            bridge
                .created_pipelines
                .borrow()
                .iter()
                .all(|(_, head, _)| head == own_fork_sha || head == upstream_sha)
        );
    }

    #[test]
    fn verify_open_pulls_fails_closed_before_statuses_and_sweep_on_variable_error() {
        let directory = tempfile::tempdir().unwrap();
        let ledger = Ledger::new(directory.path()).unwrap();
        let bridge = FakeBridge::new(vec![super::super::command::TrustedAuthorValue::Text(
            "$TRUSTED_AUTHOR_IDS".into(),
        )]);
        *bridge.variable.borrow_mut() = FakeVariable::Error("HTTP 502 Bad Gateway");
        *bridge.pulls.borrow_mut() = vec![pull_with(
            1,
            consts::PULL_HEAD,
            1001,
            "trusted",
            Some("owner/repo"),
            Some(1001),
            true,
        )];
        bridge.quarantine_refs.borrow_mut().push(quarantine_ref(
            consts::PULL_HEAD,
            consts::CURRENT_BASE,
            1,
            Scope::Full,
        ));

        let error = verify_open_pulls_with(&bridge, &ledger, consts::CURRENT_BASE).unwrap_err();
        assert!(error.to_string().contains("502"), "{error}");
        assert!(bridge.status_log.borrow().is_empty());
        assert!(bridge.pull_checks.borrow().is_empty());
        assert!(bridge.pushes.borrow().is_empty());
        assert!(bridge.dispatches.borrow().is_empty());
        assert_eq!(bridge.sweep_list_calls.get(), 0);
        assert!(bridge.cancelled_refs.borrow().is_empty());
        assert!(bridge.deleted_refs.borrow().is_empty());
    }

    #[test]
    fn verify_open_pulls_preserves_refs_on_404_variable_and_sweeps_on_200_removal() {
        let directory = tempfile::tempdir().unwrap();
        let ledger = Ledger::new(directory.path()).unwrap();
        let bridge = FakeBridge::new(vec![super::super::command::TrustedAuthorValue::Text(
            "$TRUSTED_AUTHOR_IDS".into(),
        )]);
        let live_head = consts::PULL_HEAD;
        let retired_ref =
            quarantine_ref(consts::RETIRED_HEAD, consts::CURRENT_BASE, 1, Scope::Full);
        bridge
            .quarantine_refs
            .borrow_mut()
            .push(retired_ref.clone());
        *bridge.pulls.borrow_mut() = vec![pull_with(
            1,
            live_head,
            1001,
            "trusted",
            Some("owner/repo"),
            Some(1001),
            true,
        )];

        // Tick 1: trusted with variable -> creates quarantine ref and sweeps closed PR ref.
        *bridge.variable.borrow_mut() = FakeVariable::Value(Some("1001".into()));
        verify_open_pulls_with(&bridge, &ledger, consts::CURRENT_BASE).unwrap();
        let live_ref = quarantine_ref(live_head, consts::CURRENT_BASE, 1, Scope::Full);
        assert_eq!(*bridge.deleted_refs.borrow(), [retired_ref]);
        assert!(bridge.quarantine_refs.borrow().contains(&live_ref));

        // Tick 2: variable returns 404 (None) -> stops new pushes/dispatches, skips sweep on open PR.
        bridge.cancelled_refs.borrow_mut().clear();
        bridge.deleted_refs.borrow_mut().clear();
        let extra_retired =
            quarantine_ref(consts::RETIRED_HEAD, consts::CURRENT_BASE, 2, Scope::Full);
        bridge
            .quarantine_refs
            .borrow_mut()
            .push(extra_retired.clone());
        *bridge.variable.borrow_mut() = FakeVariable::Value(None);
        verify_open_pulls_with(&bridge, &ledger, consts::CURRENT_BASE).unwrap();
        assert_eq!(bridge.pushes.borrow().len(), 1);
        assert_eq!(bridge.statuses.borrow()[live_head].0, "pending");
        assert!(bridge.quarantine_refs.borrow().contains(&live_ref));
        assert_eq!(
            bridge.cancelled_refs.borrow().as_slice(),
            std::slice::from_ref(&extra_retired)
        );
        assert_eq!(*bridge.deleted_refs.borrow(), [extra_retired]);

        // Tick 3: variable returns 200 without 1001 -> open PR ref is cancelled and swept.
        bridge.cancelled_refs.borrow_mut().clear();
        bridge.deleted_refs.borrow_mut().clear();
        *bridge.variable.borrow_mut() = FakeVariable::Value(Some(String::new()));
        verify_open_pulls_with(&bridge, &ledger, consts::CURRENT_BASE).unwrap();
        assert_eq!(
            bridge.cancelled_refs.borrow().as_slice(),
            std::slice::from_ref(&live_ref)
        );
        assert_eq!(*bridge.deleted_refs.borrow(), [live_ref]);
        assert!(bridge.quarantine_refs.borrow().is_empty());
    }

    #[test]
    fn verify_open_pulls_same_sha_trusted_wins_and_revocation_restores_across_size_error() {
        for trusted_first in [true, false] {
            let directory = tempfile::tempdir().unwrap();
            let ledger = Ledger::new(directory.path()).unwrap();
            let bridge = FakeBridge::new(vec![super::super::command::TrustedAuthorValue::Text(
                "$TRUSTED_AUTHOR_IDS".into(),
            )]);
            let shared_sha = consts::PULL_HEAD;
            let carried_sha = "5555555555555555555555555555555555555555";
            bridge
                .tree_per_head
                .borrow_mut()
                .insert(shared_sha.to_owned(), "shared-tree".to_owned());
            bridge
                .tree_per_head
                .borrow_mut()
                .insert(carried_sha.to_owned(), "shared-tree".to_owned());

            let trusted_pull = pull_with(
                1,
                shared_sha,
                1001,
                "trusted",
                Some("owner/repo"),
                Some(1001),
                true,
            );
            let untrusted_same_sha = pull_with(
                2,
                shared_sha,
                2002,
                "untrusted",
                Some("untrusted/kithara"),
                Some(2002),
                false,
            );
            let carried_pull = pull_with(
                3,
                carried_sha,
                1001,
                "trusted",
                Some("owner/repo"),
                Some(1001),
                true,
            );

            // Tick 1: trusted PR succeeds (shared_sha from pipeline);
            // untrusted PR on shared_sha stays behind in both iteration orders.
            *bridge.variable.borrow_mut() = FakeVariable::Value(Some("1001".into()));
            *bridge.pipeline_state.borrow_mut() = PipelineObservation::Succeeded;
            *bridge.pulls.borrow_mut() = if trusted_first {
                vec![trusted_pull.clone(), untrusted_same_sha.clone()]
            } else {
                vec![untrusted_same_sha.clone(), trusted_pull.clone()]
            };

            // Start pipeline (Testing), then observe Succeeded.
            verify_open_pulls_with(&bridge, &ledger, consts::CURRENT_BASE).unwrap();
            assert_eq!(bridge.statuses.borrow()[shared_sha].0, "pending");
            verify_open_pulls_with(&bridge, &ledger, consts::CURRENT_BASE).unwrap();
            assert_eq!(bridge.statuses.borrow()[shared_sha].0, "success");
            assert!(
                bridge
                    .pull_checks
                    .borrow()
                    .iter()
                    .all(|(sha, target, _, _)| {
                        sha != shared_sha || *target == GitlabTarget::Pipeline(42)
                    }),
                "untrusted PR must not publish GitlabTarget::Untrusted checks for shared SHA"
            );

            // Second PR on the same checked tree settles cleanly with carry_verified_tree.
            *bridge.pulls.borrow_mut() = vec![
                trusted_pull.clone(),
                untrusted_same_sha.clone(),
                carried_pull.clone(),
            ];
            verify_open_pulls_with(&bridge, &ledger, consts::CURRENT_BASE).unwrap();
            assert_eq!(bridge.statuses.borrow()[carried_sha].0, "success");
            assert_eq!(bridge.created_pipelines.borrow().len(), 1);

            // Tick 2: revoke 1001 AND fail review_size -> pending MUST still overwrite success.
            *bridge.variable.borrow_mut() = FakeVariable::Value(Some(String::new()));
            bridge.review_size_error.set(Some("git object missing"));
            *bridge.pulls.borrow_mut() = vec![trusted_pull.clone(), carried_pull.clone()];
            verify_open_pulls_with(&bridge, &ledger, consts::CURRENT_BASE).unwrap();
            assert_eq!(bridge.statuses.borrow()[shared_sha].0, "pending");
            assert_eq!(bridge.statuses.borrow()[carried_sha].0, "pending");

            // Tick 3: restore 1001 while review_size STILL fails -> settled verdicts
            // (both pipeline-backed and carried) MUST restore success before size?.
            *bridge.variable.borrow_mut() = FakeVariable::Value(Some("1001".into()));
            verify_open_pulls_with(&bridge, &ledger, consts::CURRENT_BASE).unwrap();
            assert_eq!(bridge.statuses.borrow()[shared_sha].0, "success");
            assert_eq!(
                bridge.statuses.borrow()[shared_sha].2.as_deref(),
                Some(bridge.config.gitlab_pipeline_url(42).as_str())
            );
            assert_eq!(bridge.statuses.borrow()[carried_sha].0, "success");
            assert_eq!(bridge.statuses.borrow()[carried_sha].2, None);
            assert_eq!(bridge.created_pipelines.borrow().len(), 1);

            // Tick 4: clear review_size error -> steady-state stays green with no extra pipeline.
            bridge.review_size_error.set(None);
            verify_open_pulls_with(&bridge, &ledger, consts::CURRENT_BASE).unwrap();
            assert_eq!(bridge.statuses.borrow()[shared_sha].0, "success");
            assert_eq!(bridge.statuses.borrow()[carried_sha].0, "success");
            assert_eq!(bridge.created_pipelines.borrow().len(), 1);
        }
    }

    #[test]
    fn a_draft_turning_ready_mid_run_posts_success_once_its_full_run_passes() {
        let directory = tempfile::tempdir().unwrap();
        let ledger = Ledger::new(directory.path()).unwrap();
        let bridge = FakeBridge::new(vec![super::super::command::TrustedAuthorValue::Id(1001)]);
        let mut pull = pull_with(
            1,
            consts::PULL_HEAD,
            1001,
            "trusted",
            Some("owner/repo"),
            Some(1001),
            true,
        );
        pull.scope = Scope::Draft;
        *bridge.pulls.borrow_mut() = vec![pull.clone()];

        // Tick 1: draft starts pipeline 42 and stays pending.
        verify_open_pulls_with(&bridge, &ledger, consts::CURRENT_BASE).unwrap();
        assert_eq!(bridge.created_pipelines.borrow().len(), 1);
        assert_eq!(bridge.statuses.borrow()[consts::PULL_HEAD].0, "pending");

        // Tick 2: PR turns ready while pipeline 42 is still running -> keep draft try with turned_ready.
        pull.scope = Scope::Full;
        *bridge.pulls.borrow_mut() = vec![pull.clone()];
        verify_open_pulls_with(&bridge, &ledger, consts::CURRENT_BASE).unwrap();
        let kept = ledger
            .get(consts::PULL_HEAD, consts::CURRENT_BASE)
            .unwrap()
            .unwrap();
        assert_eq!(
            (
                kept.scope,
                kept.attempt,
                kept.pipeline_id,
                kept.turned_ready
            ),
            (Scope::Draft, 1, Some(42), true)
        );
        assert_eq!(bridge.created_pipelines.borrow().len(), 1);
        assert_eq!(bridge.statuses.borrow()[consts::PULL_HEAD].0, "pending");

        // Tick 3: draft pipeline 42 passes -> stays pending waiting for the full run.
        *bridge.pipeline_state.borrow_mut() = PipelineObservation::Succeeded;
        verify_open_pulls_with(&bridge, &ledger, consts::CURRENT_BASE).unwrap();
        let finished_draft = ledger
            .get(consts::PULL_HEAD, consts::CURRENT_BASE)
            .unwrap()
            .unwrap();
        assert_eq!(finished_draft.state, VerificationState::Verified);
        assert_eq!(bridge.statuses.borrow()[consts::PULL_HEAD].0, "pending");
        assert!(
            bridge.statuses.borrow()[consts::PULL_HEAD]
                .1
                .contains("the full run of the same merge follows")
        );

        // Tick 4: next tick reopens as Scope::Full try 2, clears turned_ready, and starts pipeline 43.
        *bridge.pipeline_state.borrow_mut() = PipelineObservation::Running;
        verify_open_pulls_with(&bridge, &ledger, consts::CURRENT_BASE).unwrap();
        let reopened = ledger
            .get(consts::PULL_HEAD, consts::CURRENT_BASE)
            .unwrap()
            .unwrap();
        assert_eq!(
            (
                reopened.scope,
                reopened.attempt,
                reopened.pipeline_id,
                reopened.turned_ready
            ),
            (Scope::Full, 2, Some(43), false)
        );
        assert_eq!(bridge.created_pipelines.borrow().len(), 2);
        assert_eq!(bridge.statuses.borrow()[consts::PULL_HEAD].0, "pending");

        // Tick 5: full pipeline 43 passes -> posts success without the draft follow-up suffix.
        *bridge.pipeline_state.borrow_mut() = PipelineObservation::Succeeded;
        verify_open_pulls_with(&bridge, &ledger, consts::CURRENT_BASE).unwrap();
        let (state, detail, url) = &bridge.statuses.borrow()[consts::PULL_HEAD];
        assert_eq!(state, "success");
        assert!(
            !detail.contains("the full run of the same merge follows"),
            "{detail}"
        );
        assert_eq!(
            url.as_deref(),
            Some(bridge.config.gitlab_pipeline_url(43).as_str())
        );
    }

    #[test]
    fn stale_turned_ready_on_persisted_full_entry_recovers_to_success() {
        let directory = tempfile::tempdir().unwrap();
        let key = format!("{}:{}", consts::PULL_HEAD, consts::CURRENT_BASE);
        let detail = "GitLab pipeline 2355416 passed merged with release 04fcb5a0a197; the full run of the same merge follows";
        let persisted = serde_json::json!({
            "verifications": {
                key: {
                    "state": "verified",
                    "attempt": 2,
                    "pipeline_id": 2355416,
                    "announced": true,
                    "detail": detail,
                    "scope": "full",
                    "updated_at": 1,
                    "turned_ready": true
                }
            }
        });
        fs::write(
            directory.path().join("verification-ledger.json"),
            serde_json::to_vec_pretty(&persisted).unwrap(),
        )
        .unwrap();

        let ledger = Ledger::new(directory.path()).unwrap();
        let entry = ledger
            .get(consts::PULL_HEAD, consts::CURRENT_BASE)
            .unwrap()
            .unwrap();
        assert_eq!(settled_status(&entry), Some(("success", detail)));

        let mut draft_entry = entry.clone();
        draft_entry.scope = Scope::Draft;
        assert_eq!(settled_status(&draft_entry), Some(("pending", detail)));

        let bridge = FakeBridge::new(vec![super::super::command::TrustedAuthorValue::Id(1001)]);
        *bridge.pulls.borrow_mut() = vec![pull_with(
            1,
            consts::PULL_HEAD,
            1001,
            "trusted",
            Some("owner/repo"),
            Some(1001),
            true,
        )];
        *bridge.pipeline_state.borrow_mut() = PipelineObservation::Succeeded;
        verify_open_pulls_with(&bridge, &ledger, consts::CURRENT_BASE).unwrap();
        let (state, posted_detail, url) = bridge.statuses.borrow()[consts::PULL_HEAD].clone();
        assert_eq!(state, "success");
        assert!(
            !posted_detail.contains("the full run of the same merge follows"),
            "{posted_detail}"
        );
        assert_eq!(
            url.as_deref(),
            Some(bridge.config.gitlab_pipeline_url(2355416).as_str())
        );
        assert!(bridge.created_pipelines.borrow().is_empty());

        bridge.statuses.borrow_mut().clear();
        bridge.review_size_error.set(Some("git object missing"));
        verify_open_pulls_with(&bridge, &ledger, consts::CURRENT_BASE).unwrap();
        let (fallback_state, _, fallback_url) = bridge.statuses.borrow()[consts::PULL_HEAD].clone();
        assert_eq!(fallback_state, "success");
        assert_eq!(
            fallback_url.as_deref(),
            Some(bridge.config.gitlab_pipeline_url(2355416).as_str())
        );
    }

    #[test]
    fn a_released_turned_ready_draft_does_not_redispatch_github_ci_on_the_next_tick() {
        let directory = tempfile::tempdir().unwrap();
        let ledger = Ledger::new(directory.path()).unwrap();
        let bridge = FakeBridge::new(vec![super::super::command::TrustedAuthorValue::Id(1001)]);
        let mut pull = pull_with(
            1,
            consts::PULL_HEAD,
            1001,
            "trusted",
            Some("trusted/kithara"),
            Some(1001),
            false,
        );
        pull.scope = Scope::Draft;
        *bridge.pulls.borrow_mut() = vec![pull.clone()];

        // Tick 1: draft starts pipeline 42 with no ready dispatch.
        verify_open_pulls_with(&bridge, &ledger, consts::CURRENT_BASE).unwrap();
        assert_eq!(bridge.created_pipelines.borrow().len(), 1);
        assert!(bridge.dispatches.borrow().is_empty());

        // Tick 2: PR turns ready mid-run -> single GitHub CI dispatch and turned_ready = true.
        pull.scope = Scope::Full;
        *bridge.pulls.borrow_mut() = vec![pull.clone()];
        verify_open_pulls_with(&bridge, &ledger, consts::CURRENT_BASE).unwrap();
        assert_eq!(bridge.dispatches.borrow().len(), 1);
        let kept = ledger
            .get(consts::PULL_HEAD, consts::CURRENT_BASE)
            .unwrap()
            .unwrap();
        assert_eq!(
            (
                kept.scope,
                kept.attempt,
                kept.pipeline_id,
                kept.turned_ready
            ),
            (Scope::Draft, 1, Some(42), true)
        );

        // Tick 3: source CI fails -> hold_for_source releases pipeline 42 while keeping turned_ready.
        bridge.source_failed.set(true);
        verify_open_pulls_with(&bridge, &ledger, consts::CURRENT_BASE).unwrap();
        let stopped = quarantine_ref(consts::PULL_HEAD, consts::CURRENT_BASE, 1, Scope::Draft);
        // The source hold cancels first; the sweep checks cancellation again
        // before deleting the now-superseded attempt's ref.
        assert_eq!(
            *bridge.cancelled_refs.borrow(),
            [stopped.clone(), stopped.clone()]
        );
        assert_eq!(*bridge.deleted_refs.borrow(), [stopped]);
        assert_eq!(bridge.dispatches.borrow().len(), 1);
        let released = ledger
            .get(consts::PULL_HEAD, consts::CURRENT_BASE)
            .unwrap()
            .unwrap();
        assert_eq!(
            (
                released.scope,
                released.attempt,
                released.pipeline_id,
                released.turned_ready
            ),
            (Scope::Draft, 2, None, true)
        );

        // Tick 4: next tick promotes Draft -> Full without re-dispatching GitHub CI.
        verify_open_pulls_with(&bridge, &ledger, consts::CURRENT_BASE).unwrap();
        assert_eq!(bridge.dispatches.borrow().len(), 1);
        assert_eq!(bridge.created_pipelines.borrow().len(), 1);
        let promoted = ledger
            .get(consts::PULL_HEAD, consts::CURRENT_BASE)
            .unwrap()
            .unwrap();
        assert_eq!(
            (
                promoted.scope,
                promoted.attempt,
                promoted.pipeline_id,
                promoted.turned_ready
            ),
            (Scope::Full, 3, None, false)
        );

        // Tick 5: source CI recovers -> full pipeline 43 starts without re-dispatching GitHub CI.
        bridge.source_failed.set(false);
        verify_open_pulls_with(&bridge, &ledger, consts::CURRENT_BASE).unwrap();
        assert_eq!(bridge.dispatches.borrow().len(), 1);
        assert_eq!(bridge.created_pipelines.borrow().len(), 2);

        // Tick 6: full pipeline 43 passes -> posts success cleanly.
        *bridge.pipeline_state.borrow_mut() = PipelineObservation::Succeeded;
        verify_open_pulls_with(&bridge, &ledger, consts::CURRENT_BASE).unwrap();
        assert_eq!(bridge.dispatches.borrow().len(), 1);
        let (state, detail, url) = bridge.statuses.borrow()[consts::PULL_HEAD].clone();
        assert_eq!(state, "success");
        assert!(
            !detail.contains("the full run of the same merge follows"),
            "{detail}"
        );
        assert_eq!(
            url.as_deref(),
            Some(bridge.config.gitlab_pipeline_url(43).as_str())
        );
    }

    #[test]
    fn reconcile_rotates_oversized_bridge_log_under_state_lock() {
        let directory = tempfile::tempdir().unwrap();
        let state = directory.path().join("state");
        fs::create_dir_all(&state).unwrap();
        let log = directory.path().join("bridge.log");
        fs::write(&log, b"previous bridge tick output").unwrap();

        let mut reconciled = false;
        run_with_log_rotation(&state, Some((&log, 8)), || {
            assert_eq!(fs::read(&log).unwrap(), b"");
            assert_eq!(
                fs::read(directory.path().join("bridge.log.1")).unwrap(),
                b"previous bridge tick output"
            );
            reconciled = true;
            Ok(())
        })
        .unwrap();

        assert!(reconciled);
    }

    #[test]
    fn reconcile_continues_when_bridge_log_rotation_fails_then_surfaces_error() {
        let directory = tempfile::tempdir().unwrap();
        let state = directory.path().join("state");
        fs::create_dir_all(&state).unwrap();
        let log = directory.path().join("bridge.log");
        fs::create_dir_all(log.join("current")).unwrap();

        let mut reconciled = false;
        let error = run_with_log_rotation(&state, Some((&log, 0)), || {
            reconciled = true;
            Ok(())
        })
        .unwrap_err();

        assert!(reconciled);
        assert!(error.to_string().contains("opening log for rotation"));
    }
}
