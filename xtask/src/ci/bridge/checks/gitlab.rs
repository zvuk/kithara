use std::collections::BTreeSet;

use anyhow::{Context, Result, bail, ensure};
use serde_json::Value;

use super::projection::{Evidence, GitlabTarget, Snapshot, check, check_context, job_contexts};
use crate::ci::bridge::{
    api::Gitlab,
    ledger::Repeat,
    model::{
        CheckStatus, PipelineObservation, Scope, dispatcher, pipeline_finished,
        pipeline_observation,
    },
};

struct Pipeline {
    parent: Value,
    bridges: Vec<Value>,
    child: Option<Value>,
    placement: Option<PlacementGraph>,
}

#[derive(Eq, PartialEq)]
struct PlacementGraph {
    parents: Vec<Value>,
    children: Vec<Value>,
}

pub(super) fn placement<F>(
    gitlab: &Gitlab,
    id: u64,
    scope: Scope,
    mut record: F,
) -> Result<Snapshot>
where
    F: FnMut(u64) -> Result<()>,
{
    observe_current_pipeline(
        scope,
        || {
            let mut pipeline = read_pipeline(gitlab, id, scope)?;
            if let Some(child) = &pipeline.child {
                ensure!(
                    child["ref"] == pipeline.parent["ref"] && child["source"] == "parent_pipeline",
                    "wrong placement child"
                );
                record(child["id"].as_u64().context("missing child ID")?)?;
            }
            let reference = pipeline.parent["ref"]
                .as_str()
                .context("missing placement ref")?;
            pipeline.placement = Some(PlacementGraph {
                parents: gitlab.placement_pipelines(reference, "api")?,
                children: gitlab.placement_pipelines(reference, "parent_pipeline")?,
            });
            Ok(pipeline)
        },
        |id| gitlab.placement_jobs(id),
    )
}

pub(super) fn observe(
    gitlab: &Gitlab,
    target: GitlabTarget,
    scope: Scope,
    repeat: Option<&Repeat>,
) -> Result<Snapshot> {
    let id = match target {
        GitlabTarget::Untrusted => {
            return Ok(pending(
                None,
                "GitLab verification skipped: pull request is not in trusted_authors",
            ));
        }
        GitlabTarget::Pending => {
            return Ok(pending(None, "Waiting for a GitLab verification pipeline"));
        }
        GitlabTarget::Pipeline(id) => id,
    };
    let snapshot = observe_current_pipeline(
        scope,
        || read_pipeline(gitlab, id, scope),
        |id| gitlab.pipeline_jobs(id),
    )?;
    let repeat = if repeat.is_some() && gitlab.has_full_scope(id)? {
        None
    } else {
        repeat
    };
    if repeat.is_some_and(Repeat::missing_source) {
        return Ok(unproven_partial(snapshot));
    }
    let required = match repeat {
        Some(Repeat::Failed { jobs, .. }) => jobs.as_slice(),
        _ => &[],
    };
    let required = required
        .iter()
        .map(|name| check_context("GitLab", name, name.as_bytes()))
        .collect::<BTreeSet<_>>();
    let (prior, prior_scope) = match repeat {
        Some(Repeat::RestOfDraft { pipeline, .. }) => (*pipeline, Scope::Draft),
        Some(Repeat::Failed { pipeline, .. }) => (*pipeline, scope),
        None => (None, scope),
    };
    let prior = prior.map(|prior| {
        observe_current_pipeline(
            prior_scope,
            || read_pipeline(gitlab, prior, prior_scope),
            |id| gitlab.pipeline_jobs(id),
        )
        .inspect_err(|error| {
            tracing::warn!(
                pipeline = prior,
                %error,
                "prior job evidence is unavailable; omitted jobs remain unanswered"
            );
        })
    });
    Ok(finish_observation(snapshot, &required, prior))
}

/// Partial proof without a source pipeline cannot publish success.
fn unproven_partial(mut snapshot: Snapshot) -> Snapshot {
    snapshot.complete = false;
    if let Some(status) = snapshot.statuses.first_mut()
        && status.state == "success"
    {
        status.state = "pending";
        status.description = "Partial verification has no source execution evidence".into();
    }
    snapshot
}

