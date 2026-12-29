use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context, Result};
use kithara_devtools::{common::timestamp::unix_time_secs, junit::parse_junit};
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
            ledger::Ledger,
            model::{CheckStatus, PullRequest, VerificationState, pipeline_finished},
            placement::{Execution, Placement},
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

impl Projection {
    pub(in crate::ci::bridge) fn withdraw_success(&mut self) {
        for status in &mut self.statuses {
            if status.context.starts_with("kithara/") && status.state == "success" {
                status.state = "pending";
                status.description = "Target base advanced, explicit placement required".into();
            }
        }
        if self.state == VerificationState::Verified {
            self.state = VerificationState::Testing;
        }
        order_statuses(&mut self.statuses, self.state);
    }
}

#[derive(Clone, Copy)]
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
    ledger: &Ledger,
) -> Result<Projection> {
    let source = github::observe(github, pull);
    let placement = &attempt.run.placement;
    let verification = (|| {
        if let Some(id) = attempt.pipeline {
            if !gitlab.check_placement(placement, attempt.number, id)? {
                let status = check("GitLab / pipeline", "failure", "Invalid plan receipt", None);
                let statuses = vec![status];
                return Ok(Snapshot {
                    statuses,
                    complete: false,
                    evidence: None,
                    target_url: None,
                });
            }
            return gitlab::placement(gitlab, id, placement.scope(), |child| {
                ledger.record_pipeline(&placement.reference(attempt.number), id, Some(child), false)
            });
        }
        gitlab::observe(gitlab, GitlabTarget::Pending, placement.scope(), None)
    })();
    let current = Attempt {
        now: unix_time_secs()?,
        ..*attempt
    };
    Ok(evaluate(
        &current,
        source,
        verification,
        latest,
        authorized,
        |rule, job| {
            let runner = match rule.provider {
                Fleet::Gitlab => job["runner"]["id"].as_u64(),
                Fleet::Github => github.job_runner(attempt.run, job)?,
            };
            qualify(rule, job, runner, |id, file| gitlab.report(id, file))
        },
    ))
}

fn qualify<F>(rule: &Assignment, job: &Value, runner: Option<u64>, read: F) -> Result<bool>
where
    F: Fn(u64, &str) -> Result<String>,
{
    if runner.is_none_or(|id| !rule.runners.contains(&id)) {
        return Ok(false);
    }
    let name = job["name"].as_str().context("missing job name")?;
    if !name.ends_with("-build") {
        for report in &rule.reports {
            let file = crate::ci::verdict::report_artifact_file(name, report)?;
            let xml = read(job["id"].as_u64().context("missing job ID")?, &file)?;
            if !parse_junit(&xml)
                .is_ok_and(|cases| !cases.is_empty() && cases.iter().all(|case| !case.failing()))
            {
                return Ok(false);
            }
        }
    }
    Ok(true)
}

pub(in crate::ci::bridge) fn retire_plan(
    github: &Github,
    placement: &Placement,
    preserve_default: bool,
) -> Result<()> {
    let head = &placement.plan.request.identity.head;
    let read = github.latest_statuses(head);
    let empty = BTreeMap::new();
    let latest = read.as_ref().unwrap_or(&empty);
    let statuses = retirement_statuses(placement, latest, preserve_default);
    github.report_checks(head, &statuses, latest)?;
    read.map(drop)
}

fn retirement_statuses(
    placement: &Placement,
    latest: &BTreeMap<String, Value>,
    preserve_default: bool,
) -> Vec<CheckStatus> {
    let mut statuses = vec![check("kithara/ci", "pending", "Placement changed", None)];
    statuses.extend(placement.plan.checks.keys().map(|id| {
        check(
            format!("kithara/check/{id}"),
            "pending",
            "Placement changed",
            None,
        )
    }));
    retire_missing(&mut statuses, latest);
    let contexts = [
        consts::STATUS_CONTEXT,
        "kithara/github-ci",
        "GitLab / pipeline",
    ];
    statuses.extend(
        contexts
            .map(|name| check(name, "pending", "Placement changed", None))
            .to_vec(),
    );
    if preserve_default {
        statuses.retain(|status| {
            (status.context == "kithara/ci" || status.context.starts_with("kithara/check/"))
                && latest
                    .iter()
                    .find(|(name, _)| name.eq_ignore_ascii_case(&status.context))
                    .is_none_or(|(_, prior)| {
                        !matches!(prior["state"].as_str(), Some("failure" | "error"))
                    })
        });
    }
    statuses
}

