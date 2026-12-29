use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, OpenOptions},
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, bail, ensure};
use kithara_devtools::{
    common::timestamp::unix_time_secs,
    lock::{FileLock, Wait},
    publication::replace_file,
};
use serde::{Deserialize, Serialize};

use super::{
    model::{PullRequest, Scope, VerificationState},
    placement::{Cancellation, Execution, Placement, StopReport},
};
use crate::affected::DisjointCheck;

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct LedgerEntry {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) execution: Option<Execution>,
    pub(super) state: VerificationState,
    pub(super) attempt: u64,
    pub(super) pipeline_id: Option<u64>,
    pub(super) announced: bool,
    pub(super) detail: Option<String>,
    #[serde(default)]
    pub(super) scope: Scope,
    updated_at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) tree: Option<String>,
    /// Work omitted because an earlier run on the same head covered it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) repeats: Option<Repeat>,
    /// Test block run by a draft; omitted when it turns ready.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) tests: Option<String>,
    /// Verification whose verdict this entry reuses without a pipeline.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) carried_from: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(super) turned_ready: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) base_advance: Option<BaseAdvance>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct BaseAdvance {
    pub(super) head_sha: String,
    pub(super) base_1: String,
    pub(super) base_2: String,
    pub(super) disjoint_check: DisjointCheck,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum Repeat {
    /// The passed Draft run and its test scope. `pipeline` identifies that run.
    /// Ready reads the successful jobs. A missing ID gives no reuse evidence.
    RestOfDraft {
        tests: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pipeline: Option<u64>,
    },
    /// Work not yet answered by the source pipeline.
    Failed {
        from: String,
        jobs: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pipeline: Option<u64>,
    },
}

impl Repeat {
    /// Partial proof with no source pipeline cannot reuse earlier jobs.
    pub(super) fn missing_source(&self) -> bool {
        matches!(
            self,
            Self::RestOfDraft { pipeline: None, .. } | Self::Failed { pipeline: None, .. }
        )
    }

    /// Draft plus Ready on the same head and base is combined full proof.
    pub(super) fn known_rest(&self) -> bool {
        matches!(
            self,
            Self::RestOfDraft {
                pipeline: Some(_),
                ..
            }
        )
    }

    /// Failed-only reruns cannot answer the current native plan.
    pub(super) fn failed_only(&self) -> bool {
        matches!(self, Self::Failed { .. })
    }