/// Apply inherited retry evidence. Current jobs and required selected jobs win.
/// Only a successful or optional-manual prior job can enter as success.
fn finish_observation(
    mut snapshot: Snapshot,
    required: &BTreeSet<String>,
    prior: Option<Result<Snapshot>>,
) -> Snapshot {
    if let Some(prior) = prior {
        inherit_prior(&mut snapshot, required, prior);
    }
    for context in required {
        if let Some(status) = snapshot
            .statuses
            .iter_mut()
            .find(|status| status.context == *context)
        {
            if status.state == "success" && status.description == "success" {
                continue;
            }
            if status.state == "success" {
                status.state = "pending";
            }
        } else {
            snapshot.statuses.push(check(
                context,
                "pending",
                "Required job has no successful execution evidence",
                snapshot.target_url.as_deref(),
            ));
        }
        snapshot.complete = false;
    }
    if !snapshot.complete
        && let Some(status) = snapshot.statuses.first_mut()
        && status.state == "success"
    {
        status.state = "pending";
        status.description = "Required GitLab execution evidence is incomplete".into();
    }
    snapshot
}

fn inherit_prior(snapshot: &mut Snapshot, required: &BTreeSet<String>, prior: Result<Snapshot>) {
    let prior = match prior {
        Ok(prior) if prior.complete => prior,
        Ok(_) | Err(_) => {
            snapshot.complete = false;
            return;
        }
    };
    let mut covered = snapshot
        .statuses
        .iter()
        .map(|status| status.context.clone())
        .collect::<BTreeSet<_>>();
    covered.extend(required.iter().cloned());
    for status in prior.statuses {
        if status.context == "GitLab / pipeline" || !covered.insert(status.context.clone()) {
            continue;
        }
        if status.state == "success" && matches!(status.description.as_str(), "success" | "manual")
        {
            snapshot.statuses.push(status);
            continue;
        }
        snapshot.statuses.push(check(
            status.context,
            "pending",
            "Prior job has no successful execution evidence",
            snapshot.target_url.as_deref(),
        ));
        snapshot.complete = false;
    }
}

fn read_pipeline(gitlab: &Gitlab, id: u64, scope: Scope) -> Result<Pipeline> {
    let parent = gitlab.pipeline(id)?;
    if parent["id"].as_u64() != Some(id) {
        bail!("GitLab returned another pipeline");
    }
    let mut bridges = gitlab.pipeline_bridges(id)?;
    validate_bridges(&bridges, scope)?;
    let child = match bridges.first_mut() {
        Some(bridge) if !bridge["downstream_pipeline"].is_null() => {
            let child = gitlab.pipeline_child(&bridge["downstream_pipeline"])?;
            if child["sha"].as_str().is_none() || child["sha"] != parent["sha"] {
                bail!("GitLab downstream pipeline belongs to another commit");
            }
            bridge["downstream_pipeline"]["status"] = child["status"].clone();
            Some(child)
        }
        _ => None,
    };
    Ok(Pipeline {
        parent,
        bridges,
        child,
        placement: None,
    })
}

fn observe_current_pipeline(
    scope: Scope,
    mut read_pipeline: impl FnMut() -> Result<Pipeline>,
    mut read_jobs: impl FnMut(u64) -> Result<Vec<Value>>,
) -> Result<Snapshot> {
    let initial = read_pipeline()?;
    let parent_id = initial.parent["id"]
        .as_u64()
        .context("GitLab parent pipeline has no id")?;
    let controls = read_jobs(parent_id)?;
    let mut statuses = job_checks("GitLab / parent", &controls)?;
    let mut jobs = Vec::new();
    if let Some(child) = &initial.child {
        let child_id = child["id"]
            .as_u64()
            .context("GitLab child pipeline has no id")?;
        jobs = read_jobs(child_id)?;
        statuses.extend(job_checks("GitLab", &jobs)?);
    }
    let current = read_pipeline()?;
    if !same_pipeline(&initial, &current) {
        let mut snapshot = pending(
            current.parent["web_url"].as_str(),
            "GitLab verification changed while reading jobs; waiting for its current run",
        );
        snapshot.evidence = Some(Evidence::Changing);
        return Ok(snapshot);
    }
    if let Some(graph) = &current.placement {
        let parent = &current.parent["id"];
        let child = current.child.as_ref().map(|child| &child["id"]);
        if graph.parents.len() > 1
            || graph.children.len() > 1
            || graph
                .parents
                .first()
                .is_some_and(|entry| &entry["id"] != parent)
            || (child.is_some()
                && graph
                    .children
                    .first()
                    .is_some_and(|entry| Some(&entry["id"]) != child))
        {
            return reject_graph(&current, statuses, "Ambiguous placement pipeline graph");
        }
        if graph.parents.is_empty() || graph.children.is_empty() != child.is_none() {
            let parent = current.parent["status"].as_str().unwrap_or_default();
            if pipeline_finished(parent) && parent != "success" {
                return reject_graph(
                    &current,
                    statuses,
                    "GitLab parent failed before graph completion",
                );
            }
            let mut snapshot = pending(
                current.parent["web_url"].as_str(),
                "Waiting for placement pipeline graph",
            );
            statuses.extend(job_checks("GitLab", &current.bridges)?);
            snapshot.statuses.extend(statuses);
            snapshot.evidence = Some(Evidence::Changing);
            return Ok(snapshot);
        }
    }
    statuses.extend(job_checks("GitLab", &current.bridges)?);
    let mut snapshot = summary(&current.parent, &current.bridges, scope)?;
    if snapshot.statuses[0].state == "success"
        && statuses.iter().any(|status| status.state == "pending")
    {
        snapshot.statuses[0].state = "pending";
        snapshot.statuses[0].description = "GitLab verification jobs are still active".into();
        snapshot.complete = false;
    }
    snapshot.statuses.extend(statuses);
    snapshot.evidence = Some(Evidence::Gitlab {
        parent: current.parent,
        controls,
        child: current.child,
        jobs,
    });
    Ok(snapshot)
}

