use std::{collections::BTreeMap, num::NonZeroU64, path::Path};

use anyhow::{Context, Result, ensure};
use kithara_devtools::common::timestamp::unix_time_secs;
use serde::{Deserialize, Serialize};

use super::{
    api::{Run, pipeline_controls},
    git::checkout_identity,
    model::{PullRequest, Scope, validate_sha},
    reconcile::quarantine_ref,
};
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
        review_scope(&self.plan.request)
    }

    pub(super) fn matches(&self, pull: &PullRequest) -> bool {
        self.pull_number == pull.number
            && self.branch == pull.head_branch
            && matches_request(&self.plan.request, pull)
    }

    pub(super) fn reference(&self, attempt: u64) -> String {
        review_ref(&self.plan.request, &self.plan.generation, attempt)
    }

    pub(super) fn variables(&self, attempt: u64) -> Result<BTreeMap<String, String>> {
        let mut variables = self.plan.gitlab.clone();
        let request = &self.plan.request;
        variables.extend(review_controls(request, attempt, &self.merge_commit));
        variables.extend([
            ("KITHARA_PLAN_POLICY".into(), self.plan.policy.clone()),
            (
                "KITHARA_PLAN_REQUEST".into(),
                serde_json::to_string(request)?,
            ),
        ]);
        Ok(variables)
    }
}

fn review_scope(request: &PlanRequest) -> Scope {
    if request.kind == PipelineKind::Branch {
        Scope::Draft
    } else {
        Scope::Full
    }
}

fn review_ref(request: &PlanRequest, generation: &str, attempt: u64) -> String {
    let identity = &request.identity;
    let native = quarantine_ref(
        &identity.head,
        &identity.base,
        attempt,
        review_scope(request),
    );
    native.replacen("gh/", &format!("gh/plan-{generation}/"), 1)
}

fn review_controls(request: &PlanRequest, attempt: u64, commit: &str) -> BTreeMap<String, String> {
    let mut controls = BTreeMap::from([
        (
            "KITHARA_CACHE_TRUST".into(),
            CacheTrust::Quarantine.as_str().into(),
        ),
        ("KITHARA_PLAN_ATTEMPT".into(), attempt.to_string()),
        ("KITHARA_PLAN_COMMIT".into(), commit.to_owned()),
    ]);
    let identity = &request.identity;
    if request.kind == PipelineKind::MergeRequest {
        controls.insert(
            "KITHARA_MERGE_REQUEST_BASE_SHA".into(),
            identity.base.clone(),
        );
    }
    let run = Run {
        scope: review_scope(request),
        pr_tests: request.draft_tests.as_deref(),
        repeat: None,
    };
    pipeline_controls(&identity.head, &identity.base, run, &[], |key, value| {
        controls.insert(key.into(), value.into());
    });
    controls
}

pub(in crate::ci) fn verify_placement_env(
    root: &Path,
    request: &PlanRequest,
    generation: &str,
    reports: Option<&str>,
    vars: &BTreeMap<String, String>,
) -> Result<()> {
    if !vars.contains_key("KITHARA_PLAN_ATTEMPT")
        && !vars.contains_key("KITHARA_PLAN_COMMIT")
        && !vars
            .get("CI_COMMIT_REF_NAME")
            .is_some_and(|name| name.starts_with("quarantine/gh/plan-"))
    {
        return Ok(());
    }
    let (commit, tree) = checkout_identity(root)?;
    check_review_env(request, generation, reports, vars, &commit, &tree)
}

