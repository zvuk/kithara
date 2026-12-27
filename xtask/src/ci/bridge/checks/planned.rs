use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context, Result};
use kithara_devtools::junit::parse_junit;
use serde_json::Value;
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

use super::{
    github, gitlab,
    projection::{Evidence, GitlabTarget, Snapshot, check, project_source},
};
use crate::{
    ci::{
        bridge::{
            api::{Github, Gitlab},
            model::{CheckStatus, PullRequest, VerificationState},
            placement::Execution,
        },
        lane::{plan::bridge::Assignment, select::Fleet},
    },
    consts,
};

#[cfg(test)]
mod tests;

pub(in crate::ci::bridge) struct Projection {
    pub(in crate::ci::bridge) statuses: Vec<CheckStatus>,
    pub(in crate::ci::bridge) state: VerificationState,
    pub(in crate::ci::bridge) queue_blocked: bool,
}

pub(in crate::ci::bridge) struct Attempt<'a> {
    pub(in crate::ci::bridge) run: &'a Execution,
    pub(in crate::ci::bridge) number: u64,
    pub(in crate::ci::bridge) pipeline: Option<u64>,
    pub(in crate::ci::bridge) now: u64,
    pub(in crate::ci::bridge) state: VerificationState,
}

pub(in crate::ci::bridge) fn project_plan(
    github: &Github,
    gitlab: &Gitlab,
    pull: &PullRequest,
    attempt: &Attempt<'_>,
    latest: &BTreeMap<String, Value>,
    authorized: bool,
) -> Projection {
    let source = github::observe(github, pull);
    let placement = &attempt.run.placement;
    let verification = (|| {
        if let Some(id) = attempt.pipeline {
            if !gitlab.check_placement(placement, attempt.number, id)? {
                let status = check("GitLab / pipeline", "failure", "Invalid plan receipt", None);
                return Ok(Snapshot {
                    statuses: vec![status],
                    complete: false,
                    evidence: None,
                    target_url: None,
                });
            }
            return gitlab::placement(gitlab, id, placement.scope());
        }
        gitlab::observe(gitlab, GitlabTarget::Pending, placement.scope(), None)
    })();
    evaluate(attempt, source, verification, latest, authorized, |rule, job| {
        let runner = match rule.provider {
            Fleet::Gitlab => job["runner"]["id"].as_u64(),
            Fleet::Github => github.job_runner(attempt.run, job)?,
        };
        qualify(rule, job, runner, |id, file| gitlab.report(id, file))
    })
}

fn qualify(
    rule: &Assignment,
    job: &Value,
    runner: Option<u64>,
    read: impl Fn(u64, &str) -> Result<String>,
) -> Result<bool> {
    if runner.is_none_or(|id| !rule.runners.contains(&id)) {
        return Ok(false);
    }
    let name = job["name"].as_str().context("missing job name")?;
    if !name.ends_with("-build") {
        for report in &rule.reports {
            let file = crate::ci::verdict::report_artifact_file(name, report)?;
            let xml = read(job["id"].as_u64().context("missing job ID")?, &file)?;
            if !parse_junit(&xml).is_ok_and(|cases| {
                !cases.is_empty() && cases.iter().all(|case| !case.failing())
            }) {
                return Ok(false);
            }
        }
    }
    Ok(true)
}

pub(in crate::ci::bridge) fn retire_plan(github: &Github, head: &str) -> Result<()> {
    let read = github.latest_statuses(head);
    let empty = BTreeMap::new();
    let latest = read.as_ref().unwrap_or(&empty);
    let contexts = ["kithara/ci", consts::STATUS_CONTEXT, "kithara/github-ci", "GitLab / pipeline"];
    let mut statuses = contexts.map(|name| check(name, "pending", "Placement changed", None)).to_vec();
    retire_missing(&mut statuses, latest);
    github.report_checks(head, &statuses, latest)?;
    read.map(drop)
}