    /// These repeats must restart as the whole current plan.
    pub(super) fn needs_full_restart(&self) -> bool {
        self.missing_source() || self.failed_only()
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct Latest {
    pub(super) base: String,
    pub(super) state: VerificationState,
    pub(super) scope: Scope,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct DefaultBranchStatus {
    pub(super) pipeline_id: u64,
    pub(super) state: String,
    pub(super) description: String,
}

#[derive(Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct LedgerData {
    verifications: BTreeMap<String, LedgerEntry>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    retired: BTreeMap<String, LedgerEntry>,
    #[serde(default)]
    default_branch: BTreeMap<String, DefaultBranchStatus>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    default_contexts: BTreeSet<String>,
}

impl LedgerData {
    fn placement_for_ref(&mut self, reference: &str) -> Result<&mut LedgerEntry> {
        self.verifications
            .values_mut()
            .chain(self.retired.values_mut())
            .find(|entry| {
                entry
                    .execution
                    .as_ref()
                    .is_some_and(|run| run.placement.reference(entry.attempt) == reference)
            })
            .context("unknown placement ref")
    }
}

pub(super) struct Ledger {
    path: PathBuf,
    lock_path: PathBuf,
}

impl Ledger {
    pub(super) fn new(state_dir: &Path) -> Result<Self> {
        fs::create_dir_all(state_dir)
            .with_context(|| format!("creating bridge state {}", state_dir.display()))?;
        Ok(Self {
            path: state_dir.join("verification-ledger.json"),
            lock_path: state_dir.join("verification-ledger.lock"),
        })
    }

    pub(super) fn default_branch_statuses(&self) -> Result<BTreeMap<String, DefaultBranchStatus>> {
        self.with_locked_data(|data| Ok(data.default_branch.clone()))
    }

    pub(super) fn owns_default_context(&self, head: &str, current: &str) -> Result<bool> {
        self.with_locked_data(|data| {
            Ok(head == current
                || data.default_contexts.contains(head)
                || data.default_branch.contains_key(head))
        })
    }

    pub(super) fn claim_default_context(&self, head: &str) -> Result<()> {
        self.with_locked_data(|data| {
            if data.default_contexts.insert(head.to_owned()) {
                self.write(data)?;
            }
            Ok(())
        })
    }

    pub(super) fn record_default_branch(
        &self,
        sha: &str,
        status: DefaultBranchStatus,
    ) -> Result<()> {
        self.with_locked_data(|data| {
            data.default_contexts.insert(sha.to_owned());
            data.default_branch.insert(sha.to_owned(), status);
            self.write(data)
        })
    }

    pub(super) fn forget_default_branch(&self, sha: &str) -> Result<()> {
        self.with_locked_data(|data| {
            if data.default_branch.remove(sha).is_some() {
                data.default_contexts.insert(sha.to_owned());
            }
            self.write(data)
        })
    }

    pub(super) fn get(&self, head_sha: &str, base_sha: &str) -> Result<Option<LedgerEntry>> {
        self.with_locked_data(|data| {
            Ok(data
                .verifications
                .get(&ledger_key(head_sha, base_sha))
                .cloned())
        })
    }

    /// Latest pass against a different base; ties pick the later key.
    pub(super) fn last_pass(&self, head_sha: &str, base_sha: &str) -> Result<Option<String>> {
        self.with_locked_data(|data| {
            Ok(data
                .verifications
                .iter()
                .filter(|(_, entry)| {
                    entry.state == VerificationState::Verified && entry.scope == Scope::Full
                })
                .filter_map(|(key, entry)| {
                    let (head, base) = key.split_once(':')?;
                    (head == head_sha && base != base_sha).then_some((entry.updated_at, key, base))
                })
                .max_by_key(|(updated_at, key, _)| (*updated_at, *key))
                .map(|(_, _, base)| base.to_owned()))
        })
    }

    /// Latest verification base for `head_sha`; ties pick the later key.
    pub(super) fn latest_base(&self, head_sha: &str) -> Result<Option<Latest>> {
        self.with_locked_data(|data| {
            Ok(
                latest_verification(data, head_sha).map(|(base, entry)| Latest {
                    base: base.to_owned(),
                    state: entry.state,
                    scope: entry.scope,
                }),
            )
        })
    }

    pub(super) fn placements(&self, current: &str) -> Result<Vec<(Placement, bool)>> {
        self.with_locked_data(|data| {
            let mut latest = BTreeMap::new();
            for (key, entry) in &data.verifications {
                if let Some((head, base)) = key.split_once(':') {
                    let prior = latest.entry(head).or_insert((base, entry));
                    if (entry.updated_at, base) > (prior.1.updated_at, prior.0) {
                        *prior = (base, entry);
                    }
                }
            }
            Ok(latest
                .into_iter()
                .filter_map(|(head, (_, entry))| {
                    let run = entry.execution.as_ref()?;
                    let owned = head == current
                        || data.default_contexts.contains(head)
                        || data.default_branch.contains_key(head);
                    Some((run.placement.clone(), owned))
                })
                .collect())
        })
    }

    pub(super) fn place(&self, placement: Placement) -> Result<LedgerEntry> {
        self.with_locked_data(|data| {
            let identity = &placement.plan.request.identity;
            let key = ledger_key(&identity.head, &identity.base);
            if let Some((base, entry)) = latest_verification(data, &identity.head)
                && base == identity.base
                && entry
                    .execution
                    .as_ref()
                    .is_some_and(|run| run.placement == placement)
            {
                return Ok(entry.clone());
            }
            if let Some((base, prior)) = latest_verification(data, &identity.head)
                && base != identity.base
                && prior.state == VerificationState::Testing
            {
                ensure!(
                    prior.execution.is_some(),
                    "native verification is still active"
                );
                let old = ledger_key(&identity.head, base);
                cancel_unstarted(
                    data.verifications
                        .get_mut(&old)
                        .context("missing attempt")?,
                );
            }
            let mut next = fresh(placement.scope())?;
            next.updated_at = admitted_updated_at(data, &identity.head)?;
            next.tree = identity
                .expected_trees
                .get(&crate::ci::lane::plan::Purpose::Merge)
                .cloned();
            next.execution = Some(Execution::new(placement)?);
            self.replace_attempt(data, key, next)
        })
    }

    pub(super) fn restore_native(&self, head: &str, base: &str, attempt: u64) -> Result<()> {
        let key = ledger_key(head, base);
        self.with_locked_data(|data| {
            require_current_placement(data, &key)?;
            let entry = data
                .verifications
                .get(&key)
                .context("no placement to restore")?;
            require_attempt(entry, &key, attempt)?;
            ensure!(entry.execution.is_some(), "native admission already active");
            let mut next = fresh(entry.scope)?;
            next.updated_at = admitted_updated_at(data, head)?;
            self.replace_attempt(data, key, next)?;
            Ok(())
        })
    }

    fn replace_attempt(
        &self,
        data: &mut LedgerData,
        key: String,
        mut next: LedgerEntry,
    ) -> Result<LedgerEntry> {
        if let Some(mut previous) = data.verifications.remove(&key) {
            cancel_unstarted(&mut previous);
            next.attempt = previous
                .attempt
                .checked_add(1)
                .context("attempt overflow")?;
            let receipt = format!("{key}:{}", previous.attempt);
            ensure!(
                data.retired.insert(receipt, previous).is_none(),
                "duplicate receipt"
            );
        }
        data.verifications.insert(key, next.clone());
        self.write(data)?;
        Ok(next)
    }

    pub(super) fn retire_orphans(&self, pulls: &[PullRequest]) -> Result<()> {
        self.with_locked_data(|data| {
            let mut changed = false;
            for entry in data.verifications.values_mut() {
                if let Some(run) = &entry.execution
                    && !pulls.iter().any(|pull| run.placement.matches(pull))
                {
                    changed |= cancel_unstarted(entry);
                }
            }
            if changed {
                self.write(data)?;
            }
            Ok(())
        })
    }

    pub(super) fn update_execution<F>(
        &self,
        head: &str,
        base: &str,
        attempt: u64,
        change: F,
    ) -> Result<()>
    where
        F: FnOnce(&mut Execution),
    {
        self.update(head, base, |data, key| {
            let entry = testing_attempt(data, key, attempt)?;
            let run = entry.execution.as_mut().context("missing placement")?;
            change(run);
            Ok(true)
        })
    }

    pub(super) fn finish_placement(
        &self,
        current: &LedgerEntry,
        state: VerificationState,
        blocked: bool,
        detail: String,
    ) -> Result<()> {
        let run = current.execution.as_ref().context("missing placement")?;
        let identity = &run.placement.plan.request.identity;
        self.update(&identity.head, &identity.base, |data, key| {
            require_current_placement(data, key)?;
            let entry = data
                .verifications
                .get_mut(key)
                .context("missing placement")?;
            ensure!(*entry == *current, "placement changed during observation");
            let execution = entry.execution.as_mut().context("missing execution")?;
            if entry.state == VerificationState::Rejected && blocked {
                execution.queue_blocked = true;
                return Ok(!run.queue_blocked);
            }
            ensure!(
                entry.state == VerificationState::Testing,
                "terminal placement"
            );
            let verified = state == VerificationState::Verified && entry.pipeline_id.is_some();
            ensure!(
                state == VerificationState::Rejected || (verified && !blocked),
                "invalid terminal placement state"
            );
            execution.queue_blocked = blocked;
            entry.state = state;
            entry.detail = Some(detail);
            Ok(true)
        })
    }

    pub(super) fn pending_refs(&self) -> Result<Vec<String>> {
        self.with_locked_data(|data| {
            let mut refs = Vec::new();
            for entry in data.verifications.values().chain(data.retired.values()) {
                if let Some(run) = &entry.execution
                    && (run.gitlab_requested || run.github_requested)
                    && !run.stopped()
                {
                    refs.push(run.placement.reference(entry.attempt));
                }
            }
            Ok(refs)
        })
    }

    pub(super) fn entry_for_ref(&self, reference: &str) -> Result<LedgerEntry> {
        self.with_locked_data(|data| Ok(data.placement_for_ref(reference)?.clone()))
    }

    pub(super) fn request_cancellation(&self, reference: &str) -> Result<LedgerEntry> {
        self.with_locked_data(|data| {
            let entry = data.placement_for_ref(reference)?;
            let run = entry.execution.as_mut().context("missing execution")?;
            let changed = run.cancellation.is_none();
            if changed {
                run.cancellation = Some(Cancellation::Requested);
            }
            let current = entry.clone();
            if changed {
                self.write(data)?;
            }
            Ok(current)
        })
    }

    pub(super) fn record_pipeline(
        &self,
        reference: &str,
        id: u64,
        child: Option<u64>,
        stopping: bool,
    ) -> Result<()> {
        self.with_locked_data(|data| {
            let entry = data.placement_for_ref(reference)?;
            ensure!(
                id > 0
                    && child.is_none_or(|id| id > 0)
                    && entry.pipeline_id.is_none_or(|bound| bound == id)
                    && entry
                        .execution
                        .as_ref()
                        .is_some_and(|run| run.gitlab_requested),
                "wrong bound parent"
            );
            let run = entry.execution.as_mut().context("missing execution")?;
            ensure!(
                run.gitlab_child.is_none_or(|bound| Some(bound) == child),
                "wrong bound child"
            );
            let changed = entry.pipeline_id.is_none()
                || run.gitlab_child != child
                || (stopping && run.cancellation.is_none());
            entry.pipeline_id = Some(id);
            run.gitlab_child = child;
            if stopping && run.cancellation.is_none() {
                run.cancellation = Some(Cancellation::Requested);
            }
            if changed {
                self.write(data)?;
            }
            Ok(())
        })
    }

    pub(super) fn record_cancellation(
        &self,
        reference: &str,
        report: &StopReport,
        github: Option<Cancellation>,
    ) -> Result<bool> {
        self.with_locked_data(|data| {
            let entry = data.placement_for_ref(reference)?;
            let run = entry.execution.as_mut().context("missing placement")?;
            let state = match report {
                StopReport::Requested => Cancellation::Requested,
                StopReport::Terminal(ids) => {
                    ensure!(
                        !run.gitlab_requested
                            || entry.pipeline_id.is_some_and(|id| ids.contains(&id)),
                        "missing parent termination evidence"
                    );
                    Cancellation::Observed
                }
            };
            let stopped = state == Cancellation::Observed
                && (!run.github_requested || github == Some(Cancellation::Observed));
            let changed =
                run.cancellation != Some(state) && run.cancellation != Some(Cancellation::Observed);
            if changed {
                run.cancellation = Some(state);
            }
            let settle = stopped && entry.state == VerificationState::Testing;
            if settle {
                entry.state = VerificationState::Cancelled;
            }
            if changed || settle || run.github_cancellation != github {
                run.github_cancellation = github;
                self.write(data)?;
            }
            Ok(stopped)
        })
    }

    pub(super) fn record_hosted_stop(
        &self,
        reference: &str,
        state: Option<Cancellation>,
    ) -> Result<()> {
        self.with_locked_data(|data| {
            let run = data
                .placement_for_ref(reference)?
                .execution
                .as_mut()
                .context("missing execution")?;
            if run.github_cancellation != state {
                run.github_cancellation = state;
                self.write(data)?;
            }
            Ok(())
        })
    }

    pub(super) fn turns_ready(&self, head_sha: &str, base_sha: &str, scope: Scope) -> Result<bool> {
        self.with_locked_data(|data| {
            Ok(scope == Scope::Full
                && data
                    .verifications
                    .get(&ledger_key(head_sha, base_sha))
                    .is_some_and(|entry| entry.scope == Scope::Draft && !entry.turned_ready))
        })
    }

    /// Opens or reuses a verification entry. A running draft turned ready keeps
    /// running; a passed draft opens a follow-up full run for remaining work.
    pub(super) fn reserve(
        &self,
        head_sha: &str,
        base_sha: &str,
        scope: Scope,
    ) -> Result<LedgerEntry> {
        self.with_locked_data(|data| {
            let key = ledger_key(head_sha, base_sha);
            if let Some(entry) = data.verifications.get_mut(&key) {
                ensure!(
                    entry.execution.is_none(),
                    "placement owns this verification"
                );
                if entry.scope == Scope::Draft && scope == Scope::Full {
                    match (entry.state, entry.pipeline_id) {
                        (VerificationState::Testing, Some(_)) => entry.turned_ready = true,
                        (state, draft) => {
                            entry.repeats = (state == VerificationState::Verified)
                                .then_some(draft)
                                .flatten()
                                .map(|pipeline| Repeat::RestOfDraft {
                                    tests: entry.tests.clone(),
                                    pipeline: Some(pipeline),
                                });
                            reopen(entry)?;
                            entry.scope = Scope::Full;
                            entry.turned_ready = false;
                        }
                    }
                    let entry = entry.clone();
                    self.write(data)?;
                    return Ok(entry);
                }
                return Ok(entry.clone());
            }
            let mut entry = fresh(scope)?;
            entry.updated_at = admitted_updated_at(data, head_sha)?;
            data.verifications.insert(key, entry.clone());
            self.write(data)?;
            Ok(entry)
        })
    }

    /// The full verification that passed on this merge tree, by ledger key.
    /// Failed-only rows do not qualify as whole-tree proof.
    pub(super) fn verified_tree(&self, tree: &str) -> Result<Option<String>> {
        self.with_locked_data(|data| {
            for (key, entry) in &data.verifications {
                if entry.state == VerificationState::Verified
                    && entry.scope == Scope::Full
                    && entry.tree.as_deref() == Some(tree)
                    && whole_proof(data, key)?
                {
                    return Ok(Some(key.clone()));
                }
            }
            Ok(None)
        })
    }

    pub(super) fn record_tree(
        &self,
        head_sha: &str,
        base_sha: &str,
        attempt: u64,
        tree: &str,
    ) -> Result<()> {
        self.update(head_sha, base_sha, |data, key| {
            let entry = testing_attempt(data, key, attempt)?;
            match entry.tree.as_deref() {
                Some(recorded) if recorded == tree => Ok(false),
                Some(recorded) => {
                    bail!("verification {key} judged tree {recorded}; refusing {tree}")
                }
                None => {
                    entry.tree = Some(tree.to_owned());
                    Ok(true)
                }
            }
        })
    }

    /// Bind the Draft test block this try ran, including a proven empty block.
    ///
    /// After the first bind, a different value is a conflict. Pipeline
    /// variables own the scope. Later pull-request text cannot rewrite it.
    pub(super) fn record_tests(
        &self,
        head_sha: &str,
        base_sha: &str,
        attempt: u64,
        tests: &str,
    ) -> Result<()> {
        self.update(head_sha, base_sha, |data, key| {
            let entry = testing_attempt(data, key, attempt)?;
            match entry.tests.as_deref() {
                Some(recorded) if recorded == tests => Ok(false),
                Some(recorded) => bail!(
                    "verification {key} already bound draft tests {recorded:?}; refusing {tests:?}"
                ),
                None => {
                    entry.tests = Some(tests.to_owned());
                    Ok(true)
                }
            }
        })
    }

    pub(super) fn carry(
        &self,
        head_sha: &str,
        base_sha: &str,
        attempt: u64,
        from: &str,
        detail: String,
    ) -> Result<()> {
        self.update(head_sha, base_sha, |data, key| {
            let proven = whole_proof(data, from)?;
            let entry = testing_attempt(data, key, attempt)?;
            if entry.pipeline_id.is_some() {
                bail!("verification {key} attempt {attempt} already runs a pipeline");
            }
            if !proven {
                bail!("verification {from} has no whole-tree proof");
            }
            entry.state = VerificationState::Verified;
            entry.carried_from = Some(from.to_owned());
            entry.repeats = None;
            entry.announced = true;
            entry.detail = Some(detail);
            Ok(true)
        })
    }

    pub(super) fn answering_pipeline(&self, head_sha: &str, base_sha: &str) -> Result<Option<u64>> {
        self.with_locked_data(|data| answering_pipeline(data, head_sha, base_sha))
    }

    /// The verification that owns the answering pipeline and its repeats.
    pub(super) fn answering_verification(
        &self,
        head_sha: &str,
        base_sha: &str,
    ) -> Result<Option<LedgerEntry>> {
        self.with_locked_data(|data| {
            Ok(answering_entry(data, &ledger_key(head_sha, base_sha))?.cloned())
        })
    }

    /// Whether this key stands on combined full proof for reuse or carry.
    pub(super) fn whole_proof(&self, head_sha: &str, base_sha: &str) -> Result<bool> {
        self.with_locked_data(|data| whole_proof(data, &ledger_key(head_sha, base_sha)))
    }

    /// Stand a checked head on a new base whose move reaches none of what
    /// the head changed.
    pub(super) fn carry_forward(
        &self,
        head_sha: &str,
        from_base: &str,
        base_sha: &str,
        detail: String,
        disjoint_check: &DisjointCheck,
    ) -> Result<()> {
        let mut entry = LedgerEntry {
            state: VerificationState::Verified,
            announced: true,
            detail: Some(detail),
            carried_from: Some(ledger_key(head_sha, from_base)),
            base_advance: Some(BaseAdvance {
                head_sha: head_sha.to_owned(),
                base_1: from_base.to_owned(),
                base_2: base_sha.to_owned(),
                disjoint_check: disjoint_check.clone(),
            }),
            ..fresh(Scope::Full)?
        };
        self.with_locked_data(|data| {
            let from = ledger_key(head_sha, from_base);
            let prior = data
                .verifications
                .get(&from)
                .context("no prior green verification")?;
            if prior.state != VerificationState::Verified
                || prior.scope != Scope::Full
                || !whole_proof(data, &from)?
                || answering_pipeline(data, head_sha, from_base)?.is_none()
                || disjoint_check.classification() != "LOW_RISK_DISJOINT"
            {
                bail!("verification {from} has no disjoint full-green proof");
            }
            entry.updated_at = advance_updated_at(entry.updated_at, prior.updated_at)?;
            let key = ledger_key(head_sha, base_sha);
            if data.verifications.contains_key(&key) {
                bail!("verification {key} is already open");
            }
            data.verifications.insert(key, entry);
            self.write(data)
        })
    }

    pub(super) fn attach(
        &self,
        head_sha: &str,
        base_sha: &str,
        attempt: u64,
        pipeline_id: u64,
    ) -> Result<()> {
        self.update(head_sha, base_sha, |data, key| {
            let entry = testing_attempt(data, key, attempt)?;
            match entry.pipeline_id {
                Some(previous) if previous != pipeline_id => bail!(
                    "verification {key} attempt {attempt} owns pipeline {previous}; refusing {pipeline_id}"
                ),
                Some(_) => Ok(false),
                None => {
                    entry.pipeline_id = Some(pipeline_id);
                    Ok(true)
                }
            }
        })
    }

    pub(super) fn announce(
        &self,
        head_sha: &str,
        base_sha: &str,
        attempt: u64,
        pipeline_id: u64,
    ) -> Result<()> {
        self.update(head_sha, base_sha, |data, key| {
            let entry = owned_pipeline(data, key, attempt, pipeline_id)?;
            if entry.announced {
                return Ok(false);
            }
            entry.announced = true;
            Ok(true)
        })
    }

    fn update(
        &self,
        head_sha: &str,
        base_sha: &str,
        change: impl FnOnce(&mut LedgerData, &str) -> Result<bool>,
    ) -> Result<()> {
        self.with_locked_data(|data| {
            let key = ledger_key(head_sha, base_sha);
            if !change(data, &key)? {
                return Ok(());
            }
            let entry = data
                .verifications
                .get_mut(&key)
                .ok_or_else(|| anyhow::anyhow!("verification {key} has not been reserved"))?;
            entry.updated_at = entry.updated_at.max(unix_time_secs()?);
            self.write(data)
        })
    }

    pub(super) fn finish(
        &self,
        head_sha: &str,
        base_sha: &str,
        attempt: u64,
        pipeline_id: u64,
        state: VerificationState,
        detail: Option<String>,
    ) -> Result<()> {
        self.with_locked_data(|data| {
            let key = ledger_key(head_sha, base_sha);
            let entry = owned_pipeline(data, &key, attempt, pipeline_id)?;
            if entry.state == state && entry.detail == detail {
                return Ok(());
            }
            entry.state = state;
            entry.detail = detail;
            entry.updated_at = entry.updated_at.max(unix_time_secs()?);
            self.write(data)
        })
    }

    pub(super) fn reject(
        &self,
        head_sha: &str,
        base_sha: &str,
        attempt: u64,
        detail: String,
    ) -> Result<()> {
        self.with_locked_data(|data| {
            let key = ledger_key(head_sha, base_sha);
            require_current_placement(data, &key)?;
            let Some(entry) = data.verifications.get_mut(&key) else {
                bail!("verification {key} has not been reserved");
            };
            require_attempt(entry, &key, attempt)?;
            if entry.state != VerificationState::Testing {
                return Ok(());
            }
            entry.state = VerificationState::Rejected;
            entry.detail = Some(detail);
            entry.updated_at = entry.updated_at.max(unix_time_secs()?);
            self.write(data)
        })
    }

    /// Restart a partial try that has no source execution evidence.
    pub(super) fn restart_unproven(
        &self,
        head_sha: &str,
        base_sha: &str,
        attempt: u64,
    ) -> Result<()> {
        self.update(head_sha, base_sha, |data, key| {
            let entry = data
                .verifications
                .get_mut(key)
                .context("verification is missing")?;
            require_attempt(entry, key, attempt)?;
            if !entry
                .repeats
                .as_ref()
                .is_some_and(Repeat::needs_full_restart)
            {
                return Ok(false);
            }
            reopen(entry)?;
            Ok(true)
        })
    }

    /// Reopen an exact terminal key at the operator's request.
    pub(super) fn retry(&self, head_sha: &str, base_sha: &str) -> Result<LedgerEntry> {
        self.with_locked_data(|data| {
            let key = ledger_key(head_sha, base_sha);
            require_current_placement(data, &key)?;
            let Some(entry) = data.verifications.get_mut(&key) else {
                bail!("no verification recorded for {key}");
            };
            if entry.state == VerificationState::Testing {
                bail!("verification {key} is still testing");
            }
            if let Some(run) = &entry.execution {
                let mut next = fresh(entry.scope)?;
                next.tree.clone_from(&entry.tree);
                next.execution = Some(Execution::new(run.placement.clone())?);
                next.updated_at = admitted_updated_at(data, head_sha)?;
                return self.replace_attempt(data, key, next);
            }
            reopen(entry)?;
            let retry = entry.clone();
            self.write(data)?;
            Ok(retry)
        })
    }

    /// Reserves a fresh key on `base_sha`; refuses if an open lease exists.
    pub(super) fn readmit(&self, head_sha: &str, base_sha: &str) -> Result<LedgerEntry> {
        self.with_locked_data(|data| {
            let entries = data
                .verifications
                .iter()
                .filter_map(|(key, entry)| {
                    let (head, base) = key.split_once(':')?;
                    (head == head_sha).then_some((base.to_owned(), entry.clone()))
                })
                .collect::<Vec<_>>();
            if entries.is_empty() {
                bail!("no verification recorded for {head_sha}");
            }
            if let Some((base, _)) = entries
                .iter()
                .find(|(base, entry)| entry.state == VerificationState::Testing && base != base_sha)
            {
                bail!("verification {head_sha}:{base} is still testing; refusing to rebase it");
            }
            let key = ledger_key(head_sha, base_sha);
            if let Some(entry) = data.verifications.get(&key) {
                return Ok(entry.clone());
            }
            let latest = entries
                .iter()
                .max_by(|left, right| {
                    left.1.updated_at.cmp(&right.1.updated_at).then_with(|| {
                        ledger_key(head_sha, &left.0).cmp(&ledger_key(head_sha, &right.0))
                    })
                })
                .context("a recorded head has no latest verification")?;
            ensure!(
                latest.1.execution.is_none(),
                "place the new base explicitly"
            );
            let mut entry = fresh(latest.1.scope)?;
            entry.updated_at = admitted_updated_at(data, head_sha)?;
            let admitted = entry.clone();
            data.verifications.insert(key, entry);
            self.write(data)?;
            Ok(admitted)
        })
    }

    /// Give a verification its next try after its run was stopped.
    ///
    /// A cancelled pipeline reports nothing and never moves again, so the entry
    /// would stall. The try advances because it names the verification branch.
    /// Otherwise, recovery queries for a lost create would return the stopped
    /// run. The next try runs the whole current native plan.
    pub(super) fn release(
        &self,
        head_sha: &str,
        base_sha: &str,
        attempt: u64,
        pipeline_id: u64,
    ) -> Result<()> {
        self.with_locked_data(|data| {
            let key = ledger_key(head_sha, base_sha);
            let entry = owned_pipeline(data, &key, attempt, pipeline_id)?;
            reopen(entry)?;
            entry.repeats = None;
            self.write(data)
        })
    }

    /// Clear repeat intent when the attached pipeline ran in full.
    pub(super) fn clear_repeats(
        &self,
        head_sha: &str,
        base_sha: &str,
        attempt: u64,
        pipeline_id: u64,
    ) -> Result<()> {
        self.update(head_sha, base_sha, |data, key| {
            let entry = owned_pipeline(data, key, attempt, pipeline_id)?;
            if entry.repeats.is_none() {
                return Ok(false);
            }
            entry.repeats = None;
            Ok(true)
        })
    }

    fn with_locked_data<T>(
        &self,
        operation: impl FnOnce(&mut LedgerData) -> Result<T>,
    ) -> Result<T> {
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&self.lock_path)
            .with_context(|| format!("opening ledger lock {}", self.lock_path.display()))?;
        let subject = format!("bridge ledger {}", self.lock_path.display());
        let holder = crate::job::lock_holder();
        let _lock = FileLock::exclusive(
            file,
            &Wait {
                subject: &subject,
                holder: &holder,
            },
        )
        .with_context(|| format!("locking {subject}"))?;
        let mut data = self.read()?;
        operation(&mut data)
    }

    fn read(&self) -> Result<LedgerData> {
        if !self.path.exists() {
            return Ok(LedgerData::default());
        }
        let text = fs::read_to_string(&self.path)
            .with_context(|| format!("reading bridge ledger {}", self.path.display()))?;
        serde_json::from_str(&text)
            .with_context(|| format!("parsing bridge ledger {}", self.path.display()))
    }

    fn write(&self, data: &LedgerData) -> Result<()> {
        let mut bytes = serde_json::to_vec_pretty(data).context("serializing bridge ledger")?;
        bytes.push(b'\n');
        let suffix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .context("system clock is before Unix epoch")?
            .as_nanos();
        let temporary =
            self.path
                .with_extension(format!("json.{}.{}.tmp", std::process::id(), suffix));
        replace_file(&temporary, &self.path, &bytes)
            .with_context(|| format!("publishing bridge ledger {}", self.path.display()))?;
        let parent = self
            .path
            .parent()
            .context("verification ledger has no parent directory")?;
        fs::File::open(parent)
            .with_context(|| format!("opening ledger directory {}", parent.display()))?
            .sync_all()
            .with_context(|| format!("syncing ledger directory {}", parent.display()))
    }
}

fn testing_attempt<'a>(
    data: &'a mut LedgerData,
    key: &str,
    attempt: u64,
) -> Result<&'a mut LedgerEntry> {
    require_current_placement(data, key)?;
    let Some(entry) = data.verifications.get_mut(key) else {
        bail!("verification {key} has not been reserved");
    };
    require_attempt(entry, key, attempt)?;
    if entry.state != VerificationState::Testing {
        bail!("verification {key} attempt {attempt} is terminal");
    }
    Ok(entry)
}