fn check_review_env(
    request: &PlanRequest,
    generation: &str,
    reports: Option<&str>,
    vars: &BTreeMap<String, String>,
    commit: &str,
    tree: &str,
) -> Result<()> {
    let read = |key: &str| vars.get(key).map_or("", String::as_str);
    let attempt = read("KITHARA_PLAN_ATTEMPT").parse::<NonZeroU64>()?.get();
    let identity = &request.identity;
    check_scope(request)?;
    ensure!(
        read("CI_PIPELINE_SOURCE") == "api"
            && read("CI_COMMIT_REF_PROTECTED") == "false"
            && read("CI_COMMIT_REF_NAME") == review_ref(request, generation, attempt)
            && read("CI_COMMIT_SHA") == commit
            && identity
                .expected_trees
                .get(&Purpose::Merge)
                .is_some_and(|expected| expected == tree),
        "GitLab checkout differs from the planned review"
    );
    ensure!(
        read("KITHARA_PLAN_GENERATION") == generation
            && read("KITHARA_PIPELINE_KIND") == request.kind.name()
            && read("KITHARA_REQUIRED_CHECKS") == reports.unwrap_or_default()
            && [
                "KITHARA_PLAN_VERIFIED",
                "KITHARA_ONLY",
                "KITHARA_PLATFORMS",
                "KITHARA_PROVISION"
            ]
            .iter()
            .all(|key| read(key).is_empty()),
        "unexpected review admission controls"
    );
    for (key, value) in review_controls(request, attempt, commit) {
        ensure!(
            read(&key) == value,
            "review control {key} differs from the placement"
        );
    }
    Ok(())
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Execution {
    pub(super) placement: Placement,
    pub(super) deadline: u64,
    pub(super) gitlab_requested: bool,
    pub(super) gitlab_rejection: Option<u16>,
    pub(super) gitlab_child: Option<u64>,
    pub(super) github_requested: bool,
    pub(super) github_rejection: Option<u16>,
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
    pub(super) fn needs_stop(&self, authorized: bool, blocked: bool) -> bool {
        (!authorized || blocked || self.cancellation.is_some()) && !self.stopped()
    }

    pub(super) fn stopped(&self) -> bool {
        self.cancellation == Some(Cancellation::Observed)
            && (!self.github_requested || self.github_cancellation == Some(Cancellation::Observed))
    }

    pub(super) fn new(placement: Placement) -> Result<Self> {
        let deadline = unix_time_secs()?
            .checked_add(placement.queue_seconds.get())
            .context("placement queue deadline overflow")?;
        Ok(Self {
            placement,
            deadline,
            gitlab_requested: false,
            gitlab_rejection: None,
            gitlab_child: None,
            github_requested: false,
            github_rejection: None,
            github_run: None,
            github_cancellation: None,
            queue_blocked: false,
            cancellation: None,
        })
    }
}

fn matches_request(request: &PlanRequest, pull: &PullRequest) -> bool {
    request.identity.head == pull.head_sha
        && pull.head_repository.as_ref() == Some(&request.identity.repository)
        && match pull.scope {
            Scope::Full => {
                request.kind == PipelineKind::MergeRequest && request.draft_tests.is_none()
            }
            Scope::Draft => {
                request.kind == PipelineKind::Branch
                    && pull
                        .tests
                        .as_ref()
                        .is_ok_and(|tests| *tests == request.draft_tests)
            }
        }
}

fn check_scope(request: &PlanRequest) -> Result<()> {
    let identity = &request.identity;
    ensure!(
        identity.policy_revision == identity.base
            && validate_sha(&identity.head)
            && validate_sha(&identity.base)
            && !identity.expected_trees.contains_key(&Purpose::Revision)
            && matches!(
                request.kind,
                PipelineKind::Branch | PipelineKind::MergeRequest
            )
            && !request.full
            && request.only.is_empty()
            && request.narrow.is_none()
            && request.parameters.is_empty(),
        "placement cannot change the pull request scope"
    );
    Ok(())
}

pub(super) fn check_request(
    request: &PlanRequest,
    pull: &PullRequest,
    source_tree: &str,
    merge_tree: &str,
) -> Result<()> {
    check_scope(request)?;
    ensure!(
        matches_request(request, pull),
        "placement does not match the pull request"
    );
    let identity = &request.identity;
    let trees = &identity.expected_trees;
    ensure!(
        trees
            .get(&Purpose::Merge)
            .is_some_and(|tree| tree == merge_tree)
            && trees
                .get(&Purpose::SourceHead)
                .is_none_or(|tree| tree == source_tree),
        "expected trees do not match the source head and judged merge"
    );
    Ok(())
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::ci::lane::plan::tests::ready_placement;

    pub(in crate::ci::bridge) fn fixture() -> Placement {
        Placement {
            plan: ready_placement(),
            pull_number: 1,
            branch: "feature".into(),
            source_tree: "d".repeat(40),
            merge_commit: "e".repeat(40),
            queue_seconds: NonZeroU64::new(30).unwrap(),
        }
    }

    #[test]
    fn gitlab_requires_the_admitted_checkout_and_unmodified_review_controls() {
        let placement = fixture();
        let mut vars = placement.variables(2).unwrap();
        vars.extend([
            ("CI_COMMIT_SHA".into(), placement.merge_commit.clone()),
            ("CI_COMMIT_REF_NAME".into(), placement.reference(2)),
            ("CI_PIPELINE_SOURCE".into(), "api".into()),
            ("CI_COMMIT_REF_PROTECTED".into(), "false".into()),
        ]);
        let plan = &placement.plan;
        let tree = &plan.request.identity.expected_trees[&Purpose::Merge];
        let reports = plan
            .gitlab
            .get("KITHARA_REQUIRED_CHECKS")
            .map(String::as_str);
        let verify = |env: &BTreeMap<String, String>, commit: &str, tree: &str| {
            check_review_env(&plan.request, &plan.generation, reports, env, commit, tree)
        };
        let commit = &placement.merge_commit;
        verify(&vars, commit, tree).unwrap();
        assert!(verify(&vars, &plan.request.identity.head, tree).is_err());
        assert!(verify(&vars, commit, &placement.source_tree).is_err());
        let previous = placement.reference(1);
        for (key, wrong) in [
            ("CI_COMMIT_REF_NAME", previous.as_str()),
            ("CI_COMMIT_REF_PROTECTED", "true"),
            ("CI_PIPELINE_SOURCE", "web"),
            ("KITHARA_PLAN_COMMIT", &plan.request.identity.head),
            ("KITHARA_PLAN_GENERATION", "previous"),
            ("KITHARA_PLAN_ATTEMPT", "0"),
            ("KITHARA_PLAN_ATTEMPT", "3"),
            ("KITHARA_PLAN_VERIFIED", "1"),
            ("KITHARA_QUARANTINE_SHA", &plan.request.identity.base),
            ("KITHARA_QUARANTINE_BASE_SHA", &plan.request.identity.head),
            (
                "KITHARA_MERGE_REQUEST_BASE_SHA",
                &plan.request.identity.head,
            ),
            ("KITHARA_QUARANTINE_DRAFT", "1"),
            ("KITHARA_QUARANTINE_REUSED", "1"),
            ("KITHARA_QUARANTINE_JOBS", "lint"),
            ("KITHARA_CACHE_TRUST", "trusted"),
            ("KITHARA_PIPELINE_KIND", "main"),
            ("KITHARA_REQUIRED_CHECKS", "other"),
            ("KITHARA_ONLY", "linux-lint"),
        ] {
            let mut changed = vars.clone();
            changed.insert(key.to_owned(), wrong.to_owned());
            assert!(verify(&changed, commit, tree).is_err(), "{key}");
        }
    }
}
