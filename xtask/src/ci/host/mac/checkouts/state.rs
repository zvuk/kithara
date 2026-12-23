use std::{
    collections::BTreeMap,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use serde::Deserialize;
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

use crate::consts;

#[derive(Deserialize)]
pub(super) struct TokenBody {
    pub(super) active: bool,
    pub(super) revoked: bool,
    pub(super) scopes: Vec<String>,
}

#[derive(Deserialize)]
pub(super) struct ProjectBody {
    pub(super) id: u64,
    pub(super) path_with_namespace: String,
}

#[derive(Clone, Deserialize)]
pub(super) struct PipelineBody {
    pub(super) id: u64,
    pub(super) project_id: u64,
    pub(super) sha: String,
    pub(super) status: String,
    #[serde(default)]
    pub(super) created_at: Option<String>,
    #[serde(default)]
    pub(super) updated_at: Option<String>,
    #[serde(default)]
    pub(super) started_at: Option<String>,
    #[serde(default)]
    pub(super) finished_at: Option<String>,
}

#[derive(Clone, Deserialize)]
pub(super) struct JobBody {
    pub(super) id: u64,
    pub(super) name: String,
    pub(super) status: String,
    #[serde(default)]
    pub(super) allow_failure: bool,
    #[serde(default)]
    pub(super) created_at: Option<String>,
    #[serde(default)]
    pub(super) started_at: Option<String>,
    #[serde(default)]
    pub(super) finished_at: Option<String>,
    pub(super) pipeline: ScopeBody,
}

#[derive(Clone, Deserialize)]
pub(super) struct BridgeBody {
    pub(super) id: u64,
    pub(super) name: String,
    pub(super) status: String,
    #[serde(default)]
    pub(super) allow_failure: bool,
    #[serde(default)]
    pub(super) created_at: Option<String>,
    #[serde(default)]
    pub(super) started_at: Option<String>,
    #[serde(default)]
    pub(super) finished_at: Option<String>,
    #[serde(default)]
    pub(super) updated_at: Option<String>,
    pub(super) pipeline: ScopeBody,
    #[serde(default)]
    pub(super) downstream_pipeline: Option<DownstreamBody>,
}

#[derive(Clone, Deserialize)]
pub(super) struct ScopeBody {
    pub(super) id: u64,
    pub(super) project_id: u64,
    pub(super) sha: String,
    #[serde(default)]
    pub(super) status: Option<String>,
}

#[derive(Clone, Deserialize)]
pub(super) struct DownstreamBody {
    #[serde(default)]
    pub(super) status: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Attempt {
    pub(super) name: String,
    pub(super) status: String,
    pub(super) allow_failure: bool,
    pub(super) downstream: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Qualified {
    pub(super) project_id: u64,
    pub(super) pipeline_id: u64,
    pub(super) sha: String,
    pub(super) status: String,
    pub(super) jobs: BTreeMap<u64, Attempt>,
    pub(super) bridges: BTreeMap<u64, Attempt>,
    pub(super) latest: SystemTime,
    pub(super) retention: Duration,
}

pub(super) fn qualify(
    project_id: u64,
    pipeline_id: u64,
    pipeline: PipelineBody,
    jobs: Vec<JobBody>,
    bridges: Vec<BridgeBody>,
    now: SystemTime,
    retention: Duration,
) -> Result<Qualified, &'static str> {
    if pipeline.id != pipeline_id || pipeline.project_id != project_id || !valid_sha(&pipeline.sha)
    {
        return Err("scope");
    }
    status_reason(&pipeline.status)?;
    if pipeline.updated_at.as_deref().is_none_or(str::is_empty)
        || pipeline.finished_at.as_deref().is_none_or(str::is_empty)
    {
        return Err("timestamp");
    }
    let mut clock = Clock::default();
    clock.observe(pipeline.created_at.as_deref(), false)?;
    clock.observe(pipeline.updated_at.as_deref(), true)?;
    clock.observe(pipeline.started_at.as_deref(), false)?;
    clock.observe(pipeline.finished_at.as_deref(), true)?;
    let mut jobs_by_id = BTreeMap::new();
    for job in jobs {
        if job.id == 0 || job.created_at.as_deref().is_none_or(str::is_empty) {
            return Err("schema");
        }
        if !scope_matches(
            &job.pipeline,
            project_id,
            pipeline_id,
            &pipeline.sha,
            &pipeline.status,
        ) {
            return Err("scope");
        }
        clock.observe(job.created_at.as_deref(), false)?;
        clock.observe(job.started_at.as_deref(), false)?;
        clock.observe(job.finished_at.as_deref(), false)?;
        let attempt = Attempt {
            name: job.name,
            status: job.status,
            allow_failure: job.allow_failure,
            downstream: None,
        };
        if jobs_by_id.insert(job.id, attempt).is_some() {
            return Err("scope");
        }
    }
    let mut bridges_by_id = BTreeMap::new();
    for bridge in bridges {
        if bridge.id == 0
            || bridge.created_at.as_deref().is_none_or(str::is_empty)
            || bridge.status == "success" && bridge.downstream_pipeline.is_none()
        {
            return Err("schema");
        }
        if !scope_matches(
            &bridge.pipeline,
            project_id,
            pipeline_id,
            &pipeline.sha,
            &pipeline.status,
        ) {
            return Err("scope");
        }
        clock.observe(bridge.created_at.as_deref(), false)?;
        clock.observe(bridge.started_at.as_deref(), false)?;
        clock.observe(bridge.finished_at.as_deref(), false)?;
        clock.observe(bridge.updated_at.as_deref(), false)?;
        let downstream = match bridge.downstream_pipeline {
            None => None,
            Some(downstream) => Some(downstream.status.ok_or("schema")?),
        };
        let attempt = Attempt {
            name: bridge.name,
            status: bridge.status,
            allow_failure: bridge.allow_failure,
            downstream,
        };
        if bridges_by_id.insert(bridge.id, attempt).is_some() {
            return Err("scope");
        }
    }
    if jobs_by_id.is_empty() {
        return Err("inventory");
    }
    for attempt in jobs_by_id.values().chain(bridges_by_id.values()) {
        if let Some(reason) = block_reason(attempt) {
            return Err(reason);
        }
    }
    let latest = clock.finish(now, retention)?;
    Ok(Qualified {
        project_id,
        pipeline_id,
        sha: pipeline.sha,
        status: pipeline.status,
        jobs: jobs_by_id,
        bridges: bridges_by_id,
        latest,
        retention,
    })
}

fn scope_matches(
    scope: &ScopeBody,
    project_id: u64,
    pipeline_id: u64,
    sha: &str,
    status: &str,
) -> bool {
    scope.id == pipeline_id
        && scope.project_id == project_id
        && scope.sha == sha
        && scope
            .status
            .as_deref()
            .is_none_or(|embedded| embedded == status)
}

fn status_reason(status: &str) -> Result<(), &'static str> {
    if !known_status(status) {
        return Err("unknown");
    }
    match status {
        "success" | "failed" | "canceled" | "skipped" => Ok(()),
        "manual" => Err("manual"),
        _ => Err("status"),
    }
}

fn block_reason(attempt: &Attempt) -> Option<&'static str> {
    if !known_status(&attempt.status)
        || attempt
            .downstream
            .as_deref()
            .is_some_and(|status| !known_status(status))
    {
        return Some("unknown");
    }
    if attempt
        .downstream
        .as_deref()
        .is_some_and(|status| !is_terminal(status))
    {
        return Some("status");
    }
    match attempt.status.as_str() {
        "manual" if !attempt.allow_failure || is_checkout_job(&attempt.name) => Some("manual"),
        "manual" | "success" | "failed" | "canceled" | "skipped" => None,
        _ => Some("status"),
    }
}

