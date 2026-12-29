use std::{collections::BTreeSet, fs, num::NonZeroU64};

use anyhow::{anyhow, ensure};
use serde_json::json;

use super::*;
use crate::ci::{
    bridge::{
        ledger::Ledger,
        model::Scope,
        placement::{Cancellation, Placement, StopReport, check_request},
    },
    lane::plan::{Purpose, tests::ready_placement},
};

const CHECK: &str = "linux-lint@merge/linux/x86_64";
const LINK: &str = "https://gitlab.example/project/-/jobs/42";

#[test]
fn retirement_keeps_known_logical_contexts_without_status_reads() {
    let placement = placement();
    let statuses = retirement_statuses(&placement, &BTreeMap::new(), false);
    assert_eq!(statuses[0].context, "kithara/ci");
    for id in placement.plan.checks.keys() {
        assert!(
            statuses
                .iter()
                .any(|status| status.context == format!("kithara/check/{id}")
                    && status.state == "pending")
        );
    }
    let main = retirement_statuses(&placement, &BTreeMap::new(), true);
    assert!(
        !main
            .iter()
            .any(|status| status.context == consts::STATUS_CONTEXT)
    );
    let logical = format!("kithara/check/{CHECK}");
    for state in ["failure", "error"] {
        let latest = BTreeMap::from([
            ("kithara/ci".into(), json!({"state":state})),
            (logical.clone(), json!({"state":"success"})),
        ]);
        let retired = retirement_statuses(&placement, &latest, true);
        assert!(!retired.iter().any(|status| status.context == "kithara/ci"));
        assert!(
            retired
                .iter()
                .any(|status| status.context == logical && status.state == "pending")
        );
        assert!(
            retired
                .iter()
                .all(|status| status.context.starts_with("kithara/check/"))
        );
    }
}

fn placement() -> Placement {
    Placement {
        plan: ready_placement(),
        pull_number: 1,
        branch: "feature".into(),
        source_tree: "d".repeat(40),
        merge_commit: "e".repeat(40),
        queue_seconds: NonZeroU64::new(30).unwrap(),
    }
}

fn execution() -> Execution {
    let mut run = Execution::new(placement()).unwrap();
    let checks = &mut run.placement.plan.checks;
    checks.retain(|id, _| id == CHECK);
    checks.get_mut(CHECK).unwrap().runners = BTreeSet::from([9]);
    run.deadline = 1_800_000_000;
    run.gitlab_requested = true;
    run
}

#[test]
fn unknown_parent_requires_bound_termination_evidence() {
    let directory = tempfile::tempdir().unwrap();
    let ledger = Ledger::new(directory.path()).unwrap();
    let placement = placement();
    let identity = &placement.plan.request.identity;
    let entry = ledger.place(placement.clone()).unwrap();
    let reference = placement.reference(entry.attempt);
    ledger
        .update_execution(&identity.head, &identity.base, entry.attempt, |run| {
            run.gitlab_requested = true
        })
        .unwrap();
    assert!(ledger.entry_for_ref("quarantine/gh/plan-unknown").is_err());
    assert!(
        ledger
            .record_cancellation(&reference, &StopReport::Terminal(vec![99]), None)
            .is_err()
    );
    assert_eq!(ledger.entry_for_ref(&reference).unwrap().pipeline_id, None);
    ledger.bind_cancellation_parent(&reference, 99).unwrap();
    let reopened = Ledger::new(directory.path()).unwrap();
    assert_eq!(
        reopened.entry_for_ref(&reference).unwrap().pipeline_id,
        Some(99)
    );
    assert!(reopened.bind_cancellation_parent(&reference, 100).is_err());
    assert!(
        ledger
            .record_cancellation(&reference, &StopReport::Terminal(vec![99]), None)
            .unwrap()
    );
    assert_eq!(
        ledger.entry_for_ref(&reference).unwrap().pipeline_id,
        Some(99)
    );
}