pub(super) fn retire_missing(statuses: &mut Vec<CheckStatus>, latest: &BTreeMap<String, Value>) {
    for name in latest.keys() {
        let lower = name.to_ascii_lowercase();
        if (lower == "kithara/ci" || lower.starts_with("kithara/check/"))
            && !statuses.iter().any(|status| status.context.eq_ignore_ascii_case(name))
        {
            statuses.push(check(name, "pending", "Superseded by current verification", None));
        }
    }
}

fn evaluate(
    attempt: &Attempt<'_>,
    mut source: Result<Snapshot>,
    mut verification: Result<Snapshot>,
    latest: &BTreeMap<String, Value>,
    authorized: bool,
    prove: impl Fn(&Assignment, &Value) -> Result<bool>,
) -> Projection {
    let plan = &attempt.run.placement.plan;
    let source_read = source.is_ok();
    let pipeline_read = verification.is_ok();
    let evidence = |snapshot: &mut Snapshot| snapshot.evidence.take();
    let source_jobs = source.as_mut().ok().and_then(evidence);
    let gitlab_jobs = verification.as_mut().ok().and_then(evidence);
    let mut statuses = project_source("GitHub / ", "kithara/github-ci", source, latest);
    statuses.extend(project_source("GitLab / ", "GitLab / pipeline", verification, latest));
    let expired = attempt.now >= attempt.run.deadline;
    let undispatched_host = plan.github.is_some() && !attempt.run.github_requested
        && attempt.run.github_rejection.is_none();
    let mut queue_blocked = attempt.run.queue_blocked
        || (expired && !attempt.run.gitlab_requested)
        || (expired && attempt.pipeline.is_some() && undispatched_host);
    let github = EvidenceSet::github(attempt, source_jobs.as_ref(), &mut queue_blocked);
    let gitlab = EvidenceSet::gitlab(attempt, gitlab_jobs.as_ref(), &mut queue_blocked);
    let assigned = plan.checks.values().any(|check| check.provider == Fleet::Github);
    let source = statuses.iter_mut().find(|status| status.context == "kithara/github-ci");
    if let Some(summary) = source {
        if plan.github.is_none() && !assigned {
            *summary = check("kithara/github-ci", "pending", "GitHub execution not assigned", None);
        } else if !github.bound && summary.state != "error" {
            let state = if expired { "error" } else { "pending" };
            *summary = check("kithara/github-ci", state, "Awaiting current hosted control", None);
        } else {
            constrain(summary, &github.control);
            if !assigned {
                summary.description = format!(
                    "GitHub execution not assigned, hosted control {}",
                    summary.state
                );
            }
        }
    }
    let mut verification = statuses
        .iter()
        .find(|status| status.context == "GitLab / pipeline")
        .cloned()
        .unwrap_or_else(|| check("GitLab / pipeline", "error", "Missing GitLab summary", None));
    verification.context = consts::STATUS_CONTEXT.into();
    constrain(&mut verification, &gitlab.control);
    let mut logical = Vec::new();
    for (id, assignment) in &plan.checks {
        let (provider, readable) = match assignment.provider {
            Fleet::Github => (&github, source_read),
            Fleet::Gitlab => (&gitlab, pipeline_read),
        };
        let mut status = if readable {
            provider.evaluate(assignment, &mut queue_blocked, &prove)
        } else {
            check("", "error", "Provider evidence unreadable", None)
        };
        if !authorized || attempt.run.cancellation.is_some() {
            status = check("", "error", "Placement authorization unavailable", None);
        }
        status.context = format!("kithara/check/{id}");
        status.description = format!(
            "{:?} {} {} {}: {}",
            assignment.provider,
            assignment.acceptance,
            attempt.identity(),
            assignment.digest.chars().take(10).collect::<String>(),
            status.description,
        );
        if assignment.provider == Fleet::Gitlab {
            constrain(&mut verification, &status);
        } else if let Some(summary) = statuses.iter_mut().find(|s| s.context == "kithara/github-ci")
        {
            constrain(summary, &status);
        }
        logical.push(status);
    }
    if let Some(Evidence::Github { run, .. }) = &source_jobs
        && attempt.run.github_run.is_some_and(|id| run["id"].as_u64() > Some(id))
        && run["status"] != "completed"
        && let Some(summary) = statuses.iter_mut().find(|s| s.context == "kithara/github-ci")
    {
        *summary = check("kithara/github-ci", "pending", "Hosted run active", run["html_url"].as_str());
    }
    if !authorized || attempt.run.cancellation.is_some() {
        for status in &mut statuses {
            if matches!(status.context.as_str(), "kithara/github-ci" | "GitLab / pipeline") {
                status.state = "error";
                status.description = "No unique current placement for this head".into();
            }
        }
        verification = check(consts::STATUS_CONTEXT, "error", "Placement unavailable", None);
    }
    let mut aggregate = verification.clone();
    if plan.github.is_some() || assigned {
        if let Some(summary) = statuses.iter().find(|s| s.context == "kithara/github-ci") {
            constrain(&mut aggregate, summary);
        } else {
            aggregate = check("", "error", "Missing GitHub control", None);
        }
    }
    if logical.is_empty() {
        aggregate = check("", "error", "Empty verification plan", None);
    }
    if queue_blocked {
        aggregate.state = "error";
        aggregate.description = "Infrastructure blocked by the placement queue budget".into();
    } else if let Some(code) = attempt.run.github_rejection {
        aggregate = check("", "failure", format!("GitHub refused dispatch (HTTP {code})"), None);
    } else if aggregate.state == "success" && attempt.state == VerificationState::Rejected {
        aggregate.state = "failure";
        aggregate.description = "Attempt rejected, explicit retry required".into();
    } else if aggregate.state == "success" {
        aggregate.description = format!("{} required checks accepted", logical.len());
    }
    aggregate.context = "kithara/ci".into();
    aggregate.description = format!("{} {}", attempt.identity(), aggregate.description);
    verification.description = format!("{} {}", attempt.identity(), verification.description);
    let state = match aggregate.state {
        "success" => VerificationState::Verified,
        "failure" => VerificationState::Rejected,
        _ if queue_blocked => VerificationState::Rejected,
        _ => VerificationState::Testing,
    };
    statuses.extend(logical);
    statuses.push(verification);
    let index = statuses.len();
    statuses.push(aggregate);
    retire_missing(&mut statuses, latest);
    if state == VerificationState::Verified {
        statuses[index..].rotate_left(1);
    } else {
        statuses[..=index].rotate_right(1);
    }
    Projection { statuses, state, queue_blocked }
}