fn reopen(entry: &mut LedgerEntry) -> Result<()> {
    ensure!(entry.execution.is_none(), "placement needs a new attempt");
    entry.attempt = entry
        .attempt
        .checked_add(1)
        .context("verification attempt counter overflowed")?;
    entry.state = VerificationState::Testing;
    entry.pipeline_id = None;
    entry.announced = false;
    entry.detail = None;
    entry.tree = None;
    entry.tests = None;
    entry.carried_from = None;
    entry.base_advance = None;
    if entry
        .repeats
        .as_ref()
        .is_some_and(Repeat::needs_full_restart)
    {
        entry.repeats = None;
    }
    entry.updated_at = entry.updated_at.max(unix_time_secs()?);
    Ok(())
}

fn cancel_unstarted(entry: &mut LedgerEntry) -> bool {
    if entry.state == VerificationState::Testing
        && entry.pipeline_id.is_none()
        && entry
            .execution
            .as_ref()
            .is_some_and(|run| !run.gitlab_requested)
    {
        entry.state = VerificationState::Cancelled;
        return true;
    }
    false
}

fn latest_verification<'a>(data: &'a LedgerData, head: &str) -> Option<(&'a str, &'a LedgerEntry)> {
    data.verifications
        .iter()
        .filter_map(|(key, entry)| {
            let (source, base) = key.split_once(':')?;
            (source == head).then_some((base, entry))
        })
        .max_by_key(|(base, entry)| (entry.updated_at, *base))
}