fn attempt(run: &Execution) -> Attempt<'_> {
    let state = VerificationState::Testing;
    Attempt {
        run,
        number: 2,
        pipeline: Some(11),
        now: run.deadline - 1,
        state,
    }
}

fn job(name: &str, status: &str) -> Value {
    json!({
        "id": 42, "name": name, "status": status, "web_url": LINK,
        "pipeline": {"id": 12}, "commit": {"id": "e".repeat(40)}, "runner":{"id":9},
        "allow_failure": true, "started_at": "2026-01-02T03:04:05Z"
    })
}

fn pipeline(run: &Execution, jobs: Vec<Value>) -> Snapshot {
    let reference = run.placement.reference(2);
    let active = jobs
        .iter()
        .any(|job| matches!(job["status"].as_str(), Some("running" | "pending")));
    let native_state = if active { "running" } else { "success" };
    let mut verify = job("verify:plan", "success");
    verify["id"] = json!(40);
    verify["pipeline"]["id"] = json!(11);
    Snapshot {
        statuses: vec![check(
            "GitLab / pipeline",
            if active { "pending" } else { "success" },
            "accepted",
            Some(LINK),
        )],
        complete: !active,
        target_url: Some(LINK.into()),
        evidence: Some(Evidence::Gitlab {
            parent: json!({"id":11, "sha":"e".repeat(40), "ref":reference, "status":native_state}),
            controls: vec![verify],
            child: Some(json!({
                "id":12, "sha":"e".repeat(40), "ref":reference, "source":"parent_pipeline", "status":native_state
            })),
            jobs,
        }),
    }
}

fn status<'a>(projection: &'a Projection, name: &str) -> &'a CheckStatus {
    projection
        .statuses
        .iter()
        .find(|status| status.context == name)
        .unwrap()
}

fn delegated(attempt: &Attempt<'_>, gitlab: Result<Snapshot>) -> Projection {
    evaluate(
        attempt,
        Err(anyhow!("source unreadable")),
        gitlab,
        &BTreeMap::new(),
        true,
        proof,
    )
}