impl Attempt<'_> {
    fn identity(&self) -> String {
        let plan = &self.run.placement.plan;
        format!("{:.12}#{} base {:.12}", plan.generation, self.number, plan.request.identity.base)
    }
}

fn constrain(summary: &mut CheckStatus, status: &CheckStatus) {
    let rank = |state: &str| match state {
        "success" => 0,
        "pending" => 1,
        "error" => 2,
        _ => 3,
    };
    if rank(status.state) > rank(summary.state) {
        summary.state = status.state;
        summary.description.clone_from(&status.description);
        if status.target_url.is_some() {
            summary.target_url.clone_from(&status.target_url);
        }
    }
}

struct EvidenceSet<'a> {
    attempt: &'a Attempt<'a>,
    bound: bool,
    complete: bool,
    jobs: &'a [Value],
    control: CheckStatus,
}

impl<'a> EvidenceSet<'a> {
    fn github(
        attempt: &'a Attempt<'a>,
        evidence: Option<&'a Evidence>,
        blocked: &mut bool,
    ) -> Self {
        let Some(Evidence::Github { run, jobs }) = evidence else {
            return Self::missing(attempt);
        };
        let (Some(recorded), Some(latest)) = (attempt.run.github_run, run["id"].as_u64()) else {
            return Self::missing(attempt);
        };
        if latest < recorded || (latest > recorded && run["status"] != "completed") {
            return Self::missing(attempt);
        }
        if latest > recorded {
            let mut set = Self::bound(attempt, &[], true);
            set.control = check("", "failure", "Recorded hosted run superseded", None);
            return set;
        }
        let mut set = Self::bound(attempt, jobs, run["status"] == "completed");
        if run["event"] != "workflow_dispatch" || run["run_attempt"] != 1 || !distinct(jobs.iter())
        {
            set.control = check("", "failure", "Invalid hosted attempt", None);
            return set;
        }
        for name in ["CI authorization", "CI required"] {
            let budget = (name == "CI authorization").then_some(&mut *blocked);
            let status = single_job(jobs, name, Fleet::Github, attempt, set.complete, budget);
            constrain(&mut set.control, &status);
        }
        set
    }