#[derive(Default)]
pub(super) struct Clock {
    pub(super) latest: Option<SystemTime>,
    pub(super) completion: bool,
}

impl Clock {
    fn observe(&mut self, stamp: Option<&str>, completion: bool) -> Result<(), &'static str> {
        let Some(stamp) = stamp.filter(|stamp| !stamp.is_empty()) else {
            return Ok(());
        };
        let time = parse_time(stamp).map_err(|_| "timestamp")?;
        if completion {
            self.completion = true;
        }
        self.latest = Some(self.latest.map_or(time, |have| have.max(time)));
        Ok(())
    }

    fn finish(self, now: SystemTime, retention: Duration) -> Result<SystemTime, &'static str> {
        let Some(latest) = self.latest else {
            return Err("timestamp");
        };
        if !self.completion {
            return Err("timestamp");
        }
        if latest > now {
            return Err("future");
        }
        match now.duration_since(latest) {
            Ok(age) if age >= retention => Ok(latest),
            Ok(_) => Err("young"),
            Err(_) => Err("future"),
        }
    }
}

fn valid_sha(sha: &str) -> bool {
    sha.len() == 40
        && sha.bytes().all(|byte| {
            byte.is_ascii_digit() || (byte.is_ascii_lowercase() && byte.is_ascii_hexdigit())
        })
}

fn known_status(status: &str) -> bool {
    matches!(
        status,
        "created"
            | "pending"
            | "running"
            | "preparing"
            | "waiting_for_resource"
            | "scheduled"
            | "manual"
            | "success"
            | "failed"
            | "canceled"
            | "skipped"
    )
}

fn is_terminal(status: &str) -> bool {
    matches!(status, "success" | "failed" | "canceled" | "skipped")
}

fn is_checkout_job(name: &str) -> bool {
    matches!(
        name,
        consts::IOS_TEST_PRODUCER_JOB
            | consts::IOS_TEST_CONSUMER_JOB
            | "apple:test-flash-off-build"
            | "apple:test-flash-off"
    )
}

pub(super) fn parse_time(value: &str) -> Result<SystemTime, ()> {
    let parsed = OffsetDateTime::parse(value, &Rfc3339).map_err(|_| ())?;
    let seconds = parsed.unix_timestamp();
    if seconds < 0 {
        return Err(());
    }
    let secs = u64::try_from(seconds).map_err(|_| ())?;
    Ok(UNIX_EPOCH + Duration::new(secs, parsed.nanosecond()))
}