fn reject_graph(
    current: &Pipeline,
    mut statuses: Vec<CheckStatus>,
    reason: &str,
) -> Result<Snapshot> {
    statuses.extend(job_checks("GitLab", &current.bridges)?);
    let url = current.parent["web_url"].as_str();
    statuses.insert(0, check("GitLab / pipeline", "failure", reason, url));
    Ok(Snapshot {
        statuses,
        complete: false,
        evidence: None,
        target_url: url.map(str::to_owned),
    })
}

fn same_pipeline(previous: &Pipeline, current: &Pipeline) -> bool {
    let pipeline_fields = ["/id", "/sha", "/status", "/ref", "/updated_at"];
    previous.placement == current.placement
        && same_fields(&previous.parent, &current.parent, &pipeline_fields)
        && previous.bridges.len() == current.bridges.len()
        && previous
            .bridges
            .iter()
            .zip(&current.bridges)
            .all(|(previous, current)| {
                same_fields(
                    previous,
                    current,
                    &[
                        "/id",
                        "/name",
                        "/status",
                        "/downstream_pipeline/id",
                        "/downstream_pipeline/project_id",
                        "/downstream_pipeline/status",
                    ],
                )
            })
        && match (&previous.child, &current.child) {
            (None, None) => true,
            (Some(previous), Some(current)) => same_fields(previous, current, &pipeline_fields),
            _ => false,
        }
}

fn same_fields(previous: &Value, current: &Value, fields: &[&str]) -> bool {
    fields
        .iter()
        .all(|field| previous.pointer(field) == current.pointer(field))
}

fn pending(url: Option<&str>, detail: &str) -> Snapshot {
    Snapshot {
        evidence: None,
        statuses: vec![check("GitLab / pipeline", "pending", detail, url)],
        complete: false,
        target_url: url.map(str::to_owned),
    }
}

fn validate_bridges(bridges: &[Value], scope: Scope) -> Result<()> {
    if bridges.len() > 1
        || bridges
            .iter()
            .any(|bridge| bridge["name"].as_str() != Some(&dispatcher(scope.kind())))
    {
        bail!("GitLab verification produced an unexpected downstream dispatcher");
    }
    Ok(())
}