pub(super) fn retire_missing(statuses: &mut Vec<CheckStatus>, latest: &BTreeMap<String, Value>) {
    for name in latest
        .keys()
        .filter(|name| name.eq_ignore_ascii_case("kithara/ci"))
        .chain(
            latest
                .keys()
                .filter(|name| name.to_ascii_lowercase().starts_with("kithara/check/")),
        )
    {
        if !statuses
            .iter()
            .any(|status| status.context.eq_ignore_ascii_case(name))
        {
            statuses.push(check(
                name,
                "pending",
                "Superseded by current verification",
                None,
            ));
        }
    }
}

fn evaluate<F>(
    attempt: &Attempt<'_>,
    mut source: Result<Snapshot>,
    mut verification: Result<Snapshot>,
    latest: &BTreeMap<String, Value>,
    authorized: bool,
    prove: F,
) -> Projection
where
    F: Fn(&Assignment, &Value) -> Result<bool>,
{
    let plan = &attempt.run.placement.plan;
    let source_read = source.is_ok();
    let pipeline_read = verification.is_ok();
    let evidence = |snapshot: &mut Snapshot| snapshot.evidence.take();
    let source_jobs = source.as_mut().ok().and_then(evidence);
    let gitlab_jobs = verification.as_mut().ok().and_then(evidence);
    let mut statuses = project_source("GitHub / ", "kithara/github-ci", source, latest);
    statuses.extend(project_source(
        "GitLab / ",
        "GitLab / pipeline",
        verification,
        latest,
    ));
    let expired = attempt.now >= attempt.run.deadline;
    let undispatched_host = plan.github.is_some()
        && !attempt.run.github_requested
        && attempt.run.github_rejection.is_none();
    let mut queue_blocked = attempt.run.queue_blocked
        || (expired && !attempt.run.gitlab_requested && attempt.run.gitlab_rejection.is_none())
        || (expired && attempt.pipeline.is_some() && undispatched_host);
    let github = EvidenceSet::github(attempt, source_jobs.as_ref(), &mut queue_blocked);
    let gitlab = EvidenceSet::gitlab(attempt, gitlab_jobs.as_ref(), &mut queue_blocked);
    let assigned = plan
        .checks
        .values()
        .any(|check| check.provider == Fleet::Github);
    if let Some(summary) = statuses
        .iter_mut()
        .find(|status| status.context == "kithara/github-ci")
    {
        github.hosted_summary(summary, assigned);
    }
    if gitlab.binding == Binding::Rejected
        && let Some(summary) = statuses
            .iter_mut()
            .find(|status| status.context == "GitLab / pipeline")
    {
        constrain(summary, &gitlab.control);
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
        let mut status = if readable || provider.binding == Binding::Rejected {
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
        } else if let Some(summary) = statuses
            .iter_mut()
            .find(|s| s.context == "kithara/github-ci")
        {
            constrain(summary, &status);
        }
        logical.push(status);
    }
    if !authorized || attempt.run.cancellation.is_some() {
        for status in &mut statuses {
            if matches!(
                status.context.as_str(),
                "kithara/github-ci" | "GitLab / pipeline"
            ) {
                status.state = "error";
                status.description = "No unique current placement for this head".into();
            }
        }
        verification = check(
            consts::STATUS_CONTEXT,
            "error",
            "Placement unavailable",
            None,
        );
    }
    complete_projection(
        attempt,
        statuses,
        verification,
        logical,
        latest,
        queue_blocked,
    )
}