    fn gitlab(
        attempt: &'a Attempt<'a>,
        evidence: Option<&'a Evidence>,
        blocked: &mut bool,
    ) -> Self {
        let Some(Evidence::Gitlab { parent, controls, child, jobs }) = evidence else {
            return Self::missing(attempt);
        };
        let placement = &attempt.run.placement;
        let reference = placement.reference(attempt.number);
        if attempt.pipeline.is_none()
            || parent["id"].as_u64() != attempt.pipeline
            || parent["sha"] != placement.merge_commit
            || parent["ref"] != reference
            || controls.iter().any(|job| job["pipeline"]["id"] != parent["id"])
        {
            return Self::missing(attempt);
        }
        let control = if distinct(controls.iter().chain(jobs)) {
            let done = parent["status"] == "success";
            single_job(controls, "verify:plan", Fleet::Gitlab, attempt, done, Some(blocked))
        } else {
            check("", "failure", "Ambiguous GitLab attempt", None)
        };
        let Some(child) = child else {
            let mut missing = Self::missing(attempt);
            constrain(&mut missing.control, &control);
            return missing;
        };
        if child["sha"] != placement.merge_commit
            || child["ref"] != reference
            || child["source"] != "parent_pipeline"
            || child["id"].as_u64().is_none()
            || jobs.iter().any(|job| job["pipeline"]["id"] != child["id"])
        {
            return Self::missing(attempt);
        }
        let mut set = Self::bound(attempt, jobs, child["status"] == "success");
        set.control = control;
        set
    }

    fn missing(attempt: &'a Attempt<'a>) -> Self {
        Self {
            bound: false,
            control: check("", "pending", "Waiting for current native execution", None),
            ..Self::bound(attempt, &[], false)
        }
    }

    fn bound(attempt: &'a Attempt<'a>, jobs: &'a [Value], complete: bool) -> Self {
        let control = check("", "success", "Control passed", None);
        Self { attempt, bound: true, complete, jobs, control }
    }

    fn evaluate(
        &self,
        assignment: &Assignment,
        blocked: &mut bool,
        prove: impl Fn(&Assignment, &Value) -> Result<bool>,
    ) -> CheckStatus {
        if assignment.acceptance != "native-exit" || assignment.jobs.is_empty() {
            return check("", "failure", "No matching acceptance evidence", None);
        }
        let mut result = check("", "success", "Executed successfully", None);
        for name in &assignment.jobs {
            let mut job = single_job(
                self.jobs, name, assignment.provider, self.attempt, self.complete, Some(blocked),
            );
            if job.state == "success"
                && let Some(native) = self.jobs.iter().find(|job| job["name"] == *name)
            {
                let url = job.target_url.as_deref();
                job = match prove(assignment, native) {
                    Ok(true) => job,
                    Ok(false) => check("", "failure", "Invalid native proof", url),
                    Err(error) => {
                        tracing::warn!(%error, name, "native proof unreadable");
                        check("", "error", "Unreadable native proof", url)
                    }
                };
            }
            if result.target_url.is_none() || result.state == "success" {
                result.target_url.clone_from(&job.target_url);
            }
            constrain(&mut result, &job);
        }
        if !assignment.reports.is_empty() {
            if assignment.provider != Fleet::Gitlab {
                return check("", "failure", "Missing provider report binding", None);
            }
            let verdict =
                single_job(self.jobs, "verdict", Fleet::Gitlab, self.attempt, self.complete, None);
            constrain(&mut result, &verdict);
            if result.state == "success" && !self.current_reports(assignment) {
                return check("", "failure", "Report verdict predates producer results", None);
            }
        }
        constrain(&mut result, &self.control);
        result
    }

