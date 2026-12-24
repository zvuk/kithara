use std::{
    collections::BTreeMap,
    fs::{self, OpenOptions},
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, bail};
use kithara_devtools::{
    common::timestamp::unix_time_secs,
    lock::{FileLock, Wait},
    publication::replace_file,
};
use serde::{Deserialize, Serialize};

use super::model::{Scope, VerificationState};
use crate::affected::DisjointCheck;

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct LedgerEntry {
    pub(super) state: VerificationState,
    pub(super) attempt: u64,
    pub(super) pipeline_id: Option<u64>,
    pub(super) announced: bool,
    pub(super) detail: Option<String>,
    /// Entries written before drafts were scoped were all full verifications.
    #[serde(default)]
    pub(super) scope: Scope,
    updated_at: u64,
    /// The tree of the merge commit the verification judged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) tree: Option<String>,
    /// What this full run leaves out because an earlier run of the same head
    /// already answered for it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) repeats: Option<Repeat>,
    /// The test block a draft's run was given, which the rest of that draft
    /// run leaves out once it turns ready.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) tests: Option<String>,
    /// The verification whose verdict this one stands on without a pipeline.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) carried_from: Option<String>,
    /// The pull request was marked ready while this draft's run was going;
    /// its full run follows the draft's verdict.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(super) turned_ready: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) base_advance: Option<BaseAdvance>,
}

/// An auditable decision tied to both exact bases and the unchanged head.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct BaseAdvance {
    pub(super) head_sha: String,
    pub(super) base_1: String,
    pub(super) base_2: String,
    pub(super) disjoint_check: DisjointCheck,
}

/// The part of a full verification that an earlier run of the same head did
/// not already answer for.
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
}

/// The verification of a head that changed last.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct Latest {
    pub(super) base: String,
    pub(super) state: VerificationState,
    pub(super) scope: Scope,
}