fn complete_projection(
    attempt: &Attempt<'_>,
    mut statuses: Vec<CheckStatus>,
    mut verification: CheckStatus,
    logical: Vec<CheckStatus>,
    latest: &BTreeMap<String, Value>,
    queue_blocked: bool,
) -> Projection {
    let plan = &attempt.run.placement.plan;
    let assigned = plan
        .checks
        .values()
        .any(|check| check.provider == Fleet::Github);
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
    statuses.push(aggregate);
    retire_missing(&mut statuses, latest);
    order_statuses(&mut statuses, state);
    Projection {
        statuses,
        state,
        queue_blocked,
    }
}

fn order_statuses(statuses: &mut [CheckStatus], state: VerificationState) {
    statuses.sort_by_key(|status| {
        if state == VerificationState::Verified {
            usize::from(status.context == "kithara/ci")
        } else if status.context == "kithara/ci" {
            0
        } else if status.context.starts_with("kithara/") {
            1
        } else {
            2
        }
    });
}

impl Attempt<'_> {
    fn identity(&self) -> String {
        let plan = &self.run.placement.plan;
        format!(
            "{:.12}#{} base {:.12}",
            plan.generation, self.number, plan.request.identity.base
        )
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

#[derive(Clone, Copy, Eq, PartialEq)]
enum Binding {
    Missing,
    Changing,
    Rejected,
    Current,
}

struct EvidenceSet<'a> {
    attempt: &'a Attempt<'a>,
    binding: Binding,
    complete: bool,
    jobs: &'a [Value],
    control: CheckStatus,
}

impl<'a> EvidenceSet<'a> {
    fn hosted_summary(&self, summary: &mut CheckStatus, assigned: bool) {
        if self.attempt.run.placement.plan.github.is_none() && !assigned {
            *summary = check(
                "kithara/github-ci",
                "pending",
                "GitHub execution not assigned",
                None,
            );
        } else if self.binding == Binding::Changing {
            summary.state = "pending";
            summary.description.clone_from(&self.control.description);
        } else if self.binding == Binding::Missing && summary.state != "error" {
            summary.state = if self.attempt.now >= self.attempt.run.deadline {
                "error"
            } else {
                "pending"
            };
            summary.description = "Awaiting current hosted control".into();
        } else if !assigned && matches!(self.binding, Binding::Current | Binding::Rejected) {
            summary.state = if self.binding == Binding::Current && !self.complete {
                "pending"
            } else {
                self.control.state
            };
            summary.description = format!(
                "GitHub execution not assigned, hosted control {} ({})",
                summary.state, self.control.description
            );
            if self.control.target_url.is_some() {
                summary.target_url.clone_from(&self.control.target_url);
            }
        } else {
            constrain(summary, &self.control);
        }
    }

    fn github(
        attempt: &'a Attempt<'a>,
        evidence: Option<&'a Evidence>,
        blocked: &mut bool,
    ) -> Self {
        if let Some(code) = attempt.run.github_rejection {
            return Self::refused(attempt, "GitHub", code);
        }
        let (run, jobs) = match evidence {
            Some(Evidence::Changing) => return Self::changing(attempt, None),
            Some(Evidence::Github { run, jobs }) => (run, jobs),
            _ => return Self::missing(attempt),
        };
        let (Some(recorded), Some(latest)) = (attempt.run.github_run, run["id"].as_u64()) else {
            return Self::missing(attempt);
        };
        if latest < recorded {
            return Self::missing(attempt);
        }
        if (latest > recorded || run["run_attempt"].as_u64().is_some_and(|number| number > 1))
            && run["status"] != "completed"
        {
            return Self::changing(attempt, run["html_url"].as_str());
        }
        if latest > recorded {
            return Self::rejected(
                attempt,
                check("", "failure", "Recorded hosted run superseded", None),
            );
        }
        if run["event"] != "workflow_dispatch" || run["run_attempt"] != 1 || !distinct(jobs.iter())
        {
            return Self::rejected(
                attempt,
                check("", "failure", "Invalid hosted attempt", None),
            );
        }
        let complete = run["status"] == "completed";
        if complete && run["conclusion"] != "success" {
            return Self::rejected(
                attempt,
                check(
                    "",
                    "failure",
                    "Hosted run did not succeed",
                    run["html_url"].as_str(),
                ),
            );
        }
        let mut set = Self::bound(attempt, jobs, complete);
        for name in ["CI authorization", "CI required"] {
            let budget = (name == "CI authorization").then_some(&mut *blocked);
            let status = single_job(jobs, name, Fleet::Github, attempt, set.complete, budget);
            constrain(&mut set.control, &status);
        }
        if set.control.state == "failure" {
            return Self::rejected(attempt, set.control);
        }
        set
    }