fn proof(rule: &Assignment, job: &Value) -> Result<bool> {
    qualify(rule, job, job["runner"]["id"].as_u64(), |id, file| {
        ensure!(id == 42 && file == "linux.xml", "missing report");
        Ok(r#"<testsuite><testcase classname="linux" name="ok" time="1"/></testsuite>"#.into())
    })
}

#[test]
fn no_github_execution_needs_real_delegated_evidence() {
    let run = execution();
    let current = attempt(&run);
    let green = delegated(
        &current,
        Ok(pipeline(&run, vec![job("linux:lint", "success")])),
    );
    let summary = status(&green, "kithara/github-ci");
    assert_eq!(summary.state, "pending");
    assert!(summary.description.contains("not assigned"));
    assert_eq!(status(&green, "kithara/ci").state, "success");
    let logical = status(&green, &format!("kithara/check/{CHECK}"));
    assert_eq!(logical.target_url.as_deref(), Some(LINK));
    assert!(logical.description.contains("native-exit"));
    for state in [
        "manual", "skipped", "canceled", "failed", "running", "pending",
    ] {
        let observed = delegated(&current, Ok(pipeline(&run, vec![job("linux:lint", state)])));
        assert_ne!(status(&observed, "kithara/ci").state, "success", "{state}");
    }
    let missing = delegated(&current, Ok(pipeline(&run, vec![])));
    assert_eq!(status(&missing, "kithara/ci").state, "failure");
    let mut active = pipeline(&run, vec![]);
    active.complete = false;
    active.statuses[0].state = "pending";
    if let Some(Evidence::Gitlab {
        parent,
        child: Some(child),
        ..
    }) = &mut active.evidence
    {
        parent["status"] = json!("running");
        child["status"] = json!("running");
    }
    let waiting = delegated(&current, Ok(active));
    assert_eq!(status(&waiting, "kithara/ci").state, "pending");
    let candidate = || Ok(pipeline(&run, vec![job("linux:lint", "success")]));
    let latest = BTreeMap::from([("kithara/check/old".into(), json!({"state":"success"}))]);
    let withheld = evaluate(
        &current,
        Err(anyhow!("shared")),
        candidate(),
        &latest,
        false,
        proof,
    );
    for context in ["kithara/ci", consts::STATUS_CONTEXT, "GitLab / pipeline"] {
        assert_eq!(status(&withheld, context).state, "error");
    }
    let raw = withheld
        .statuses
        .iter()
        .position(|status| status.context == "GitLab / pipeline")
        .unwrap();
    for context in [
        "kithara/ci",
        consts::STATUS_CONTEXT,
        "kithara/check/old",
        &format!("kithara/check/{CHECK}"),
    ] {
        assert!(
            withheld
                .statuses
                .iter()
                .position(|status| status.context == context)
                .unwrap()
                < raw
        );
    }
    let mut other = job("linux:lint", "success");
    other["runner"]["id"] = json!(8);
    let mut failed = job("linux:lint", "failed");
    failed["id"] = json!(41);
    for jobs in [vec![other], vec![failed, job("linux:lint", "success")]] {
        let invalid = delegated(&current, Ok(pipeline(&run, jobs)));
        assert_eq!(invalid.state, VerificationState::Rejected);
    }
    let unreadable = evaluate(
        &current,
        Err(anyhow!("source")),
        candidate(),
        &BTreeMap::new(),
        true,
        |_, _| Err(anyhow!("artifact unavailable")),
    );
    assert_eq!(unreadable.state, VerificationState::Testing);
    let error = delegated(&current, Err(anyhow!("page two unreadable")));
    assert_eq!(status(&error, "kithara/ci").state, "error");
    let overdue = Attempt {
        now: run.deadline,
        ..current
    };
    let unreadable = delegated(&overdue, Err(anyhow!("unreadable after green")));
    assert!(!unreadable.queue_blocked);
    assert_eq!(status(&unreadable, "kithara/ci").state, "error");
    let mut invalid = pipeline(&run, vec![job("linux:lint", "success")]);
    if let Some(Evidence::Gitlab { controls, .. }) = &mut invalid.evidence {
        controls.clear();
    }
    let missing = delegated(&overdue, Ok(invalid));
    assert_ne!(status(&missing, "kithara/ci").state, "success");
}

#[test]
fn missing_reports_and_unsupported_baselines_keep_raw_failures() {
    let mut run = execution();
    let passed = job("linux:lint", "success");
    run.placement
        .plan
        .checks
        .get_mut(CHECK)
        .unwrap()
        .reports
        .insert("linux-junit".into());
    let missing = delegated(&attempt(&run), Ok(pipeline(&run, vec![passed.clone()])));
    assert_ne!(status(&missing, "kithara/ci").state, "success");
    for (finished, expected) in [
        ("2026-01-02T03:04:06Z", "success"),
        ("2026-01-02T03:04:08Z", "failure"),
    ] {
        let mut producer = passed.clone();
        producer["finished_at"] = json!(finished);
        let mut verdict = job("verdict", "success");
        verdict["id"] = json!(43);
        verdict["started_at"] = json!("2026-01-02T03:04:07Z");
        let snapshot = pipeline(&run, vec![producer, verdict]);
        let result = delegated(&attempt(&run), Ok(snapshot));
        assert_eq!(status(&result, "kithara/ci").state, expected);
    }
    run.placement.plan.checks.get_mut(CHECK).unwrap().acceptance = "unknown-baseline".into();
    let mut raw = pipeline(&run, vec![passed, job("verdict", "success")]);
    raw.statuses
        .push(check("GitLab / raw", "failure", "failed", Some(LINK)));
    let result = delegated(&attempt(&run), Ok(raw));
    assert_eq!(status(&result, "GitLab / raw").state, "failure");
    assert_ne!(status(&result, "kithara/ci").state, "success");
}

#[test]
fn a_new_attempt_rejects_late_evidence_and_exposes_queue_expiry() {
    let run = execution();
    let mut current = attempt(&run);
    current.number += 1;
    let late = delegated(
        &current,
        Ok(pipeline(&run, vec![job("linux:lint", "success")])),
    );
    assert_eq!(status(&late, "kithara/ci").state, "pending");
    current.now = run.deadline;
    let unstable = delegated(&current, Ok(pipeline(&run, vec![])));
    assert!(!unstable.queue_blocked);
    current.number = 2;
    current.pipeline = None;
    assert!(!delegated(&current, Err(anyhow!("receipt unreadable"))).queue_blocked);
    current.pipeline = Some(11);
    current.state = VerificationState::Rejected;
    for started in [Value::Null, json!("2026-01-02T03:04:05Z")] {
        let mut queued = job("linux:lint", "pending");
        queued["started_at"] = started;
        let expired = delegated(&current, Ok(pipeline(&run, vec![queued])));
        assert!(expired.queue_blocked);
        assert_eq!(expired.state, VerificationState::Rejected);
        assert!(status(&expired, "kithara/ci").description.contains("queue"));
    }
    for state in ["failed", "canceled", "skipped", "manual"] {
        let mut terminal = pipeline(&run, vec![]);
        if let Some(Evidence::Gitlab { parent, child, .. }) = &mut terminal.evidence {
            parent["status"] = json!(state);
            *child = None;
        }
        terminal.statuses[0].state = "failure";
        let rejected = delegated(&current, Ok(terminal));
        assert_eq!(rejected.state, VerificationState::Rejected);
        assert!(!rejected.queue_blocked);
    }
    for has_child in [false, true] {
        let mut pending = pipeline(&run, vec![]);
        if let Some(Evidence::Gitlab { parent, child, .. }) = &mut pending.evidence {
            parent["status"] = json!("running");
            if has_child {
                child.as_mut().unwrap()["status"] = json!("running");
            } else {
                *child = None;
            }
        }
        pending.statuses[0].state = "pending";
        pending.complete = false;
        let expired = delegated(&current, Ok(pending));
        assert!(expired.queue_blocked);
        assert_eq!(expired.state, VerificationState::Rejected);
    }
}

#[test]
fn gitlab_changes_wait_and_definite_refusals_end_the_attempt() {
    let mut run = execution();
    let mut changing = pipeline(&run, vec![]);
    changing.evidence = Some(Evidence::Changing);
    changing.statuses[0].state = "pending";
    changing.complete = false;
    let current = Attempt {
        now: run.deadline,
        ..attempt(&run)
    };
    let result = delegated(&current, Ok(changing));
    let logical = format!("kithara/check/{CHECK}");
    let contexts = [
        "kithara/ci",
        consts::STATUS_CONTEXT,
        "GitLab / pipeline",
        &logical,
    ];
    for name in contexts {
        assert_eq!(status(&result, name).state, "pending");
    }
    assert!(!result.queue_blocked);
    run.gitlab_requested = false;
    run.gitlab_rejection = Some(400);
    let current = Attempt {
        now: run.deadline,
        pipeline: None,
        ..attempt(&run)
    };
    let result = delegated(&current, Err(anyhow!("no pipeline created")));
    for name in contexts {
        assert_eq!(status(&result, name).state, "failure");
        assert!(status(&result, name).description.contains("400"));
    }
    assert_eq!(result.state, VerificationState::Rejected);
    assert!(!result.queue_blocked);
}

#[test]
fn an_unassigned_host_still_needs_the_declared_control_run() {
    let mut run = execution();
    run.placement.plan.github = Some("{}".into());
    run.github_requested = true;
    run.github_run = Some(5);
    for (id, conclusion, expected) in [
        (5, "success", "success"),
        (5, "skipped", "failure"),
        (4, "success", "pending"),
        (6, "success", "failure"),
        (6, "failure", "failure"),
        (6, "running", "pending"),
        (6, "changing", "pending"),
    ] {
        let controls = [(3, "CI authorization"), (4, "CI required")].map(|(job, name)| {
            json!({
                "name": name, "id": job, "head_sha": "a".repeat(40), "app": {"id":15368},
                "status":"completed", "conclusion":conclusion, "started_at":"2026-01-02T03:04:05Z",
                "html_url":format!("https://github.com/source/project/actions/runs/5/job/{job}")
            })
        });
        let state = if conclusion == "running" {
            "in_progress"
        } else {
            "completed"
        };
        let mut source = Snapshot {
            evidence: Some(Evidence::Github {
                run: json!({"id":id, "event":"workflow_dispatch", "run_attempt":1, "status":state, "conclusion":"success"}),
                jobs: controls.into(),
            }),
            statuses: vec![
                check("kithara/github-ci", "failure", "external failure", None),
                check("GitHub / external", "failure", "failed", None),
            ],
            complete: true,
            target_url: None,
        };
        let jobs = Ok(pipeline(&run, vec![job("linux:lint", "success")]));
        let now = if id == 6 {
            run.deadline
        } else {
            run.deadline - 1
        };
        let current = Attempt {
            now,
            ..attempt(&run)
        };
        if conclusion == "changing" {
            source.evidence = Some(Evidence::Changing);
        }
        let mut observed = evaluate(&current, Ok(source), jobs, &BTreeMap::new(), true, proof);
        assert_eq!(status(&observed, "GitHub / external").state, "failure");
        if id == 5 && conclusion == "success" {
            assert!(
                status(&observed, "kithara/github-ci")
                    .description
                    .contains("hosted control success")
            );
        }
        assert_eq!(status(&observed, "kithara/ci").state, expected);
        assert_eq!(
            observed.state == VerificationState::Rejected,
            expected == "failure"
        );
        observed.withdraw_success();
        assert_eq!(status(&observed, "GitHub / external").state, "failure");
        assert_eq!(status(&observed, consts::STATUS_CONTEXT).state, "pending");
        assert_eq!(
            status(&observed, "kithara/ci").state,
            if expected == "failure" {
                "failure"
            } else {
                "pending"
            }
        );
        let raw = observed
            .statuses
            .iter()
            .position(|status| status.context.starts_with("GitHub /"))
            .unwrap();
        assert!(
            observed
                .statuses
                .iter()
                .enumerate()
                .filter(|(_, status)| status.context.starts_with("kithara/"))
                .all(|(index, status)| index < raw && status.state != "success")
        );
    }
    run.github_run = None;
    let jobs = || Ok(pipeline(&run, vec![job("linux:lint", "success")]));
    assert_eq!(
        delegated(&attempt(&run), jobs()).state,
        VerificationState::Testing
    );
    run.github_requested = false;
    run.github_rejection = Some(422);
    let accepted = Ok(pipeline(&run, vec![job("linux:lint", "success")]));
    assert_eq!(
        delegated(&attempt(&run), accepted).state,
        VerificationState::Rejected
    );
}

#[test]
fn assigned_hosted_checks_follow_the_current_run_after_the_deadline() {
    let mut run = execution();
    run.github_requested = true;
    run.github_run = Some(5);
    let plan = &mut run.placement.plan;
    plan.github = Some("{}".into());
    let mut hosted = plan.checks[CHECK].clone();
    hosted.provider = Fleet::Github;
    hosted.jobs = BTreeSet::from(["Gate / lane / linux-lint".to_owned()]);
    let id = "linux-lint@source-head/linux/x86_64";
    plan.checks.insert(id.into(), hosted);
    let current = Attempt {
        now: run.deadline,
        state: VerificationState::Verified,
        ..attempt(&run)
    };
    for (run_id, number, state, expected) in [
        (6, 1, "in_progress", "pending"),
        (5, 2, "queued", "pending"),
        (6, 1, "changing", "pending"),
        (6, 1, "completed", "failure"),
        (5, 2, "completed", "failure"),
    ] {
        let evidence = if state == "changing" {
            Evidence::Changing
        } else {
            Evidence::Github {
                run: json!({"id":run_id, "event":"workflow_dispatch", "run_attempt":number, "status":state, "conclusion":"success"}),
                jobs: vec![json!({
                    "id":100, "name":"Gate / lane / linux-lint",
                    "status":"completed", "conclusion":"success", "app":{"id":15368},
                    "head_sha":"a".repeat(40), "started_at":"2030-01-02T03:04:05Z",
                    "html_url":"https://github.com/source/project/actions/runs/5/job/100"
                })],
            }
        };
        let source = Snapshot {
            evidence: Some(evidence),
            statuses: vec![check("kithara/github-ci", "pending", "observing", None)],
            complete: false,
            target_url: None,
        };
        let result = evaluate(
            &current,
            Ok(source),
            Ok(pipeline(&run, vec![job("linux:lint", "success")])),
            &BTreeMap::new(),
            true,
            proof,
        );
        for name in [
            "kithara/github-ci",
            "kithara/ci",
            &format!("kithara/check/{id}"),
        ] {
            assert_eq!(
                status(&result, name).state,
                expected,
                "{name} on run {run_id}/{number}"
            );
        }
        assert_eq!(
            status(&result, &format!("kithara/check/{CHECK}")).state,
            "success"
        );
        assert!(!result.queue_blocked);
    }
}

#[test]
fn source_and_merge_objects_and_controller_cannot_substitute() {
    let placement = placement();
    let mut request = placement.plan.request.clone();
    let pull = PullRequest {
        number: 1,
        head_sha: request.identity.head.clone(),
        head_repository: Some(request.identity.repository.clone()),
        head_repository_owner_id: Some(7),
        head_is_base_repository: false,
        head_branch: "feature".into(),
        scope: Scope::Full,
        author_id: 7,
        author: "fork".into(),
        tests: Ok(None),
    };
    let source = &placement.source_tree;
    let merge = &"c".repeat(40);
    check_request(&request, &pull, source, merge).unwrap();
    request
        .identity
        .expected_trees
        .insert(Purpose::SourceHead, source.clone());
    assert!(check_request(&request, &pull, merge, source).is_err());
    request.identity.policy_revision = request.identity.head.clone();
    assert!(check_request(&request, &pull, source, merge).is_err());
    assert_eq!(
        placement.variables(2).unwrap()["KITHARA_CACHE_TRUST"],
        "quarantine"
    );
}

#[test]
fn an_explicit_base_switch_fences_writes_and_retry_on_the_previous_base() {
    let directory = tempfile::tempdir().unwrap();
    let ledger = Ledger::new(directory.path()).unwrap();
    let mut placement = placement();
    let head = &"a".repeat(40);
    let base = &"b".repeat(40);
    let prior = ledger.place(placement.clone()).unwrap();
    let next = "f".repeat(40);
    placement.plan.request.identity.base.clone_from(&next);
    placement
        .plan
        .request
        .identity
        .policy_revision
        .clone_from(&next);
    placement.plan.generation = "9".repeat(64);
    let current = ledger.place(placement).unwrap();
    assert_eq!(
        ledger.get(head, base).unwrap().unwrap().state,
        VerificationState::Cancelled
    );
    assert!(ledger.attach(head, base, prior.attempt, 7).is_err());
    assert!(ledger.restore_native(head, base, prior.attempt).is_err());
    let rejected = VerificationState::Rejected;
    ledger
        .finish_placement(&current, rejected, false, "failed".into())
        .unwrap();
    let failed = ledger.get(head, &next).unwrap().unwrap();
    ledger
        .finish_placement(&failed, rejected, true, "blocked".into())
        .unwrap();
    let blocked = ledger.get(head, &next).unwrap().unwrap();
    assert!(blocked.execution.unwrap().queue_blocked);
    assert_eq!(blocked.state, VerificationState::Rejected);
    assert_eq!(blocked.detail.as_deref(), Some("failed"));
    let retry = ledger.retry(head, &next).unwrap();
    assert_eq!(retry.attempt, current.attempt + 1);
    assert!(!retry.execution.as_ref().unwrap().queue_blocked);
    let cancelled = VerificationState::Cancelled;
    ledger.retire_orphans(&[]).unwrap();
    assert_eq!(ledger.get(head, &next).unwrap().unwrap().state, cancelled);
    assert_eq!(ledger.latest_base(head).unwrap().unwrap().base, next);
}

#[test]
fn atomic_placement_and_rollback_preserve_attempts_and_fence_late_writes() {
    let directory = tempfile::tempdir().unwrap();
    let ledger = Ledger::new(directory.path()).unwrap();
    let mut placement = placement();
    let head = &"a".repeat(40);
    let base = &"b".repeat(40);
    let native = ledger.reserve(head, base, Scope::Full).unwrap();
    ledger.attach(head, base, native.attempt, 7).unwrap();
    let active = ledger.place(placement.clone()).unwrap();
    assert_eq!(active.attempt, 2);
    assert!(
        ledger
            .finish(head, base, 1, 7, VerificationState::Verified, None)
            .is_err()
    );
    ledger.attach(head, base, 2, 11).unwrap();
    ledger.retire_orphans(&[]).unwrap();
    let current = ledger.get(head, base).unwrap().unwrap();
    ledger
        .finish_placement(
            &current,
            VerificationState::Verified,
            false,
            "accepted".into(),
        )
        .unwrap();
    let replay = ledger.place(placement.clone()).unwrap();
    assert_eq!(replay.state, VerificationState::Verified);
    assert_eq!(replay.pipeline_id, Some(11));
    assert!(!ledger.whole_proof(head, base).unwrap());
    placement.plan.generation = "9".repeat(64);
    let next = ledger.place(placement.clone()).unwrap();
    assert_eq!(next.attempt, 3);
    assert!(ledger.restore_native(head, base, 2).is_err());
    ledger
        .update_execution(head, base, 3, |run| {
            run.gitlab_requested = true;
            run.github_requested = true;
            run.github_run = Some(13);
        })
        .unwrap();
    ledger.attach(head, base, 3, 12).unwrap();
    let reference = placement.reference(3);
    assert!(
        !ledger
            .record_cancellation(&reference, &StopReport::Requested, None)
            .unwrap()
    );
    for ids in [vec![], vec![11]] {
        assert!(
            ledger
                .record_cancellation(&reference, &StopReport::Terminal(ids), None)
                .is_err()
        );
    }
    assert_eq!(
        ledger
            .get(head, base)
            .unwrap()
            .unwrap()
            .execution
            .unwrap()
            .cancellation,
        Some(Cancellation::Requested)
    );
    ledger.restore_native(head, base, 3).unwrap();
    let restored = Ledger::new(directory.path())
        .unwrap()
        .get(head, base)
        .unwrap()
        .unwrap();
    assert_eq!(restored.attempt, 4);
    assert!(restored.execution.is_none());
    let bytes = fs::read(directory.path().join("verification-ledger.json")).unwrap();
    let snapshot: Value = serde_json::from_slice(&bytes).unwrap();
    let retired = &snapshot["retired"];
    assert_eq!(retired[format!("{head}:{base}:1")]["pipeline_id"], 7);
    assert_eq!(retired[format!("{head}:{base}:2")]["state"], "verified");
    assert_eq!(
        retired[format!("{head}:{base}:3")]["execution"]["cancellation"],
        "requested"
    );
    let stopped = StopReport::Terminal(vec![12]);
    let hosted = |state| {
        ledger
            .record_cancellation(&reference, &stopped, Some(state))
            .unwrap()
    };
    assert!(!hosted(Cancellation::Requested));
    assert!(hosted(Cancellation::Observed));
    let data: Value = serde_json::from_slice(
        &fs::read(directory.path().join("verification-ledger.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(
        data["retired"][format!("{head}:{base}:3")]["state"],
        "cancelled"
    );
    let retired = ledger.entry_for_ref(&reference).unwrap().execution.unwrap();
    assert_eq!(retired.github_cancellation, Some(Cancellation::Observed));
    assert_eq!(retired.cancellation, Some(Cancellation::Observed));
}