    fn current_reports(&self, assignment: &Assignment) -> bool {
        let Some(started) = self.jobs.iter()
            .find(|job| job["name"] == "verdict")
            .and_then(|job| timestamp(&job["started_at"]))
        else {
            return false;
        };
        self.jobs.iter()
            .filter(|job| job["name"].as_str().is_some_and(|name| assignment.jobs.contains(name)))
            .all(|job| timestamp(&job["finished_at"]).is_some_and(|end| end <= started))
    }
}

fn distinct<'a>(mut jobs: impl Iterator<Item = &'a Value>) -> bool {
    let mut ids = BTreeSet::new();
    jobs.all(|job| job["id"].as_u64().is_some_and(|id| id > 0 && ids.insert(id)))
}

fn timestamp(value: &Value) -> Option<OffsetDateTime> {
    OffsetDateTime::parse(value.as_str()?, &Rfc3339).ok()
}

fn single_job(
    jobs: &[Value],
    name: &str,
    provider: Fleet,
    attempt: &Attempt<'_>,
    complete: bool,
    blocked: Option<&mut bool>,
) -> CheckStatus {
    let mut matches = jobs.iter().filter(|job| job["name"] == name);
    let Some(job) = matches.next() else {
        if complete {
            return check("", "failure", format!("Missing {name}"), None);
        }
        let state = if attempt.now >= attempt.run.deadline { "error" } else { "pending" };
        return check("", state, format!("Waiting for {name}"), None);
    };
    if matches.next().is_some() || job["id"].as_u64().is_none_or(|id| id == 0) {
        return check("", "failure", format!("Ambiguous job {name}"), None);
    }
    let status = job["status"].as_str().unwrap_or_default();
    let (outcome, link) = match provider {
        Fleet::Github => {
            if job["app"]["id"] != 15368
                || job["head_sha"] != attempt.run.placement.plan.request.identity.head
            {
                return check("", "failure", "Unexpected GitHub job identity", None);
            }
            let outcome = if status == "completed" {
                job["conclusion"].as_str().unwrap_or_default()
            } else if status == "success" {
                return check("", "failure", "Expected completed GitHub job", None);
            } else {
                status
            };
            (outcome, "html_url")
        }
        Fleet::Gitlab => {
            if job["commit"]["id"] != attempt.run.placement.merge_commit {
                return check("", "failure", "Unexpected GitLab job commit", None);
            }
            (status, "web_url")
        }
    };
    let Some(url) = job[link].as_str().filter(|value| value.starts_with("https://")) else {
        return check("", "failure", "Missing native job link", None);
    };
    let started = timestamp(&job["started_at"])
        .and_then(|date| u64::try_from(date.unix_timestamp()).ok());
    let state = match outcome {
        "success" if started.is_some() => "success",
        "queued" | "waiting" | "pending" | "created" | "preparing" | "running"
        | "in_progress" | "waiting_for_resource" | "scheduled" | "requested" => "pending",
        _ => "failure",
    };
    if let Some(blocked) = blocked
        && state != "failure"
        && started.map_or_else(
            || !matches!(outcome, "running" | "in_progress") && attempt.now >= attempt.run.deadline,
            |start| start >= attempt.run.deadline,
        )
    {
        *blocked = true;
        return check("", "error", format!("Queue budget exceeded for {name}"), Some(url));
    }
    check("", state, format!("{name} {outcome}"), Some(url))
}