    fn gitlab(
        attempt: &'a Attempt<'a>,
        evidence: Option<&'a Evidence>,
        blocked: &mut bool,
    ) -> Self {
        if let Some(code) = attempt.run.gitlab_rejection {
            return Self::refused(attempt, "GitLab", code);
        }
        if let Some(Evidence::Changing) = evidence {
            return Self::changing(attempt, None);
        }
        let Some(Evidence::Gitlab {
            parent,
            controls,
            child,
            jobs,
        }) = evidence
        else {
            return Self::missing(attempt);
        };
        let placement = &attempt.run.placement;
        let reference = placement.reference(attempt.number);
        if attempt.pipeline.is_none()
            || parent["id"].as_u64() != attempt.pipeline
            || parent["sha"] != placement.merge_commit
            || parent["ref"] != reference
            || controls
                .iter()
                .any(|job| job["pipeline"]["id"] != parent["id"])
        {
            return Self::missing(attempt);
        }
        if !distinct(controls.iter().chain(jobs)) {
            return Self::rejected(
                attempt,
                check("", "failure", "Ambiguous GitLab attempt", None),
            );
        }
        let control = single_job(
            controls,
            "verify:plan",
            Fleet::Gitlab,
            attempt,
            pipeline_finished(parent["status"].as_str().unwrap_or_default()),
            Some(blocked),
        );
        if control.state == "failure" {
            return Self::rejected(attempt, control);
        }
        let Some(child) = child else {
            let mut waiting = Self::bound(
                attempt,
                &[],
                pipeline_finished(parent["status"].as_str().unwrap_or_default()),
            );
            waiting.control = control;
            return waiting;
        };
        if child["sha"] != placement.merge_commit
            || child["ref"] != reference
            || child["source"] != "parent_pipeline"
            || child["id"].as_u64().is_none()
            || jobs.iter().any(|job| job["pipeline"]["id"] != child["id"])
        {
            return Self::missing(attempt);
        }
        let mut set = Self::bound(
            attempt,
            jobs,
            pipeline_finished(child["status"].as_str().unwrap_or_default()),
        );
        set.control = control;
        set
    }

    fn refused(attempt: &'a Attempt<'a>, provider: &str, code: u16) -> Self {
        Self::rejected(
            attempt,
            check(
                "",
                "failure",
                format!("{provider} refused dispatch (HTTP {code})"),
                None,
            ),
        )
    }

    fn rejected(attempt: &'a Attempt<'a>, control: CheckStatus) -> Self {
        Self {
            binding: Binding::Rejected,
            control,
            ..Self::bound(attempt, &[], true)
        }
    }

    fn changing(attempt: &'a Attempt<'a>, url: Option<&str>) -> Self {
        Self {
            binding: Binding::Changing,
            control: check("", "pending", "Waiting for current native run", url),
            ..Self::bound(attempt, &[], false)
        }
    }

    fn missing(attempt: &'a Attempt<'a>) -> Self {
        Self {
            binding: Binding::Missing,
            control: check("", "pending", "Waiting for current native execution", None),
            ..Self::bound(attempt, &[], false)
        }
    }