fn require_current_placement(data: &LedgerData, key: &str) -> Result<()> {
    let (head, base) = key.split_once(':').context("invalid ledger key")?;
    if let Some((latest, current)) = latest_verification(data, head)
        && latest != base
    {
        ensure!(
            current.execution.is_none()
                && data
                    .verifications
                    .get(key)
                    .is_none_or(|entry| entry.execution.is_none()),
            "cannot update a superseded placement"
        );
    }
    Ok(())
}

fn answering_pipeline(data: &LedgerData, head_sha: &str, base_sha: &str) -> Result<Option<u64>> {
    Ok(answering_entry(data, &ledger_key(head_sha, base_sha))?.and_then(|entry| entry.pipeline_id))
}

/// Walk `carried_from` to the verification that owns the answering pipeline.
fn answering_entry<'a>(data: &'a LedgerData, start: &str) -> Result<Option<&'a LedgerEntry>> {
    let mut key = start.to_owned();
    for _ in 0..=data.verifications.len() {
        let Some(entry) = data.verifications.get(&key) else {
            return Ok(None);
        };
        if entry.execution.is_some() {
            return Ok(None);
        }
        match (entry.pipeline_id, &entry.carried_from) {
            (Some(_), _) => return Ok(Some(entry)),
            (None, Some(from)) => key.clone_from(from),
            (None, None) => return Ok(None),
        }
    }
    bail!("verification {key} carries its verdict in a cycle")
}

/// Combined full proof for tree reuse and base carry.
/// Failed partials and Rest rows without a source pipeline do not qualify.
fn whole_proof(data: &LedgerData, key: &str) -> Result<bool> {
    let Some(entry) = answering_entry(data, key)? else {
        return Ok(false);
    };
    Ok(entry.state == VerificationState::Verified
        && entry.scope == Scope::Full
        && entry.repeats.as_ref().is_none_or(Repeat::known_rest))
}

fn fresh(scope: Scope) -> Result<LedgerEntry> {
    Ok(LedgerEntry {
        execution: None,
        state: VerificationState::Testing,
        attempt: 1,
        pipeline_id: None,
        announced: false,
        detail: None,
        scope,
        updated_at: unix_time_secs()?,
        tree: None,
        repeats: None,
        tests: None,
        carried_from: None,
        turned_ready: false,
        base_advance: None,
    })
}

fn require_attempt(entry: &LedgerEntry, key: &str, attempt: u64) -> Result<()> {
    if entry.attempt != attempt {
        bail!(
            "verification {key} is on attempt {}; refusing stale attempt {attempt}",
            entry.attempt
        );
    }
    Ok(())
}

fn owned_pipeline<'a>(
    data: &'a mut LedgerData,
    key: &str,
    attempt: u64,
    pipeline_id: u64,
) -> Result<&'a mut LedgerEntry> {
    require_current_placement(data, key)?;
    let Some(entry) = data.verifications.get_mut(key) else {
        bail!("verification {key} has not been reserved");
    };
    require_attempt(entry, key, attempt)?;
    if entry.pipeline_id != Some(pipeline_id) {
        bail!("verification {key} attempt {attempt} does not own pipeline {pipeline_id}");
    }
    Ok(entry)
}

fn ledger_key(head_sha: &str, base_sha: &str) -> String {
    format!("{head_sha}:{base_sha}")
}

/// Keeps the new receipt sorting after the latest receipt for `head_sha`.
fn admitted_updated_at(data: &LedgerData, head_sha: &str) -> Result<u64> {
    let now = unix_time_secs()?;
    let Some(prior) = data
        .verifications
        .iter()
        .filter_map(|(key, entry)| {
            let (head, _) = key.split_once(':')?;
            (head == head_sha).then_some(entry.updated_at)
        })
        .max()
    else {
        return Ok(now);
    };
    advance_updated_at(now, prior)
}