fn summary(parent: &Value, bridges: &[Value], scope: Scope) -> Result<Snapshot> {
    validate_bridges(bridges, scope)?;
    let parent_status = parent["status"]
        .as_str()
        .context("GitLab pipeline has no status")?;
    let children = bridges
        .iter()
        .map(|bridge| {
            let name = bridge["name"]
                .as_str()
                .context("GitLab dispatcher has no name")?;
            Ok((
                name,
                bridge
                    .pointer("/downstream_pipeline/status")
                    .and_then(Value::as_str),
            ))
        })
        .collect::<Result<Vec<_>>>()?;
    let observation = pipeline_observation(scope.kind(), parent_status, &children);
    let (state, detail) = match &observation {
        PipelineObservation::Running => ("pending", "GitLab verification is running"),
        PipelineObservation::Succeeded => ("success", "GitLab verification pipeline succeeded"),
        PipelineObservation::Cancelled => ("failure", "GitLab verification was canceled"),
        PipelineObservation::Failed(_) => ("failure", "GitLab verification pipeline failed"),
        PipelineObservation::Invalid(_) => (
            "error",
            "GitLab verification has no valid downstream pipeline",
        ),
    };
    let url = parent["web_url"].as_str();
    Ok(Snapshot {
        evidence: None,
        statuses: vec![check("GitLab / pipeline", state, detail, url)],
        complete: !matches!(
            observation,
            PipelineObservation::Running | PipelineObservation::Invalid(_)
        ),
        target_url: url.map(str::to_owned),
    })
}