    fn bound(attempt: &'a Attempt<'a>, jobs: &'a [Value], complete: bool) -> Self {
        let control = check("", "success", "Control passed", None);
        Self {
            attempt,
            binding: Binding::Current,
            complete,
            jobs,
            control,
        }
    }

    fn evaluate<F>(&self, assignment: &Assignment, blocked: &mut bool, prove: &F) -> CheckStatus
    where
        F: Fn(&Assignment, &Value) -> Result<bool>,
    {
        if assignment.acceptance != "native-exit" || assignment.jobs.is_empty() {
            return check("", "failure", "No matching acceptance evidence", None);
        }
        if matches!(self.binding, Binding::Changing | Binding::Rejected) {
            return self.control.clone();
        }
        if self.binding == Binding::Missing {
            return check(
                "",
                if self.attempt.now >= self.attempt.run.deadline {
                    "error"
                } else {
                    "pending"
                },
                "Waiting for current native execution",
                self.control.target_url.as_deref(),
            );
        }
        let mut result = check("", "success", "Executed successfully", None);
        for name in &assignment.jobs {
            let mut job = single_job(
                self.jobs,
                name,
                assignment.provider,
                self.attempt,
                self.complete,
                Some(blocked),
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
            let verdict = single_job(
                self.jobs,
                "verdict",
                Fleet::Gitlab,
                self.attempt,
                self.complete,
                None,
            );
            constrain(&mut result, &verdict);
            if result.state == "success" && !self.current_reports(assignment) {
                return check(
                    "",
                    "failure",
                    "Report verdict predates producer results",
                    None,
                );
            }
        }
        constrain(&mut result, &self.control);
        result
    }

    fn current_reports(&self, assignment: &Assignment) -> bool {
        let Some(started) = self
            .jobs
            .iter()
            .find(|job| job["name"] == "verdict")
            .and_then(|job| timestamp(&job["started_at"]))
        else {
            return false;
        };
        self.jobs
            .iter()
            .filter(|job| {
                job["name"]
                    .as_str()
                    .is_some_and(|name| assignment.jobs.contains(name))
            })
            .all(|job| timestamp(&job["finished_at"]).is_some_and(|end| end <= started))
    }
}

fn distinct<'a, I>(mut jobs: I) -> bool
where
    I: Iterator<Item = &'a Value>,
{
    let mut ids = BTreeSet::new();
    jobs.all(|job| {
        job["id"]
            .as_u64()
            .is_some_and(|id| id > 0 && ids.insert(id))
    })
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
        let state = if attempt.now >= attempt.run.deadline {
            if let Some(blocked) = blocked {
                *blocked = true;
            }
            "error"
        } else {
            "pending"
        };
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
    let Some(url) = job[link]
        .as_str()
        .filter(|value| value.starts_with("https://"))
    else {
        return check("", "failure", "Missing native job link", None);
    };
    let started =
        timestamp(&job["started_at"]).and_then(|date| u64::try_from(date.unix_timestamp()).ok());
    let state = match outcome {
        "success" if started.is_some() => "success",
        "queued"
        | "waiting"
        | "pending"
        | "created"
        | "preparing"
        | "running"
        | "in_progress"
        | "waiting_for_resource"
        | "scheduled"
        | "requested" => "pending",
        _ => "failure",
    };
    let waiting = matches!(
        outcome,
        "queued"
            | "waiting"
            | "pending"
            | "created"
            | "preparing"
            | "waiting_for_resource"
            | "scheduled"
            | "requested"
    );
    if let Some(blocked) = blocked
        && state != "failure"
        && if waiting {
            attempt.now >= attempt.run.deadline
        } else {
            started.map_or_else(
                || {
                    !matches!(outcome, "running" | "in_progress")
                        && attempt.now >= attempt.run.deadline
                },
                |start| start >= attempt.run.deadline,
            )
        }
    {
        *blocked = true;
        return check(
            "",
            "error",
            format!("Queue budget exceeded for {name}"),
            Some(url),
        );
    }
    check("", state, format!("{name} {outcome}"), Some(url))
}
