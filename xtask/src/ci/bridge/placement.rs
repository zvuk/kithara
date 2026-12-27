use std::{collections::BTreeMap, num::NonZeroU64};

use anyhow::{Context, Result, ensure};
use kithara_devtools::common::timestamp::unix_time_secs;
use serde::{Deserialize, Serialize};

use super::model::{PullRequest, Scope, validate_sha};
use crate::ci::{
    PipelineKind,
    environment::CacheTrust,
    lane::plan::{PlanRequest, Purpose, bridge::FrozenPlan},
};

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Placement {
    pub(super) plan: FrozenPlan,
    pub(super) pull_number: u64,
    pub(super) branch: String,
    pub(super) source_tree: String,
    pub(super) merge_commit: String,
    pub(super) queue_seconds: NonZeroU64,
}

impl Placement {
    pub(super) fn scope(&self) -> Scope {
        if self.plan.request.kind == PipelineKind::Branch {
            Scope::Draft
        } else {
            Scope::Full
        }
    }

    pub(super) fn matches(&self, pull: &PullRequest) -> bool {
        let identity = &self.plan.request.identity;
        self.pull_number == pull.number
            && self.branch == pull.head_branch
            && self.scope() == pull.scope
            && (pull.scope != Scope::Draft
                || pull.tests.as_ref().is_ok_and(|tests| *tests == self.plan.request.draft_tests))
            && identity.head == pull.head_sha
            && pull.head_repository.as_ref() == Some(&identity.repository)
    }

    pub(super) fn reference(&self, attempt: u64) -> String {
        let identity = &self.plan.request.identity;
        let native = super::reconcile::quarantine_ref(
            &identity.head,
            &identity.base,
            attempt,
            self.scope(),
        );
        native.replacen("gh/", &format!("gh/plan-{}/", self.plan.generation), 1)
    }

    pub(super) fn variables(&self, attempt: u64) -> Result<BTreeMap<String, String>> {
        let mut variables = self.plan.gitlab.clone();
        variables.insert(
            "KITHARA_CACHE_TRUST".into(),
            CacheTrust::Quarantine.as_str().into(),
        );
        if self.plan.request.kind == PipelineKind::MergeRequest {
            variables.insert(
                "KITHARA_MERGE_REQUEST_BASE_SHA".into(),
                self.plan.request.identity.base.clone(),
            );
        }
        variables.insert("KITHARA_PLAN_ATTEMPT".into(), attempt.to_string());
        variables.insert("KITHARA_PLAN_POLICY".into(), self.plan.policy.clone());
        variables.insert(
            "KITHARA_PLAN_REQUEST".into(),
            serde_json::to_string(&self.plan.request)?,
        );
        Ok(variables)
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Execution {
    pub(super) placement: Placement,
    pub(super) deadline: u64,
    pub(super) gitlab_requested: bool,
    pub(super) github_requested: bool,
    pub(super) github_run: Option<u64>,
    pub(super) github_cancellation: Option<Cancellation>,
    pub(super) queue_blocked: bool,
    pub(super) cancellation: Option<Cancellation>,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub(super) enum Cancellation {
    Requested,
    Observed,
}

pub(super) enum StopReport {
    Requested,
    Terminal(Vec<u64>),
}

impl Execution {
    pub(super) fn new(placement: Placement) -> Result<Self> {
        let deadline = unix_time_secs()?
            .checked_add(placement.queue_seconds.get())
            .context("placement queue deadline overflow")?;
        Ok(Self {
            placement,
            deadline,
            gitlab_requested: false,
            github_requested: false,
            github_run: None,
            github_cancellation: None,
            queue_blocked: false,
            cancellation: None,
        })
    }
}

pub(super) fn check_request(
    request: &PlanRequest,
    pull: &PullRequest,
    source_tree: &str,
    merge_tree: &str,
) -> Result<()> {
    let identity = &request.identity;
    ensure!(
        identity.head == pull.head_sha
            && pull.head_repository.as_ref() == Some(&identity.repository)
            && identity.policy_revision == identity.base
            && validate_sha(&identity.head)
            && validate_sha(&identity.base),
        "placement does not match the authorized source and controller"
    );
    let (kind, tests) = match pull.scope {
        Scope::Full => (PipelineKind::MergeRequest, None),
        Scope::Draft => (
            PipelineKind::Branch,
            pull.tests
                .as_ref()
                .map_err(|error| anyhow::anyhow!("{error}"))?
                .as_ref(),
        ),
    };
    ensure!(
        request.kind == kind
            && request.draft_tests.as_ref() == tests
            && !request.full
            && request.only.is_empty()
            && request.narrow.is_none()
            && request.parameters.is_empty(),
        "placement cannot change the pull request scope"
    );
    let trees = &identity.expected_trees;
    ensure!(
        trees.get(&Purpose::Merge).is_some_and(|tree| tree == merge_tree)
            && trees.get(&Purpose::SourceHead).is_none_or(|tree| tree == source_tree)
            && !trees.contains_key(&Purpose::Revision),
        "expected trees do not match the source head and judged merge"
    );
    Ok(())
}