fn job_checks(host: &str, jobs: &[Value]) -> Result<Vec<CheckStatus>> {
    job_contexts(host, jobs)?
        .into_iter()
        .map(|(context, job)| {
            let status = job["status"].as_str().context("GitLab job has no status")?;
            let state = match status {
                "success" | "skipped" => "success",
                "manual" if job["allow_failure"].as_bool() == Some(true) => "success",
                "failed" | "canceled" => "failure",
                _ => "pending",
            };
            let context = if jobs
                .iter()
                .filter(|other| other["name"] == job["name"])
                .count()
                > 1
            {
                format!("{context} [job {}]", job["id"])
            } else {
                context
            };
            Ok(check(context, state, status, job["web_url"].as_str()))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use std::{
        cell::RefCell,
        collections::{BTreeMap, BTreeSet},
    };

    use serde_json::json;

    use super::*;

    fn bridge(status: &str) -> Value {
        json!({"name":"dispatch:quarantine", "status":"running", "downstream_pipeline":{"status":status}})
    }

    fn pipeline(child_id: u64, child_status: &str) -> Pipeline {
        Pipeline {
            parent: json!({"id":1, "sha":"head", "status":"success", "web_url":"https://gitlab.example/pipelines/1"}),
            bridges: vec![
                json!({"id":10, "name":"dispatch:quarantine", "status":"success", "downstream_pipeline":{"id":child_id, "project_id":2747, "status":child_status}}),
            ],
            child: Some(json!({"id":child_id, "sha":"head", "status":child_status})),
            placement: None,
        }
    }

    fn success_jobs(id: u64) -> Vec<Value> {
        vec![json!({"name":format!("pipeline-{id}-job"), "status":"success"})]
    }

    fn placement_pipeline(parents: &[u64], children: &[u64]) -> Pipeline {
        let mut current = pipeline(12, "success");
        current.placement = Some(PlacementGraph {
            parents: parents.iter().map(|id| json!({"id":id})).collect(),
            children: children.iter().map(|id| json!({"id":id})).collect(),
        });
        current
    }

    #[test]
    fn placement_graph_waits_for_creation_and_rejects_stable_duplicates() {
        for (parents, children, expected) in [
            (vec![1], vec![12], "success"),
            (vec![1], vec![], "pending"),
            (vec![], vec![12], "pending"),
            (vec![1, 2], vec![12], "failure"),
            (vec![2], vec![12], "failure"),
            (vec![1], vec![12, 13], "failure"),
            (vec![1], vec![13], "failure"),
        ] {
            let observed = observe_current_pipeline(
                Scope::Full,
                || Ok(placement_pipeline(&parents, &children)),
                |id| {
                    if children.is_empty() {
                        Ok(vec![json!({"name":"raw-failure","status":"failed"})])
                    } else {
                        Ok(success_jobs(id))
                    }
                },
            )
            .unwrap();
            assert_eq!(observed.statuses[0].state, expected);
            if children.is_empty() {
                assert!(
                    observed
                        .statuses
                        .iter()
                        .any(|status| status.state == "failure" && status.description == "failed")
                );
            }
        }
        let mut reads = [
            placement_pipeline(&[1], &[]),
            placement_pipeline(&[1], &[12]),
        ]
        .into_iter();
        let observed = observe_current_pipeline(
            Scope::Full,
            || Ok(reads.next().unwrap()),
            |id| Ok(success_jobs(id)),
        )
        .unwrap();
        assert_eq!(observed.statuses[0].state, "pending");
        assert!(matches!(observed.evidence, Some(Evidence::Changing)));
    }

    #[test]
    fn invalid_graph_preserves_raw_failures_and_terminal_parent_results() {
        for terminal in [false, true] {
            let observed = observe_current_pipeline(
                Scope::Full,
                || {
                    let mut current = placement_pipeline(&[1, 2], &[12]);
                    if terminal {
                        current.parent["status"] = json!("failed");
                        current.child = None;
                        current.bridges[0]["downstream_pipeline"] = Value::Null;
                        current.placement.as_mut().unwrap().parents.pop();
                    }
                    Ok(current)
                },
                |_| Ok(vec![json!({"name":"native-failure","status":"failed"})]),
            )
            .unwrap();
            assert_eq!(observed.statuses[0].state, "failure");
            assert!(!observed.complete);
            assert!(observed.evidence.is_none());
            let latest = BTreeMap::from([("GitLab / prior".into(), json!({"state":"failure"}))]);
            let statuses = super::super::projection::project_source(
                "GitLab / ",
                "GitLab / pipeline",
                Ok(observed),
                &latest,
            );
            assert!(
                statuses
                    .iter()
                    .any(|status| status.state == "failure" && status.description == "failed")
            );
            assert!(
                statuses
                    .iter()
                    .any(|status| status.context == "GitLab / prior" && status.state == "pending")
            );
        }
    }

    fn unit_job(name: &str, state: &'static str, description: &str) -> CheckStatus {
        let context = check_context("GitLab", name, name.as_bytes());
        check(context, state, description, None)
    }

    fn current_complete() -> Snapshot {
        prior_complete(vec![unit_job("unit:full", "success", "success")])
    }

    fn prior_complete(jobs: Vec<CheckStatus>) -> Snapshot {
        let mut statuses = vec![check("GitLab / pipeline", "success", "passed", None)];
        statuses.extend(jobs);
        Snapshot {
            evidence: None,
            statuses,
            complete: true,
            target_url: None,
        }
    }

    fn unit_state(snapshot: &Snapshot, name: &str) -> Option<&'static str> {
        let context = check_context("GitLab", name, name.as_bytes());
        snapshot
            .statuses
            .iter()
            .find(|status| status.context == context)
            .map(|status| status.state)
    }

    #[test]
    fn a_changed_child_or_parent_during_job_listing_cannot_publish_stale_success() {
        let mut parent_changed = pipeline(2, "success");
        parent_changed.parent["status"] = json!("running");
        let mut dispatcher_changed = pipeline(2, "success");
        dispatcher_changed.bridges[0]["id"] = json!(11);
        let mut child_disappeared = pipeline(2, "success");
        child_disappeared.child = None;
        child_disappeared.bridges.clear();
        for current in [
            pipeline(3, "success"),
            pipeline(2, "running"),
            parent_changed,
            dispatcher_changed,
            child_disappeared,
        ] {
            let reads = RefCell::new(Vec::new());
            let mut listed = [pipeline(2, "success"), current].into_iter();
            let observed = observe_current_pipeline(
                Scope::Full,
                || {
                    reads.borrow_mut().push("pipeline".to_owned());
                    Ok(listed.next().expect("exactly two pipeline reads"))
                },
                |id| {
                    reads.borrow_mut().push(format!("jobs:{id}"));
                    Ok(success_jobs(id))
                },
            )
            .unwrap();
            assert_eq!(
                *reads.borrow(),
                ["pipeline", "jobs:1", "jobs:2", "pipeline"]
            );
            assert_eq!(observed.statuses.len(), 1);
            assert_eq!(observed.statuses[0].state, "pending");
            assert!(!observed.complete);
        }
    }

    #[test]
    fn active_jobs_block_success_while_advisory_failures_remain_individually_red() {
        for (job_status, expected_summary, expected_job) in [
            ("pending", "pending", "pending"),
            ("running", "pending", "pending"),
            ("success", "success", "success"),
            ("failed", "success", "failure"),
        ] {
            let reads = RefCell::new(Vec::new());
            let observed = observe_current_pipeline(
                Scope::Full,
                || {
                    reads.borrow_mut().push("pipeline".to_owned());
                    Ok(pipeline(2, "success"))
                },
                |id| {
                    reads.borrow_mut().push(format!("jobs:{id}"));
                    Ok(if id == 2 {
                        vec![
                            json!({"name":"apple:test", "status":job_status, "allow_failure":true}),
                        ]
                    } else {
                        success_jobs(id)
                    })
                },
            )
            .unwrap();
            assert_eq!(
                *reads.borrow(),
                ["pipeline", "jobs:1", "jobs:2", "pipeline"]
            );
            assert_eq!(observed.statuses[0].state, expected_summary, "{job_status}");
            assert_eq!(
                observed.complete,
                expected_summary == "success",
                "{job_status}"
            );
            let job = observed
                .statuses
                .iter()
                .find(|status| status.context.starts_with("GitLab / apple:test ["))
                .unwrap();
            assert_eq!(job.state, expected_job, "{job_status}");
        }

        let required_job = check_context("GitLab", "unit:retry", b"unit:retry");
        let imported = finish_observation(
            current_complete(),
            &BTreeSet::new(),
            Some(Ok(prior_complete(vec![
                unit_job("unit:draft", "success", "success"),
                unit_job("unit:deep", "success", "manual"),
                unit_job("unit:full", "failure", "failed"),
            ]))),
        );
        assert!(imported.complete);
        assert_eq!(imported.statuses[0].state, "success");
        for name in ["unit:draft", "unit:deep", "unit:full"] {
            assert_eq!(unit_state(&imported, name), Some("success"), "{name}");
        }

        let mut incomplete_prior =
            prior_complete(vec![unit_job("unit:draft", "success", "success")]);
        incomplete_prior.complete = false;
        for prior in [
            Err(anyhow::anyhow!("prior pipeline unreadable")),
            Ok(incomplete_prior),
        ] {
            let observed = finish_observation(current_complete(), &BTreeSet::new(), Some(prior));
            assert!(!observed.complete);
            assert_eq!(observed.statuses[0].state, "pending");
            assert_eq!(unit_state(&observed, "unit:draft"), None);
        }

        for (state, description) in [
            ("failure", "failed"),
            ("failure", "canceled"),
            ("success", "skipped"),
            ("pending", "manual"),
        ] {
            let unanswered = finish_observation(
                current_complete(),
                &BTreeSet::new(),
                Some(Ok(prior_complete(vec![unit_job(
                    "unit:draft",
                    state,
                    description,
                )]))),
            );
            assert!(!unanswered.complete, "{description}");
            assert_eq!(unanswered.statuses[0].state, "pending", "{description}");
            assert_eq!(
                unit_state(&unanswered, "unit:draft"),
                Some("pending"),
                "{description}"
            );
        }

        let required = BTreeSet::from([required_job.clone()]);
        let missing_required = finish_observation(
            current_complete(),
            &required,
            Some(Ok(prior_complete(vec![
                unit_job("unit:draft", "success", "success"),
                unit_job("unit:retry", "success", "success"),
            ]))),
        );
        assert!(!missing_required.complete);
        assert_eq!(missing_required.statuses[0].state, "pending");
        assert_eq!(unit_state(&missing_required, "unit:draft"), Some("success"));
        assert_eq!(unit_state(&missing_required, "unit:retry"), Some("pending"));

        let mut retried = current_complete();
        retried
            .statuses
            .push(unit_job("unit:retry", "success", "success"));
        let passed_retry = finish_observation(
            retried,
            &required,
            Some(Ok(prior_complete(vec![unit_job(
                "unit:draft",
                "success",
                "success",
            )]))),
        );
        assert!(passed_retry.complete);
        assert_eq!(passed_retry.statuses[0].state, "success");
        assert_eq!(unit_state(&passed_retry, "unit:retry"), Some("success"));
        assert_eq!(unit_state(&passed_retry, "unit:draft"), Some("success"));
    }

    #[test]
    fn optional_manual_jobs_do_not_hold_a_completed_pipeline_pending() {
        let name = "deep:optional";
        for (allowed, expected) in [(true, "success"), (false, "pending")] {
            let observed = observe_current_pipeline(
                Scope::Full,
                || Ok(pipeline(2, "success")),
                |id| {
                    Ok(if id == 2 {
                        vec![json!({
                            "name": name,
                            "status": "manual",
                            "allow_failure": allowed,
                        })]
                    } else {
                        success_jobs(id)
                    })
                },
            )
            .unwrap();
            assert_eq!(observed.statuses[0].state, expected);
            let manual = observed
                .statuses
                .iter()
                .find(|status| status.context.starts_with(&format!("GitLab / {name} [")))
                .unwrap();
            assert_eq!(manual.state, expected);
            assert_eq!(manual.description, "manual");
        }
    }

    #[test]
    fn running_parent_still_exposes_failed_child_jobs_and_advisory_failure_stays_red() {
        let parent = json!({"status":"running"});
        let running = summary(&parent, &[bridge("running")], Scope::Full).unwrap();
        assert_eq!(running.statuses[0].state, "pending");
        let jobs = [json!({"name":"apple:test", "status":"failed", "allow_failure":true})];
        assert_eq!(job_checks("GitLab", &jobs).unwrap()[0].state, "failure");
        let succeeded = summary(
            &json!({"status":"success"}),
            &[bridge("success")],
            Scope::Full,
        )
        .unwrap();
        assert_eq!(succeeded.statuses[0].state, "success");
        assert_eq!(job_checks("GitLab", &jobs).unwrap()[0].state, "failure");
    }

    #[test]
    fn the_requested_dispatcher_is_required_and_unrelated_children_are_rejected() {
        let parent = json!({"status":"success"});
        let mut unrelated = bridge("success");
        unrelated["name"] = json!("dispatch:main");
        assert!(summary(&parent, &[unrelated], Scope::Full).is_err());
        assert!(
            summary(
                &parent,
                &[bridge("success"), bridge("success")],
                Scope::Full
            )
            .is_err()
        );
        assert_eq!(
            summary(&parent, &[], Scope::Full).unwrap().statuses[0].state,
            "error"
        );
        assert!(summary(&parent, &[bridge("success")], Scope::Draft).is_err());
    }

    #[test]
    fn a_successful_parent_cannot_hide_a_running_failed_or_cancelled_child() {
        let parent = json!({"status":"success"});
        for (child, expected) in [
            ("running", "pending"),
            ("failed", "failure"),
            ("canceled", "failure"),
            ("skipped", "failure"),
        ] {
            assert_eq!(
                summary(&parent, &[bridge(child)], Scope::Full)
                    .unwrap()
                    .statuses[0]
                    .state,
                expected,
                "{child}"
            );
        }
    }

    #[test]
    fn untrusted_and_pending_targets_report_pending_without_api_calls() {
        let directory = tempfile::tempdir().unwrap();
        let token = directory.path().join("gitlab.token");
        std::fs::write(&token, "token\n").unwrap();
        let config = crate::ci::bridge::command::BridgeConfig {
            github_repo: "owner/repo".into(),
            github_token_file: token.clone(),
            gitlab_url: "https://gitlab.example/".parse().unwrap(),
            gitlab_project_id: 1,
            gitlab_project_path: "group/repo".into(),
            gitlab_username: "sync".into(),
            gitlab_token_file: token,
            github_branch: "main".into(),
            gitlab_branch: "develop".into(),
            state_dir: directory.path().to_path_buf(),
            trusted_authors: Vec::new(),
        };
        let gitlab = Gitlab::new(&config).unwrap();

        let untrusted = observe(&gitlab, GitlabTarget::Untrusted, Scope::Full, None).unwrap();
        assert!(!untrusted.complete);
        assert_eq!(untrusted.statuses[0].context, "GitLab / pipeline");
        assert_eq!(untrusted.statuses[0].state, "pending");
        assert!(
            untrusted.statuses[0]
                .description
                .contains("trusted_authors")
        );

        let pending_run = observe(&gitlab, GitlabTarget::Pending, Scope::Full, None).unwrap();
        assert!(!pending_run.complete);
        assert_eq!(pending_run.statuses[0].context, "GitLab / pipeline");
        assert_eq!(pending_run.statuses[0].state, "pending");
        assert!(
            pending_run.statuses[0]
                .description
                .contains("Waiting for a GitLab verification pipeline")
        );
    }

    #[test]
    fn missing_source_partial_proof_cannot_publish_success() {
        for repeat in [
            Repeat::RestOfDraft {
                tests: None,
                pipeline: None,
            },
            Repeat::Failed {
                from: "head:base".into(),
                jobs: vec!["linux:lint".into()],
                pipeline: None,
            },
        ] {
            assert!(repeat.missing_source());
            let observed = unproven_partial(current_complete());
            assert!(!observed.complete);
            assert_eq!(observed.statuses[0].state, "pending");
        }
        assert!(
            !Repeat::RestOfDraft {
                tests: None,
                pipeline: Some(41),
            }
            .missing_source()
        );
    }
}