/// What the bridge last posted on one default-branch commit.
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
    /// Older ledgers have no such field, meaning nothing has been posted yet.
    #[serde(default)]
    default_branch: BTreeMap<String, DefaultBranchStatus>,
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

    pub(super) fn record_default_branch(
        &self,
        sha: &str,
        status: DefaultBranchStatus,
    ) -> Result<()> {
        self.with_locked_data(|data| {
            data.default_branch.insert(sha.to_owned(), status);
            self.write(data)
        })
    }

    pub(super) fn forget_default_branch(&self, sha: &str) -> Result<()> {
        self.with_locked_data(|data| {
            data.default_branch.remove(sha);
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

    /// The most recently updated pass for this head against a different base.
    /// Equal timestamps choose the lexicographically later ledger key.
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

    /// The base of the verification of this head that changed last, whatever
    /// its scope or state. Equal timestamps choose the later ledger key.
    pub(super) fn latest_base(&self, head_sha: &str) -> Result<Option<Latest>> {
        self.with_locked_data(|data| {
            Ok(data
                .verifications
                .iter()
                .filter_map(|(key, entry)| {
                    let (head, base) = key.split_once(':')?;
                    (head == head_sha).then_some((entry.updated_at, key, base, entry))
                })
                .max_by_key(|(updated_at, key, _, _)| (*updated_at, *key))
                .map(|(_, _, base, entry)| Latest {
                    base: base.to_owned(),
                    state: entry.state,
                    scope: entry.scope,
                }))
        })
    }

    /// Whether reserving this head against this base in `scope` turns a
    /// draft's verification into a full one.
    pub(super) fn turns_ready(&self, head_sha: &str, base_sha: &str, scope: Scope) -> Result<bool> {
        self.with_locked_data(|data| {
            Ok(scope == Scope::Full
                && data
                    .verifications
                    .get(&ledger_key(head_sha, base_sha))
                    .is_some_and(|entry| entry.scope == Scope::Draft && !entry.turned_ready))
        })
    }

    /// The verification of this head against this base, opened when there is
    /// none. A full verification answers for a draft.
    ///
    /// A draft that turned ready during its run keeps answering until that
    /// verdict. Stopping it wastes the same merge. A passed draft opens its
    /// next try as a full run covering only unrun work. A rejected draft or one
    /// without a run opens it whole.
    pub(super) fn reserve(
        &self,
        head_sha: &str,
        base_sha: &str,
        scope: Scope,
    ) -> Result<LedgerEntry> {
        self.with_locked_data(|data| {
            let key = ledger_key(head_sha, base_sha);
            if let Some(entry) = data.verifications.get_mut(&key) {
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
    /// A repeat of failed jobs ran the rest of the merge on another tree.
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

    /// Settle an open try with the verdict of `from`, which judged the
    /// same merge, without a pipeline of its own.
    pub(super) fn carry(
        &self,
        head_sha: &str,
        base_sha: &str,
        attempt: u64,
        from: &str,
        detail: String,
    ) -> Result<()> {
        self.update(head_sha, base_sha, |data, key| {
            let entry = testing_attempt(data, key, attempt)?;
            if entry.pipeline_id.is_some() {
                bail!("verification {key} attempt {attempt} already runs a pipeline");
            }
            if !whole_proof(data, from)? {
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

    /// The pipeline whose jobs answer for this verification: its own, or that
    /// of the verification it carried its verdict from.
    pub(super) fn answering_pipeline(&self, head_sha: &str, base_sha: &str) -> Result<Option<u64>> {
        self.with_locked_data(|data| answering_pipeline(data, head_sha, base_sha))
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

    /// Repeat unpassed work on the new base with its source execution evidence.
    pub(super) fn repeat_failed(
        &self,
        head_sha: &str,
        from_base: &str,
        base_sha: &str,
        jobs: Vec<String>,
    ) -> Result<()> {
        let mut entry = LedgerEntry {
            repeats: Some(Repeat::Failed {
                from: ledger_key(head_sha, from_base),
                jobs,
                pipeline: None,
            }),
            ..fresh(Scope::Full)?
        };
        self.with_locked_data(|data| {
            let key = ledger_key(head_sha, base_sha);
            if data.verifications.contains_key(&key) {
                bail!("verification {key} is already open");
            }
            if let Some(Repeat::Failed { pipeline, .. }) = &mut entry.repeats {
                *pipeline = answering_pipeline(data, head_sha, from_base)?;
            }
            entry.updated_at = admitted_updated_at(data, head_sha)?;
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
            if !entry.repeats.as_ref().is_some_and(Repeat::missing_source) {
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
            let Some(entry) = data.verifications.get_mut(&key) else {
                bail!("no verification recorded for {key}");
            };
            if entry.state == VerificationState::Testing {
                bail!("verification {key} is still testing");
            }
            reopen(entry)?;
            let retry = entry.clone();
            self.write(data)?;
            Ok(retry)
        })
    }

    /// Reserve a fresh key on the base admitted by the bridge owner.
    ///
    /// Old receipts and existing current keys stay unchanged. An open lease,
    /// including one not yet attached to a pipeline, cannot be moved. A prior
    /// draft's proof and selection do not answer for this new merge.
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
    /// run.
    ///
    /// Jobs passed on this merge tree stay answered. The first stop of a whole
    /// run reruns only `unpassed` jobs. If that stop finds no job, the try plan
    /// stays unchanged. A stop of a try that already repeats work requires the
    /// full plan, because one source pipeline cannot keep inherited success.
    pub(super) fn release(
        &self,
        head_sha: &str,
        base_sha: &str,
        attempt: u64,
        pipeline_id: u64,
        unpassed: Vec<String>,
    ) -> Result<()> {
        self.with_locked_data(|data| {
            let key = ledger_key(head_sha, base_sha);
            let entry = owned_pipeline(data, &key, attempt, pipeline_id)?;
            let already_partial = entry.repeats.is_some();
            reopen(entry)?;
            if already_partial {
                entry.repeats = None;
            } else if !unpassed.is_empty() {
                entry.repeats = Some(Repeat::Failed {
                    from: key.clone(),
                    jobs: unpassed,
                    pipeline: Some(pipeline_id),
                });
            }
            self.write(data)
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
    let Some(entry) = data.verifications.get_mut(key) else {
        bail!("verification {key} has not been reserved");
    };
    require_attempt(entry, key, attempt)?;
    if entry.state != VerificationState::Testing {
        bail!("verification {key} attempt {attempt} is terminal");
    }
    Ok(entry)
}

/// Open the next try on an entry, forgetting the run the last one owned.
fn reopen(entry: &mut LedgerEntry) -> Result<()> {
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
    if entry.repeats.as_ref().is_some_and(Repeat::missing_source) {
        entry.repeats = None;
    }
    entry.updated_at = entry.updated_at.max(unix_time_secs()?);
    Ok(())
}

/// A first try that has run nothing yet.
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

/// A new receipt of this head sorts after its latest receipt, even when that
/// receipt sits ahead of the clock or its key sorts later.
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

    /// A repeat of failed jobs judged only those jobs on its tree, so it
    /// answers for no other head that merges to the same tree.
    #[test]
    fn a_repeat_of_failed_jobs_stands_on_its_base_alone() {
        let directory = tempfile::tempdir().unwrap();
        let ledger = Ledger::new(directory.path()).unwrap();
        finish_entry(&ledger, "head", "base-one", VerificationState::Rejected);

        ledger
            .repeat_failed("head", "base-one", "base-two", vec!["linux:lint".into()])
            .unwrap();
        assert!(
            ledger
                .repeat_failed("head", "base-one", "base-two", Vec::new())
                .is_err(),
            "a base is repeated on once"
        );
        let repeat = ledger.reserve("head", "base-two", Scope::Full).unwrap();
        assert_eq!(
            repeat.repeats,
            Some(Repeat::Failed {
                from: "head:base-one".into(),
                jobs: vec!["linux:lint".into()],
                pipeline: Some(42),
            })
        );
        ledger
            .record_tree("head", "base-two", repeat.attempt, "tree")
            .unwrap();
        ledger
            .attach("head", "base-two", repeat.attempt, 43)
            .unwrap();
        ledger
            .finish(
                "head",
                "base-two",
                repeat.attempt,
                43,
                VerificationState::Verified,
                None,
            )
            .unwrap();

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
        let ledger = Ledger::new(directory.path()).unwrap();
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

    /// Marking a draft ready cancelled its running pipeline and started the
    /// same merge from scratch.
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

        ledger
            .release("head", "base", draft.attempt, 42, vec!["linux:test".into()])
            .unwrap();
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
        ledger.release("head", "base", 1, 42, Vec::new()).unwrap();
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
    fn a_repeat_of_failed_jobs_stands_on_the_new_base_when_the_clock_is_behind() {
        let directory = tempfile::tempdir().unwrap();
        let ledger = Ledger::new(directory.path()).unwrap();
        let (prior, unrelated, ahead) = same_head_ahead_of_the_clock(&ledger);

        ledger
            .repeat_failed("head", "zz-old", "aa-new", vec!["linux:lint".into()])
            .unwrap();

        let admitted = ledger.get("head", "aa-new").unwrap().unwrap();
        assert_eq!(ledger.latest_base("head").unwrap().unwrap().base, "aa-new");
        assert_eq!(admitted.state, VerificationState::Testing);
        assert_eq!(admitted.updated_at, ahead + 1);
        assert_eq!(
            admitted.repeats,
            Some(Repeat::Failed {
                from: "head:zz-old".into(),
                jobs: vec!["linux:lint".into()],
                pipeline: Some(42),
            })
        );
        assert!(
            ledger
                .repeat_failed("head", "zz-old", "aa-new", Vec::new())
                .is_err()
        );
        assert_eq!(ledger.get("head", "aa-new").unwrap().unwrap(), admitted);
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
        for repeat in [false, true] {
            let result = if repeat {
                ledger.repeat_failed("head", "zz-old", "aa-new", vec!["linux:lint".into()])
            } else {
                ledger.reserve("head", "aa-new", Scope::Full).map(drop)
            };
            let error = result.unwrap_err().to_string();
            assert!(error.contains("overflowed"), "{error}");
            assert!(ledger.get("head", "aa-new").unwrap().is_none());
        }
        assert_eq!(ledger.get("head", "zz-old").unwrap().unwrap(), prior);
    }

    /// A run someone stopped is released, not recorded. The verification stays
    /// open on a fresh try. The next tick pushes a new branch instead of
    /// reading a stopped pipeline.
    #[test]
    fn releasing_a_stopped_pipeline_keeps_the_verification_open_on_a_fresh_attempt() {
        let directory = tempfile::tempdir().unwrap();
        let ledger = Ledger::new(directory.path()).unwrap();
        ledger.reserve("head", "base", Scope::Full).unwrap();
        ledger.attach("head", "base", 1, 42).unwrap();
        ledger.announce("head", "base", 1, 42).unwrap();

        assert!(ledger.release("head", "base", 1, 43, Vec::new()).is_err());
        ledger.release("head", "base", 1, 42, Vec::new()).unwrap();

        let entry = ledger.get("head", "base").unwrap().unwrap();
        assert_eq!(entry.state, VerificationState::Testing);
        assert_eq!(entry.attempt, 2);
        assert_eq!(entry.pipeline_id, None);
        assert!(!entry.announced);
        assert_eq!(entry.detail, None);
    }

    /// GitHub CI passing again after the bridge stopped the run must not
    /// restart the merge tree. Work passed before the stop does not rerun.
    #[test]
    fn a_released_attempt_runs_again_only_what_the_stopped_run_had_not_passed() {
        let directory = tempfile::tempdir().unwrap();
        let ledger = Ledger::new(directory.path()).unwrap();
        ledger.reserve("head", "base", Scope::Full).unwrap();
        ledger.attach("head", "base", 1, 42).unwrap();

        ledger
            .release("head", "base", 1, 42, vec!["apple:test".into()])
            .unwrap();

        let entry = ledger.get("head", "base").unwrap().unwrap();
        assert_eq!(
            entry.repeats,
            Some(Repeat::Failed {
                from: ledger_key("head", "base"),
                jobs: vec!["apple:test".into()],
                pipeline: Some(42),
            })
        );

        ledger.attach("head", "base", 2, 43).unwrap();
        ledger.release("head", "base", 2, 43, Vec::new()).unwrap();
        assert_eq!(
            ledger.get("head", "base").unwrap().unwrap().repeats,
            None,
            "a stop of a partial try requires the full plan"
        );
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