fn advance_updated_at(now: u64, prior: u64) -> Result<u64> {
    Ok(now.max(
        prior
            .checked_add(1)
            .context("verification timestamp overflowed")?,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ci::bridge::model::Scope;

    #[test]
    fn default_branch_statuses_round_trip() {
        let directory = tempfile::tempdir().unwrap();
        let ledger = Ledger::new(directory.path()).unwrap();
        let pending = DefaultBranchStatus {
            pipeline_id: 1,
            state: "pending".into(),
            description: "GitLab pipeline 1 on stable running".into(),
        };
        let passed = DefaultBranchStatus {
            pipeline_id: 2,
            state: "success".into(),
            description: "GitLab pipeline 2 on stable passed".into(),
        };

        ledger.record_default_branch("a", pending).unwrap();
        ledger.record_default_branch("b", passed.clone()).unwrap();
        ledger.forget_default_branch("a").unwrap();

        let reopened = Ledger::new(directory.path()).unwrap();
        assert!(reopened.owns_default_context("a", "c").unwrap());
        assert!(reopened.owns_default_context("b", "c").unwrap());
        assert!(reopened.owns_default_context("c", "c").unwrap());
        assert!(!reopened.owns_default_context("unknown", "c").unwrap());
        assert_eq!(
            reopened.default_branch_statuses().unwrap(),
            BTreeMap::from([("b".into(), passed)])
        );
    }

    #[test]
    fn a_ledger_without_default_branch_statuses_loads_empty() {
        let directory = tempfile::tempdir().unwrap();
        fs::write(
            directory.path().join("verification-ledger.json"),
            r#"{"verifications":{}}"#,
        )
        .unwrap();
        let ledger = Ledger::new(directory.path()).unwrap();
        assert!(ledger.read().unwrap().default_branch.is_empty());
        assert!(ledger.default_branch_statuses().unwrap().is_empty());
        let pending = DefaultBranchStatus {
            pipeline_id: 1,
            state: "pending".into(),
            description: "GitLab pipeline 1 on stable running".into(),
        };

        ledger.record_default_branch("a", pending.clone()).unwrap();

        assert_eq!(
            ledger.default_branch_statuses().unwrap(),
            BTreeMap::from([("a".into(), pending)])
        );
    }

    fn finish_entry(ledger: &Ledger, head: &str, base: &str, state: VerificationState) {
        let entry = ledger.reserve(head, base, Scope::Full).unwrap();
        ledger.attach(head, base, entry.attempt, 42).unwrap();
        ledger
            .finish(head, base, entry.attempt, 42, state, None)
            .unwrap();
    }

    fn stamp(ledger: &Ledger, head: &str, base: &str, updated_at: u64) {
        let key = ledger_key(head, base);
        ledger
            .with_locked_data(|data| {
                data.verifications.get_mut(&key).unwrap().updated_at = updated_at;
                ledger.write(data)
            })
            .unwrap();
    }

    fn same_head_ahead_of_the_clock(ledger: &Ledger) -> (LedgerEntry, LedgerEntry, u64) {
        finish_entry(ledger, "head", "zz-old", VerificationState::Rejected);
        let ahead = unix_time_secs().unwrap() + 60;
        stamp(ledger, "head", "zz-old", ahead);
        let prior = ledger.get("head", "zz-old").unwrap().unwrap();
        finish_entry(ledger, "other", "zz-other", VerificationState::Verified);
        stamp(ledger, "other", "zz-other", u64::MAX);
        let unrelated = ledger.get("other", "zz-other").unwrap().unwrap();
        (prior, unrelated, ahead)
    }

    #[test]
    fn a_draft_that_turns_ready_is_reopened_as_a_full_verification() {
        let directory = tempfile::tempdir().unwrap();
        let ledger = Ledger::new(directory.path()).unwrap();
        let draft = ledger.reserve("head", "base", Scope::Draft).unwrap();
        ledger.attach("head", "base", draft.attempt, 42).unwrap();
        ledger
            .finish(
                "head",
                "base",
                draft.attempt,
                42,
                VerificationState::Verified,
                None,
            )
            .unwrap();

        let full = ledger.reserve("head", "base", Scope::Full).unwrap();

        assert_eq!(full.scope, Scope::Full);
        assert_eq!(full.state, VerificationState::Testing);
        assert_eq!(full.attempt, draft.attempt + 1);
        assert_eq!(full.pipeline_id, None);
        assert_eq!(
            full.repeats,
            Some(Repeat::RestOfDraft {
                tests: None,
                pipeline: Some(42),
            }),
            "the ready run leaves out what the passed draft ran"
        );
    }

    #[test]
    fn bound_draft_tests_cannot_change_after_the_first_record() {
        let directory = tempfile::tempdir().unwrap();
        let ledger = Ledger::new(directory.path()).unwrap();
        let draft = ledger.reserve("head", "base", Scope::Draft).unwrap();
        ledger
            .record_tests("head", "base", draft.attempt, "filter = \"x\"")
            .unwrap();
        ledger
            .record_tests("head", "base", draft.attempt, "filter = \"x\"")
            .unwrap();
        let error = ledger
            .record_tests("head", "base", draft.attempt, "filter = \"all()\"")
            .unwrap_err()
            .to_string();
        assert!(error.contains("already bound draft tests"), "{error}");
        assert_eq!(
            ledger
                .get("head", "base")
                .unwrap()
                .unwrap()
                .tests
                .as_deref(),
            Some("filter = \"x\"")
        );

        assert!(
            ledger
                .record_tests("head", "base", draft.attempt, "")
                .is_err()
        );
        ledger.attach("head", "base", draft.attempt, 42).unwrap();
        assert!(
            ledger
                .record_tests("head", "base", draft.attempt, "filter = \"all()\"")
                .is_err(),
            "a pipeline-bound draft keeps its first test block"
        );
    }

    #[test]
    fn a_proven_empty_draft_block_binds_as_an_empty_string() {
        let directory = tempfile::tempdir().unwrap();
        let ledger = Ledger::new(directory.path()).unwrap();
        let draft = ledger.reserve("head", "base", Scope::Draft).unwrap();
        ledger
            .record_tests("head", "base", draft.attempt, "")
            .unwrap();
        ledger.attach("head", "base", draft.attempt, 42).unwrap();
        ledger
            .finish(
                "head",
                "base",
                draft.attempt,
                42,
                VerificationState::Verified,
                None,
            )
            .unwrap();

        let full = ledger.reserve("head", "base", Scope::Full).unwrap();
        assert_eq!(
            full.repeats,
            Some(Repeat::RestOfDraft {
                tests: Some(String::new()),
                pipeline: Some(42),
            })
        );
    }

    #[test]
    fn a_ready_run_leaves_out_the_test_block_its_draft_ran() {
        let directory = tempfile::tempdir().unwrap();
        let ledger = Ledger::new(directory.path()).unwrap();
        let draft = ledger.reserve("head", "base", Scope::Draft).unwrap();
        ledger
            .record_tests("head", "base", draft.attempt, "filter = \"x\"")
            .unwrap();
        ledger.attach("head", "base", draft.attempt, 42).unwrap();
        ledger
            .finish(
                "head",
                "base",
                draft.attempt,
                42,
                VerificationState::Verified,
                None,
            )
            .unwrap();

        let full = ledger.reserve("head", "base", Scope::Full).unwrap();

        assert_eq!(
            (full.repeats, full.tests),
            (
                Some(Repeat::RestOfDraft {
                    tests: Some("filter = \"x\"".into()),
                    pipeline: Some(42),
                }),
                None
            )
        );
    }

    /// A failed-only row judged only those jobs on its tree, so it answers
    /// for no other head that merges to the same tree.
    #[test]
    fn a_repeat_of_failed_jobs_stands_on_its_base_alone() {
        let directory = tempfile::tempdir().unwrap();
        fs::write(
            directory.path().join("verification-ledger.json"),
            r#"{"verifications":{"head:base-two":{"state":"verified","attempt":2,"pipeline_id":43,"announced":true,"detail":null,"scope":"full","updated_at":1,"tree":"tree","repeats":{"failed":{"from":"head:base-one","jobs":["linux:lint"],"pipeline":42}}}}}"#,
        )
        .unwrap();
        let ledger = Ledger::new(directory.path()).unwrap();

        assert!(!ledger.whole_proof("head", "base-two").unwrap());
        assert_eq!(ledger.verified_tree("tree").unwrap(), None);
    }

    #[test]
    fn known_rest_of_draft_is_combined_full_proof() {
        let directory = tempfile::tempdir().unwrap();
        fs::write(
            directory.path().join("verification-ledger.json"),
            r#"{"verifications":{"head:base":{"state":"verified","attempt":2,"pipeline_id":42,"announced":true,"detail":null,"scope":"full","updated_at":1,"tree":"tree","repeats":{"rest_of_draft":{"tests":null,"pipeline":41}}}}}"#,
        )
        .unwrap();
        let ledger = Ledger::new(directory.path()).unwrap();

        assert!(ledger.whole_proof("head", "base").unwrap());
        assert_eq!(
            ledger.verified_tree("tree").unwrap().as_deref(),
            Some("head:base")
        );
        ledger
            .carry_forward(
                "head",
                "base",
                "new",
                "disjoint".into(),
                &DisjointCheck {
                    domains_disjoint: true,
                    merge_tree: Some("tree".into()),
                },
            )
            .unwrap();
        assert!(ledger.whole_proof("head", "new").unwrap());
    }

    #[test]
    fn missing_source_partial_proof_is_not_whole_green() {
        let directory = tempfile::tempdir().unwrap();
        fs::write(
            directory.path().join("verification-ledger.json"),
            r#"{"verifications":{"head:base":{"state":"verified","attempt":2,"pipeline_id":42,"announced":true,"detail":null,"scope":"full","updated_at":1,"tree":"tree","repeats":{"rest_of_draft":{"tests":null}}}}}"#,
        )
        .unwrap();
        let ledger = Ledger::new(directory.path()).unwrap();

        assert!(!ledger.whole_proof("head", "base").unwrap());
        assert_eq!(ledger.verified_tree("tree").unwrap(), None);
        assert!(
            ledger
                .carry_forward(
                    "head",
                    "base",
                    "new",
                    "disjoint".into(),
                    &DisjointCheck {
                        domains_disjoint: true,
                        merge_tree: Some("tree".into()),
                    },
                )
                .is_err()
        );
    }

    #[test]
    fn a_carried_row_cannot_stand_on_missing_source_partial_proof() {
        let directory = tempfile::tempdir().unwrap();
        fs::write(
            directory.path().join("verification-ledger.json"),
            r#"{"verifications":{"head:old":{"state":"verified","attempt":2,"pipeline_id":42,"announced":true,"detail":null,"scope":"full","updated_at":1,"tree":"tree","repeats":{"failed":{"from":"head:older","jobs":["linux:lint"]}}},"head:base":{"state":"verified","attempt":1,"pipeline_id":null,"announced":true,"detail":null,"scope":"full","updated_at":2,"carried_from":"head:old"}}}"#,
        )
        .unwrap();
        let ledger = Ledger::new(directory.path()).unwrap();

        assert_eq!(ledger.answering_pipeline("head", "base").unwrap(), Some(42));
        let answering = ledger
            .answering_verification("head", "base")
            .unwrap()
            .unwrap();
        assert_eq!(answering.pipeline_id, Some(42));
        assert!(matches!(
            answering.repeats,
            Some(Repeat::Failed { pipeline: None, .. })
        ));
        assert!(!ledger.whole_proof("head", "base").unwrap());
        assert!(
            ledger
                .carry_forward(
                    "head",
                    "base",
                    "new",
                    "disjoint".into(),
                    &DisjointCheck {
                        domains_disjoint: true,
                        merge_tree: Some("tree".into()),
                    },
                )
                .is_err()
        );
    }

    #[test]
    fn a_rejected_draft_turning_ready_reuses_nothing() {
        let directory = tempfile::tempdir().unwrap();
        let ledger = Ledger::new(directory.path()).unwrap();
        let draft = ledger.reserve("head", "base", Scope::Draft).unwrap();
        ledger.attach("head", "base", draft.attempt, 42).unwrap();
        ledger
            .finish(
                "head",
                "base",
                draft.attempt,
                42,
                VerificationState::Rejected,
                None,
            )
            .unwrap();

        let full = ledger.reserve("head", "base", Scope::Full).unwrap();

        assert_eq!(
            (full.scope, full.state, full.repeats),
            (Scope::Full, VerificationState::Testing, None)
        );
    }

    #[test]
    fn a_running_draft_turning_ready_runs_to_its_verdict_and_dispatches_once() {
        let directory = tempfile::tempdir().unwrap();
        let ledger = Ledger::new(directory.path()).unwrap();
        let draft = ledger.reserve("head", "base", Scope::Draft).unwrap();
        ledger.attach("head", "base", draft.attempt, 42).unwrap();

        assert!(ledger.turns_ready("head", "base", Scope::Full).unwrap());
        let kept = ledger.reserve("head", "base", Scope::Full).unwrap();

        assert_eq!(
            (
                kept.scope,
                kept.attempt,
                kept.pipeline_id,
                kept.turned_ready
            ),
            (Scope::Draft, draft.attempt, Some(42), true)
        );
        assert!(
            !ledger.turns_ready("head", "base", Scope::Full).unwrap(),
            "the ready dispatch fires once"
        );
        assert_eq!(ledger.reserve("head", "base", Scope::Full).unwrap(), kept);

        ledger
            .finish(
                "head",
                "base",
                draft.attempt,
                42,
                VerificationState::Verified,
                None,
            )
            .unwrap();
        let full = ledger.reserve("head", "base", Scope::Full).unwrap();
        assert_eq!(
            (full.scope, full.attempt, full.turned_ready, full.repeats),
            (
                Scope::Full,
                draft.attempt + 1,
                false,
                Some(Repeat::RestOfDraft {
                    tests: None,
                    pipeline: Some(42),
                })
            )
        );
    }

    #[test]
    fn a_rest_of_draft_row_without_a_pipeline_loads_as_unknown_evidence() {
        let directory = tempfile::tempdir().unwrap();
        fs::write(
            directory.path().join("verification-ledger.json"),
            r#"{"verifications":{"head:base":{"state":"testing","attempt":2,"pipeline_id":null,"announced":false,"detail":null,"scope":"full","updated_at":1,"repeats":{"rest_of_draft":{"tests":null}}}}}"#,
        )
        .unwrap();
        let ledger = Ledger::new(directory.path()).unwrap();
        let entry = ledger.get("head", "base").unwrap().unwrap();
        assert_eq!(
            entry.repeats,
            Some(Repeat::RestOfDraft {
                tests: None,
                pipeline: None,
            })
        );
    }

    #[test]
    fn releasing_or_retrying_a_turned_ready_draft_preserves_ready_dispatch_dedup() {
        let directory = tempfile::tempdir().unwrap();
        let ledger = Ledger::new(directory.path()).unwrap();

        let draft = ledger.reserve("head", "base", Scope::Draft).unwrap();
        ledger.attach("head", "base", draft.attempt, 42).unwrap();
        assert!(ledger.turns_ready("head", "base", Scope::Full).unwrap());
        ledger.reserve("head", "base", Scope::Full).unwrap();

        ledger.release("head", "base", draft.attempt, 42).unwrap();
        let released = ledger.get("head", "base").unwrap().unwrap();
        assert_eq!(
            (
                released.scope,
                released.attempt,
                released.pipeline_id,
                released.turned_ready
            ),
            (Scope::Draft, draft.attempt + 1, None, true)
        );
        assert!(!ledger.turns_ready("head", "base", Scope::Full).unwrap());

        let full = ledger.reserve("head", "base", Scope::Full).unwrap();
        assert_eq!(
            (full.scope, full.attempt, full.turned_ready, full.repeats),
            (Scope::Full, draft.attempt + 2, false, None)
        );

        let retry_draft = ledger.reserve("head-retry", "base", Scope::Draft).unwrap();
        ledger
            .attach("head-retry", "base", retry_draft.attempt, 43)
            .unwrap();
        ledger.reserve("head-retry", "base", Scope::Full).unwrap();
        ledger
            .finish(
                "head-retry",
                "base",
                retry_draft.attempt,
                43,
                VerificationState::Rejected,
                None,
            )
            .unwrap();

        let retried = ledger.retry("head-retry", "base").unwrap();
        assert_eq!((retried.scope, retried.turned_ready), (Scope::Draft, true));
        assert!(
            !ledger
                .turns_ready("head-retry", "base", Scope::Full)
                .unwrap()
        );

        let promoted = ledger.reserve("head-retry", "base", Scope::Full).unwrap();
        assert_eq!(
            (promoted.scope, promoted.turned_ready),
            (Scope::Full, false)
        );
    }

    #[test]
    fn a_merge_tree_verified_once_is_carried_to_another_head() {
        let directory = tempfile::tempdir().unwrap();
        let ledger = Ledger::new(directory.path()).unwrap();
        let first = ledger.reserve("head", "base", Scope::Full).unwrap();
        ledger
            .record_tree("head", "base", first.attempt, "tree")
            .unwrap();
        assert!(
            ledger
                .record_tree("head", "base", first.attempt, "other")
                .is_err(),
            "one attempt judges one tree"
        );
        assert_eq!(ledger.verified_tree("tree").unwrap(), None);
        ledger.attach("head", "base", first.attempt, 42).unwrap();
        ledger
            .finish(
                "head",
                "base",
                first.attempt,
                42,
                VerificationState::Verified,
                None,
            )
            .unwrap();
        let from = ledger.verified_tree("tree").unwrap().unwrap();

        let second = ledger.reserve("rebased", "base", Scope::Full).unwrap();
        ledger
            .record_tree("rebased", "base", second.attempt, "tree")
            .unwrap();
        ledger
            .carry(
                "rebased",
                "base",
                second.attempt,
                &from,
                "same merge".into(),
            )
            .unwrap();

        let carried = ledger.get("rebased", "base").unwrap().unwrap();
        assert_eq!(
            (carried.state, carried.pipeline_id, carried.announced),
            (VerificationState::Verified, None, true)
        );
        assert_eq!(carried.carried_from.as_deref(), Some(from.as_str()));
        assert_eq!(
            ledger.answering_pipeline("rebased", "base").unwrap(),
            Some(42),
            "the jobs of the verification it carried answer for it"
        );
    }

    #[test]
    fn carry_forward_requires_prior_full_green_and_complete_disjoint_proof() {
        let directory = tempfile::tempdir().unwrap();
        let ledger = Ledger::new(directory.path()).unwrap();
        let check = DisjointCheck {
            domains_disjoint: true,
            merge_tree: Some("a".repeat(40)),
        };
        assert!(
            ledger
                .carry_forward("head", "missing", "new", "".into(), &check)
                .is_err()
        );
        for state in [VerificationState::Rejected, VerificationState::Cancelled] {
            let base = format!("{state:?}");
            finish_entry(&ledger, "head", &base, state);
            assert!(
                ledger
                    .carry_forward("head", &base, "new", "".into(), &check)
                    .is_err()
            );
        }
        finish_entry(&ledger, "head", "old", VerificationState::Verified);
        for check in [
            DisjointCheck {
                domains_disjoint: false,
                merge_tree: Some("a".repeat(40)),
            },
            DisjointCheck {
                domains_disjoint: true,
                merge_tree: None,
            },
        ] {
            assert!(
                ledger
                    .carry_forward("head", "old", "new", "".into(), &check)
                    .is_err()
            );
        }
        assert!(ledger.get("head", "new").unwrap().is_none());
    }

    #[test]
    fn a_pass_carried_forward_stands_on_the_new_base() {
        let directory = tempfile::tempdir().unwrap();
        let ledger = Ledger::new(directory.path()).unwrap();
        finish_entry(&ledger, "head", "zz-old", VerificationState::Verified);
        ledger
            .with_locked_data(|data| {
                data.verifications
                    .get_mut("head:zz-old")
                    .unwrap()
                    .updated_at = unix_time_secs()? + 60;
                ledger.write(data)
            })
            .unwrap();

        ledger
            .carry_forward(
                "head",
                "zz-old",
                "aa-new",
                "untouched".into(),
                &DisjointCheck {
                    domains_disjoint: true,
                    merge_tree: Some("tree".into()),
                },
            )
            .unwrap();

        assert_eq!(
            ledger.latest_base("head").unwrap(),
            Some(Latest {
                base: "aa-new".into(),
                state: VerificationState::Verified,
                scope: Scope::Full,
            })
        );
        assert_eq!(
            ledger.answering_pipeline("head", "aa-new").unwrap(),
            Some(42)
        );
        assert!(
            ledger
                .carry_forward(
                    "head",
                    "zz-old",
                    "aa-new",
                    "again".into(),
                    &DisjointCheck {
                        domains_disjoint: true,
                        merge_tree: Some("tree".into())
                    }
                )
                .is_err(),
            "a base is carried to once"
        );
        let retried = ledger.retry("head", "aa-new").unwrap();
        assert_eq!(retried.base_advance, None);
        assert_eq!(retried.carried_from, None);
    }

    #[test]
    fn only_a_draft_reserved_as_full_turns_ready() {
        let directory = tempfile::tempdir().unwrap();
        let ledger = Ledger::new(directory.path()).unwrap();

        assert!(!ledger.turns_ready("head", "base", Scope::Full).unwrap());
        ledger.reserve("head", "base", Scope::Draft).unwrap();
        assert!(!ledger.turns_ready("head", "base", Scope::Draft).unwrap());
        assert!(ledger.turns_ready("head", "base", Scope::Full).unwrap());
        ledger.reserve("head", "base", Scope::Full).unwrap();
        assert!(!ledger.turns_ready("head", "base", Scope::Full).unwrap());
    }

    #[test]
    fn a_full_verification_answers_for_a_draft() {
        let directory = tempfile::tempdir().unwrap();
        let ledger = Ledger::new(directory.path()).unwrap();
        let full = ledger.reserve("head", "base", Scope::Full).unwrap();

        let draft = ledger.reserve("head", "base", Scope::Draft).unwrap();

        assert_eq!(draft, full);
    }

    #[test]
    fn a_draft_pass_is_no_pass_of_the_merge() {
        let directory = tempfile::tempdir().unwrap();
        let ledger = Ledger::new(directory.path()).unwrap();
        let draft = ledger.reserve("head", "base-one", Scope::Draft).unwrap();
        ledger
            .attach("head", "base-one", draft.attempt, 42)
            .unwrap();
        ledger
            .finish(
                "head",
                "base-one",
                draft.attempt,
                42,
                VerificationState::Verified,
                None,
            )
            .unwrap();

        assert_eq!(ledger.last_pass("head", "base-current").unwrap(), None);
    }

    #[test]
    fn a_head_stands_on_the_base_it_was_last_verified_against() {
        let directory = tempfile::tempdir().unwrap();
        let ledger = Ledger::new(directory.path()).unwrap();
        assert_eq!(ledger.latest_base("head").unwrap(), None);
        ledger.reserve("head", "base-one", Scope::Draft).unwrap();
        ledger.reserve("other", "base-two", Scope::Draft).unwrap();

        assert_eq!(
            ledger.latest_base("head").unwrap(),
            Some(Latest {
                base: "base-one".into(),
                state: VerificationState::Testing,
                scope: Scope::Draft,
            })
        );
    }

    #[test]
    fn last_pass_selects_the_latest_of_two_older_verified_bases() {
        let directory = tempfile::tempdir().unwrap();
        let ledger = Ledger::new(directory.path()).unwrap();
        finish_entry(&ledger, "head", "base-one", VerificationState::Verified);
        finish_entry(&ledger, "head", "base-two", VerificationState::Verified);

        assert_eq!(
            ledger.last_pass("head", "base-current").unwrap(),
            Some("base-two".into())
        );
    }

    #[test]
    fn last_pass_ignores_a_later_rejected_entry() {
        let directory = tempfile::tempdir().unwrap();
        let ledger = Ledger::new(directory.path()).unwrap();
        finish_entry(&ledger, "head", "base-one", VerificationState::Verified);
        finish_entry(&ledger, "head", "base-two", VerificationState::Rejected);

        assert_eq!(
            ledger.last_pass("head", "base-current").unwrap(),
            Some("base-one".into())
        );
    }

    #[test]
    fn last_pass_ignores_the_current_verified_base() {
        let directory = tempfile::tempdir().unwrap();
        let ledger = Ledger::new(directory.path()).unwrap();
        finish_entry(&ledger, "head", "base-one", VerificationState::Verified);
        finish_entry(&ledger, "head", "base-two", VerificationState::Verified);

        assert_eq!(
            ledger.last_pass("head", "base-two").unwrap(),
            Some("base-one".into())
        );
    }

    #[test]
    fn last_pass_ignores_another_heads_later_verified_entry() {
        let directory = tempfile::tempdir().unwrap();
        let ledger = Ledger::new(directory.path()).unwrap();
        finish_entry(&ledger, "head-one", "base-one", VerificationState::Verified);
        finish_entry(&ledger, "head-two", "base-two", VerificationState::Verified);

        assert_eq!(
            ledger.last_pass("head-one", "base-current").unwrap(),
            Some("base-one".into())
        );
    }

    #[test]
    fn last_pass_ignores_a_later_testing_entry() {
        let directory = tempfile::tempdir().unwrap();
        let ledger = Ledger::new(directory.path()).unwrap();
        finish_entry(&ledger, "head", "base-one", VerificationState::Verified);
        ledger.reserve("head", "base-two", Scope::Full).unwrap();

        assert_eq!(
            ledger.last_pass("head", "base-current").unwrap(),
            Some("base-one".into())
        );
    }

    #[test]
    fn exact_head_and_base_reuse_one_durable_reservation() {
        let directory = tempfile::tempdir().unwrap();
        let ledger = Ledger::new(directory.path()).unwrap();

        let first = ledger.reserve("head", "base", Scope::Full).unwrap();
        let second = ledger.reserve("head", "base", Scope::Full).unwrap();

        assert_eq!(first, second);
        assert_eq!(first.attempt, 1);
        assert_eq!(first.pipeline_id, None);
    }

    #[test]
    fn changed_head_or_base_is_a_new_verification_key() {
        let directory = tempfile::tempdir().unwrap();
        let ledger = Ledger::new(directory.path()).unwrap();
        ledger.reserve("head-one", "base-one", Scope::Full).unwrap();
        ledger.reserve("head-two", "base-one", Scope::Full).unwrap();
        ledger.reserve("head-one", "base-two", Scope::Full).unwrap();

        assert_eq!(
            ledger.get("head-two", "base-one").unwrap().unwrap().attempt,
            1
        );
        assert_eq!(
            ledger.get("head-one", "base-two").unwrap().unwrap().attempt,
            1
        );
    }

    #[test]
    fn job_retries_refresh_the_owned_pipeline_without_changing_its_identity() {
        let directory = tempfile::tempdir().unwrap();
        let ledger = Ledger::new(directory.path()).unwrap();
        ledger.reserve("head", "base", Scope::Full).unwrap();
        ledger.attach("head", "base", 1, 42).unwrap();
        ledger.announce("head", "base", 1, 42).unwrap();
        for state in [
            VerificationState::Rejected,
            VerificationState::Testing,
            VerificationState::Verified,
            VerificationState::Testing,
            VerificationState::Rejected,
        ] {
            ledger.finish("head", "base", 1, 42, state, None).unwrap();
            let entry = ledger.get("head", "base").unwrap().unwrap();
            assert_eq!(entry.state, state);
            assert_eq!(entry.attempt, 1);
            assert_eq!(entry.pipeline_id, Some(42));
            assert!(entry.announced);
        }
        assert!(
            ledger
                .finish("head", "base", 1, 43, VerificationState::Verified, None)
                .is_err()
        );
        assert!(
            ledger
                .finish("head", "base", 2, 42, VerificationState::Verified, None)
                .is_err()
        );
        assert!(ledger.attach("head", "base", 1, 43).is_err());
        ledger.release("head", "base", 1, 42).unwrap();
        assert_eq!(ledger.get("head", "base").unwrap().unwrap().attempt, 2);
    }

    #[test]
    fn retry_requires_the_exact_terminal_key() {
        let directory = tempfile::tempdir().unwrap();
        let ledger = Ledger::new(directory.path()).unwrap();
        ledger.reserve("head", "base", Scope::Full).unwrap();
        ledger.attach("head", "base", 1, 42).unwrap();
        assert!(ledger.retry("head", "base").is_err());
        ledger
            .finish("head", "base", 1, 42, VerificationState::Rejected, None)
            .unwrap();
        assert!(ledger.retry("head", "other-base").is_err());
        let retry = ledger.retry("head", "base").unwrap();
        assert_eq!(retry.attempt, 2);
        assert_eq!(retry.pipeline_id, None);
        assert_eq!(ledger.get("head", "base").unwrap().unwrap().attempt, 2);
    }

    #[test]
    fn a_cancelled_head_is_readmitted_on_the_current_base_without_rewriting_its_receipt() {
        let directory = tempfile::tempdir().unwrap();
        let ledger = Ledger::new(directory.path()).unwrap();
        finish_entry(&ledger, "head", "old-base", VerificationState::Cancelled);
        ledger
            .finish(
                "head",
                "old-base",
                1,
                42,
                VerificationState::Cancelled,
                Some("stopped".into()),
            )
            .unwrap();
        let receipt = ledger.get("head", "old-base").unwrap().unwrap();

        let admitted = ledger.readmit("head", "current-base").unwrap();

        assert_eq!(ledger.get("head", "old-base").unwrap().unwrap(), receipt);
        assert_eq!(receipt.state, VerificationState::Cancelled);
        assert_eq!(receipt.pipeline_id, Some(42));
        assert_eq!(admitted.state, VerificationState::Testing);
        assert_eq!(admitted.attempt, 1);
        assert_eq!(admitted.pipeline_id, None);
        assert_eq!(admitted.scope, Scope::Full);
        assert_eq!(admitted.detail, None);
        assert_eq!(admitted.carried_from, None);
        assert_eq!(
            ledger.latest_base("head").unwrap().unwrap().base,
            "current-base"
        );
    }

    #[test]
    fn readmission_is_idempotent_and_refuses_an_open_lease() {
        let directory = tempfile::tempdir().unwrap();
        let ledger = Ledger::new(directory.path()).unwrap();
        finish_entry(&ledger, "head", "old-base", VerificationState::Cancelled);
        let first = ledger.readmit("head", "current-base").unwrap();
        let second = ledger.readmit("head", "current-base").unwrap();
        assert_eq!(first.attempt, second.attempt);
        assert_eq!(second.state, VerificationState::Testing);
        assert_eq!(
            ledger.get("head", "old-base").unwrap().unwrap().state,
            VerificationState::Cancelled
        );

        let directory = tempfile::tempdir().unwrap();
        let ledger = Ledger::new(directory.path()).unwrap();
        ledger.reserve("head", "old-base", Scope::Full).unwrap();
        ledger.attach("head", "old-base", 1, 9).unwrap();
        let error = ledger
            .readmit("head", "current-base")
            .unwrap_err()
            .to_string();
        assert!(error.contains("still testing"), "{error}");
        let leased = ledger.get("head", "old-base").unwrap().unwrap();
        assert_eq!(leased.state, VerificationState::Testing);
        assert_eq!(leased.pipeline_id, Some(9));
        assert_eq!(leased.attempt, 1);
        assert!(ledger.get("head", "current-base").unwrap().is_none());

        let directory = tempfile::tempdir().unwrap();
        let ledger = Ledger::new(directory.path()).unwrap();
        finish_entry(&ledger, "head", "old-base", VerificationState::Cancelled);
        ledger.reserve("head", "current-base", Scope::Full).unwrap();
        ledger.attach("head", "current-base", 1, 11).unwrap();
        let active = ledger.readmit("head", "current-base").unwrap();
        assert_eq!(active.attempt, 1);
        assert_eq!(active.pipeline_id, Some(11));
        assert_eq!(active.state, VerificationState::Testing);
        assert_eq!(
            ledger.get("head", "old-base").unwrap().unwrap().state,
            VerificationState::Cancelled
        );
    }

    #[test]
    fn a_verified_draft_is_not_a_full_proof_on_the_new_base() {
        let directory = tempfile::tempdir().unwrap();
        let ledger = Ledger::new(directory.path()).unwrap();
        let draft = ledger.reserve("head", "draft-base", Scope::Draft).unwrap();
        ledger
            .attach("head", "draft-base", draft.attempt, 7)
            .unwrap();
        ledger
            .finish(
                "head",
                "draft-base",
                draft.attempt,
                7,
                VerificationState::Verified,
                Some("draft passed".into()),
            )
            .unwrap();
        let old = ledger.get("head", "draft-base").unwrap().unwrap();
        let admitted = ledger.readmit("head", "current-base").unwrap();
        assert_eq!(ledger.get("head", "draft-base").unwrap().unwrap(), old);
        assert_eq!(ledger.last_pass("head", "current-base").unwrap(), None);
        assert_eq!(admitted.tree, None);
        assert_eq!(admitted.tests, None);
        assert_eq!(admitted.state, VerificationState::Testing);
        assert_eq!(admitted.scope, Scope::Draft);
        assert_eq!(admitted.carried_from, None);
        assert_eq!(admitted.repeats, None);
        let promoted = ledger.reserve("head", "current-base", Scope::Full).unwrap();
        assert_eq!(promoted.scope, Scope::Full);
        assert_eq!(promoted.state, VerificationState::Testing);
        assert_eq!(promoted.repeats, None);
        assert_eq!(promoted.carried_from, None);
        assert_eq!(
            ledger.get("head", "draft-base").unwrap().unwrap().state,
            VerificationState::Verified
        );
    }

    #[test]
    fn readmission_never_reopens_a_current_verdict_or_moves_an_unattached_attempt() {
        for state in [
            VerificationState::Verified,
            VerificationState::Rejected,
            VerificationState::Cancelled,
        ] {
            let directory = tempfile::tempdir().unwrap();
            let ledger = Ledger::new(directory.path()).unwrap();
            finish_entry(&ledger, "head", "current", state);
            let before = ledger.get("head", "current").unwrap().unwrap();
            assert_eq!(ledger.readmit("head", "current").unwrap(), before);
            assert_eq!(ledger.get("head", "current").unwrap().unwrap(), before);
        }
        let directory = tempfile::tempdir().unwrap();
        let ledger = Ledger::new(directory.path()).unwrap();
        let before = ledger.reserve("head", "old", Scope::Full).unwrap();
        assert!(ledger.readmit("head", "current").is_err());
        assert_eq!(ledger.get("head", "old").unwrap().unwrap(), before);
        assert!(ledger.get("head", "current").unwrap().is_none());
    }

    #[test]
    fn readmission_selects_current_even_when_the_clock_has_not_advanced() {
        let directory = tempfile::tempdir().unwrap();
        let ledger = Ledger::new(directory.path()).unwrap();
        finish_entry(&ledger, "head", "zz-old", VerificationState::Cancelled);
        ledger
            .with_locked_data(|data| {
                data.verifications
                    .get_mut("head:zz-old")
                    .unwrap()
                    .updated_at = unix_time_secs()? + 60;
                ledger.write(data)
            })
            .unwrap();
        let old = ledger.get("head", "zz-old").unwrap().unwrap();
        ledger.readmit("head", "aa-current").unwrap();
        assert_eq!(
            ledger.latest_base("head").unwrap().unwrap().base,
            "aa-current"
        );
        ledger
            .record_tree("head", "aa-current", 1, "merge-tree")
            .unwrap();
        ledger.attach("head", "aa-current", 1, 43).unwrap();
        ledger.announce("head", "aa-current", 1, 43).unwrap();
        assert_eq!(
            ledger.latest_base("head").unwrap().unwrap().base,
            "aa-current"
        );
        ledger
            .finish(
                "head",
                "aa-current",
                1,
                43,
                VerificationState::Rejected,
                None,
            )
            .unwrap();
        assert_eq!(
            ledger.latest_base("head").unwrap().unwrap().base,
            "aa-current"
        );
        ledger.retry("head", "aa-current").unwrap();
        ledger
            .reject("head", "aa-current", 2, "merge conflict".into())
            .unwrap();
        assert_eq!(
            ledger.latest_base("head").unwrap().unwrap().base,
            "aa-current"
        );
        assert_eq!(ledger.get("head", "zz-old").unwrap().unwrap(), old);
    }

    #[test]
    fn a_new_reservation_stands_on_the_new_base_when_the_clock_is_behind() {
        let directory = tempfile::tempdir().unwrap();
        let ledger = Ledger::new(directory.path()).unwrap();
        let (prior, unrelated, ahead) = same_head_ahead_of_the_clock(&ledger);

        let admitted = ledger.reserve("head", "aa-new", Scope::Full).unwrap();

        assert_eq!(ledger.latest_base("head").unwrap().unwrap().base, "aa-new");
        assert_eq!(admitted.state, VerificationState::Testing);
        assert_eq!(admitted.updated_at, ahead + 1);
        assert_eq!(
            ledger.reserve("head", "aa-new", Scope::Full).unwrap(),
            admitted
        );
        assert_eq!(
            ledger.reserve("head", "zz-old", Scope::Full).unwrap(),
            prior
        );
        assert_eq!(ledger.get("head", "zz-old").unwrap().unwrap(), prior);
        assert_eq!(ledger.get("other", "zz-other").unwrap().unwrap(), unrelated);
    }

    #[test]
    fn a_new_base_admission_stands_when_the_clock_is_behind() {
        let directory = tempfile::tempdir().unwrap();
        let ledger = Ledger::new(directory.path()).unwrap();
        let (prior, unrelated, ahead) = same_head_ahead_of_the_clock(&ledger);

        ledger.reserve("head", "aa-new", Scope::Full).unwrap();

        let admitted = ledger.get("head", "aa-new").unwrap().unwrap();
        assert_eq!(ledger.latest_base("head").unwrap().unwrap().base, "aa-new");
        assert_eq!(admitted.state, VerificationState::Testing);
        assert_eq!(admitted.updated_at, ahead + 1);
        assert_eq!(admitted.repeats, None);
        assert_eq!(ledger.get("head", "zz-old").unwrap().unwrap(), prior);
        assert_eq!(ledger.get("other", "zz-other").unwrap().unwrap(), unrelated);
    }

    #[test]
    fn a_new_admission_rejects_a_timestamp_that_cannot_advance() {
        let directory = tempfile::tempdir().unwrap();
        let ledger = Ledger::new(directory.path()).unwrap();
        finish_entry(&ledger, "head", "zz-old", VerificationState::Rejected);
        stamp(&ledger, "head", "zz-old", u64::MAX);
        let prior = ledger.get("head", "zz-old").unwrap().unwrap();

        assert_eq!(
            ledger.reserve("head", "zz-old", Scope::Full).unwrap(),
            prior
        );
        let error = ledger
            .reserve("head", "aa-new", Scope::Full)
            .unwrap_err()
            .to_string();
        assert!(error.contains("overflowed"), "{error}");
        assert!(ledger.get("head", "aa-new").unwrap().is_none());
        assert_eq!(ledger.get("head", "zz-old").unwrap().unwrap(), prior);
    }

    #[test]
    fn releasing_a_stopped_pipeline_keeps_the_verification_open_on_a_fresh_attempt() {
        let directory = tempfile::tempdir().unwrap();
        let ledger = Ledger::new(directory.path()).unwrap();
        ledger.reserve("head", "base", Scope::Full).unwrap();
        ledger.attach("head", "base", 1, 42).unwrap();
        ledger.announce("head", "base", 1, 42).unwrap();

        assert!(ledger.release("head", "base", 1, 43).is_err());
        ledger.release("head", "base", 1, 42).unwrap();

        let entry = ledger.get("head", "base").unwrap().unwrap();
        assert_eq!(entry.state, VerificationState::Testing);
        assert_eq!(entry.attempt, 2);
        assert_eq!(entry.pipeline_id, None);
        assert!(!entry.announced);
        assert_eq!(entry.detail, None);
    }

    /// A stop reopens the whole current plan. Failed-only reruns are retired.
    #[test]
    fn a_released_attempt_runs_the_whole_current_plan() {
        let directory = tempfile::tempdir().unwrap();
        let ledger = Ledger::new(directory.path()).unwrap();
        ledger.reserve("head", "base", Scope::Full).unwrap();
        ledger.attach("head", "base", 1, 42).unwrap();

        ledger.release("head", "base", 1, 42).unwrap();

        let entry = ledger.get("head", "base").unwrap().unwrap();
        assert_eq!(entry.repeats, None);

        ledger.attach("head", "base", 2, 43).unwrap();
        ledger.release("head", "base", 2, 43).unwrap();
        assert_eq!(
            ledger.get("head", "base").unwrap().unwrap().repeats,
            None,
            "a later stop still requires the full plan"
        );
    }

    #[test]
    fn clear_repeats_requires_exact_pipeline_ownership() {
        let directory = tempfile::tempdir().unwrap();
        let ledger = Ledger::new(directory.path()).unwrap();
        ledger.reserve("head", "base", Scope::Full).unwrap();
        ledger.attach("head", "base", 1, 42).unwrap();
        ledger
            .with_locked_data(|data| {
                data.verifications.get_mut("head:base").unwrap().repeats =
                    Some(Repeat::RestOfDraft {
                        tests: None,
                        pipeline: Some(41),
                    });
                ledger.write(data)
            })
            .unwrap();

        assert!(ledger.clear_repeats("head", "base", 1, 43).is_err());
        ledger.clear_repeats("head", "base", 1, 42).unwrap();
        assert_eq!(ledger.get("head", "base").unwrap().unwrap().repeats, None);
    }

    #[test]
    fn rejection_without_pipeline_is_terminal() {
        let directory = tempfile::tempdir().unwrap();
        let ledger = Ledger::new(directory.path()).unwrap();
        let entry = ledger.reserve("head", "base", Scope::Full).unwrap();

        ledger
            .reject(
                "head",
                "base",
                entry.attempt,
                "merge conflict against base".into(),
            )
            .unwrap();

        let rejected = ledger.get("head", "base").unwrap().unwrap();
        assert_eq!(rejected.state, VerificationState::Rejected);
        assert_eq!(rejected.pipeline_id, None);
        assert_eq!(
            rejected.detail.as_deref(),
            Some("merge conflict against base")
        );
    }
}
