use std::{
    collections::{BTreeMap, BTreeSet},
    num::NonZeroU64,
};

use anyhow::{Context, Result};
use serde_json::Value;
use sha2::{Digest as _, Sha256};

use super::{github, gitlab};
use crate::ci::bridge::{
    api::{Github, Gitlab},
    ledger::Repeat,
    model::{CheckStatus, PullRequest, Scope},
    placement::Placement,
};

pub(super) struct Snapshot {
    pub(super) evidence: Option<Evidence>,
    pub(super) statuses: Vec<CheckStatus>,
    pub(super) complete: bool,
    pub(super) target_url: Option<String>,
}

pub(super) enum Evidence {
    Changing,
    Github {
        run: Value,
        jobs: Vec<Value>,
    },
    Gitlab {
        parent: Value,
        controls: Vec<Value>,
        child: Option<Value>,
        jobs: Vec<Value>,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(in crate::ci::bridge) enum GitlabTarget {
    Untrusted,
    Pending,
    Pipeline(u64),
}

pub(in crate::ci::bridge) struct PullTarget<'a> {
    pub(in crate::ci::bridge) gitlab: GitlabTarget,
    pub(in crate::ci::bridge) scope: Scope,
    pub(in crate::ci::bridge) repeat: Option<&'a Repeat>,
    pub(in crate::ci::bridge) placement: Option<&'a Placement>,
}

/// What GitHub CI reports on a pull request's head, read once a tick for both
/// the verification and the checks it publishes.
pub(in crate::ci::bridge) struct SourceCi(Result<Snapshot>);

impl SourceCi {
    pub(in crate::ci::bridge) fn observe(github: &Github, pull: &PullRequest) -> Self {
        Self(github::observe(github, pull))
    }

    /// Whether the finished GitHub CI of the head is red. A run still going or
    /// one that could not be read says nothing yet.
    pub(in crate::ci::bridge) fn failed(&self) -> bool {
        self.0.as_ref().is_ok_and(|snapshot| {
            snapshot
                .statuses
                .iter()
                .any(|status| status.context == "kithara/github-ci" && status.state == "failure")
        })
    }
}

pub(in crate::ci::bridge) fn report_pull(
    github: &Github,
    gitlab: &Gitlab,
    pull: &PullRequest,
    source: SourceCi,
    target: PullTarget<'_>,
) -> Result<()> {
    let latest = match github.latest_statuses(&pull.head_sha) {
        Ok(latest) => latest,
        Err(error) => {
            if target.gitlab == GitlabTarget::Untrusted {
                let mut pending = native_retirements(&BTreeMap::new(), &target);
                if target.placement.is_none() {
                    pending.extend(
                        ["kithara/ci", crate::consts::STATUS_CONTEXT]
                            .map(|name| check(name, "pending", "No trusted owner", None)),
                    );
                }
                github.report_checks(&pull.head_sha, &pending, &BTreeMap::new())?;
            }
            let statuses = [
                check(
                    "kithara/github-ci",
                    "error",
                    "Unable to read current PR statuses",
                    None,
                ),
                check(
                    "GitLab / pipeline",
                    "error",
                    "Unable to read current PR statuses",
                    None,
                ),
            ];
            github.report_checks(&pull.head_sha, &statuses, &BTreeMap::new())?;
            return Err(error);
        }
    };
    let verification = gitlab::observe(gitlab, target.gitlab, target.scope, target.repeat);
    let statuses = pull_statuses(&latest, &target, source, verification);
    github.report_checks(&pull.head_sha, &statuses, &latest)
}

fn pull_statuses(
    latest: &BTreeMap<String, Value>,
    target: &PullTarget<'_>,
    source: SourceCi,
    verification: Result<Snapshot>,
) -> Vec<CheckStatus> {
    let sources = [
        ("GitHub / ", "kithara/github-ci", source.0),
        ("GitLab / ", "GitLab / pipeline", verification),
    ];
    let mut statuses = native_retirements(latest, target);
    for (prefix, summary, observed) in sources {
        statuses.extend(project_source(prefix, summary, observed, latest));
    }
    statuses
}

fn native_retirements(
    latest: &BTreeMap<String, Value>,
    target: &PullTarget<'_>,
) -> Vec<CheckStatus> {
    let mut statuses = Vec::new();
    if let Some(placement) = target.placement {
        statuses.push(check("kithara/ci", "pending", "No trusted owner", None));
        statuses.extend(placement.plan.checks.keys().map(|id| {
            check(
                format!("kithara/check/{id}"),
                "pending",
                "No trusted owner",
                None,
            )
        }));
    }
    super::planned::retire_missing(&mut statuses, latest);
    let verdict = crate::consts::STATUS_CONTEXT;
    if target.gitlab == GitlabTarget::Untrusted
        && (target.placement.is_some()
            || latest.get(verdict).is_some_and(|s| s["state"] == "success"))
    {
        statuses.push(check(verdict, "pending", "No trusted owner", None));
    }
    statuses
}

pub(super) fn project_source(
    prefix: &str,
    summary: &str,
    observed: Result<Snapshot>,
    latest: &BTreeMap<String, Value>,
) -> Vec<CheckStatus> {
    let mut snapshot = match observed {
        Ok(snapshot) => snapshot,
        Err(error) => {
            tracing::warn!(source = prefix, error = %format_args!("{error:#}"), "reading PR checks failed");
            Snapshot {
                evidence: None,
                statuses: vec![check(
                    summary,
                    "error",
                    "Unable to read source CI; bridge will retry",
                    None,
                )],
                complete: false,
                target_url: None,
            }
        }
    };
    reset_missing(&mut snapshot, prefix, latest);
    if prefix == "GitLab / "
        && snapshot
            .statuses
            .iter()
            .any(|status| status.state == "pending")
        && let Some(status) = snapshot
            .statuses
            .iter_mut()
            .find(|status| status.context == summary)
        && status.state == "success"
    {
        status.state = "pending";
        status.description = "Required GitLab execution evidence is incomplete".into();
    }
    snapshot.statuses
}

pub(in crate::ci::bridge) fn review_size(lines: &Result<(u64, NonZeroU64)>) -> CheckStatus {
    lines.as_ref().map_or_else(
        |_| {
            check(
                "kithara/pr-size",
                "error",
                "Unable to read review policy or measure PR review lines",
                None,
            )
        },
        |(lines, limit)| {
            check(
                "kithara/pr-size",
                if *lines <= limit.get() {
                    "success"
                } else {
                    "failure"
                },
                format!(
                    "{lines}/{limit} added review lines; deletions and unchanged moves excluded"
                ),
                None,
            )
        },
    )
}

pub(super) fn check(
    context: impl Into<String>,
    state: &'static str,
    description: impl Into<String>,
    target_url: Option<&str>,
) -> CheckStatus {
    CheckStatus {
        context: context.into(),
        state,
        description: description.into(),
        target_url: target_url.map(str::to_owned),
    }
}

fn reset_missing(snapshot: &mut Snapshot, prefix: &str, latest: &BTreeMap<String, Value>) {
    let current = snapshot
        .statuses
        .iter()
        .map(|status| status.context.clone())
        .collect::<BTreeSet<_>>();
    let (state, description) = if snapshot.complete {
        ("success", "Not scheduled in the current CI run")
    } else {
        (
            "pending",
            "Waiting for the current CI run to schedule this check",
        )
    };
    snapshot.statuses.extend(
        latest
            .keys()
            .filter(|context| context.starts_with(prefix) && !current.contains(*context))
            .map(|context| check(context, state, description, snapshot.target_url.as_deref())),
    );
}

pub(super) fn job_contexts<'a>(host: &str, jobs: &'a [Value]) -> Result<Vec<(String, &'a Value)>> {
    let names = jobs
        .iter()
        .map(|job| job["name"].as_str().context("CI job has no name"))
        .collect::<Result<Vec<_>>>()?;
    Ok(check_contexts(host, &names).into_iter().zip(jobs).collect())
}

pub(super) fn check_contexts(host: &str, names: &[&str]) -> Vec<String> {
    names
        .iter()
        .map(|name| check_context(host, name, name.as_bytes()))
        .collect()
}

pub(super) fn check_context(host: &str, label: &str, identity: &[u8]) -> String {
    let context = format!("{host} / {}", job_label(label));
    let digest = Sha256::digest(identity);
    format!(
        "{} [{}]",
        context.chars().take(80).collect::<String>(),
        hex::encode(&digest[..8])
    )
}

fn job_label(name: &str) -> String {
    match (name.split_once(" / "), name.rsplit_once(" / ")) {
        (Some((first, _)), Some((_, last))) => format!("{first} / {last}"),
        _ => name.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use anyhow::anyhow;
    use serde_json::json;

    use super::*;

    #[test]
    fn native_retirement_precedes_every_raw_mirror() {
        let verdict = crate::consts::STATUS_CONTEXT;
        let native = ["kithara/ci", "kithara/check/lint", verdict];
        let latest = BTreeMap::from(native.map(|name| (name.into(), json!({"state":"success"}))));
        let target = PullTarget {
            gitlab: GitlabTarget::Untrusted,
            scope: Scope::Full,
            repeat: None,
            placement: None,
        };
        let raw = |name: &str| {
            Ok(Snapshot {
                evidence: None,
                statuses: vec![check(name, "failure", "failed", None)],
                complete: true,
                target_url: None,
            })
        };
        let source = SourceCi(raw("GitHub / raw"));
        let statuses = pull_statuses(&latest, &target, source, raw("GitLab / raw"));
        let actual = statuses.iter().map(|s| (s.context.as_str(), s.state));
        let expected = native
            .into_iter()
            .map(|name| (name, "pending"))
            .chain([("GitHub / raw", "failure"), ("GitLab / raw", "failure")]);
        assert!(actual.eq(expected));
    }

    #[test]
    fn only_a_finished_red_github_ci_holds_the_verification() {
        let source = |state| {
            SourceCi(Ok(Snapshot {
                evidence: None,
                statuses: vec![check("kithara/github-ci", state, "", None)],
                complete: state != "pending",
                target_url: None,
            }))
        };
        assert!(source("failure").failed());
        assert!(!source("pending").failed());
        assert!(!source("success").failed());
        assert!(!SourceCi(Err(anyhow!("unreadable"))).failed());
    }

    #[test]
    fn source_read_errors_log_the_transport_cause_and_remain_errors() {
        let log = tempfile::NamedTempFile::new().unwrap();
        let subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_writer(log.reopen().unwrap())
            .finish();
        let statuses = tracing::subscriber::with_default(subscriber, || {
            project_source(
                "GitHub / ",
                "kithara/github-ci",
                Err(anyhow!("connection closed before response headers")
                    .context("GET https://api.github.com/repos/owner/repo/actions/runs failed")),
                &BTreeMap::new(),
            )
        });
        let warning = std::fs::read_to_string(log.path()).unwrap();
        assert!(warning.contains("reading PR checks failed"));
        assert!(warning.contains("GET https://api.github.com/"));
        assert!(warning.contains("connection closed before response headers"));
        assert_eq!(statuses.len(), 1);
        assert_eq!(statuses[0].context, "kithara/github-ci");
        assert_eq!(statuses[0].state, "error");
    }

    #[test]
    fn review_limit_uses_the_configured_boundary() {
        for (lines, limit, state) in [
            (7, 7, "success"),
            (8, 7, "failure"),
            (8, 9, "success"),
            (0, 7, "success"),
            (5000, 5000, "success"),
            (5001, 5000, "failure"),
        ] {
            let status = review_size(&Ok((lines, NonZeroU64::new(limit).unwrap())));
            assert_eq!(status.state, state, "{lines}/{limit}");
            assert!(status.description.starts_with(&format!("{lines}/{limit} ")));
        }
        assert_eq!(
            review_size(&Err(anyhow!("missing merge base"))).state,
            "error"
        );
        assert_eq!(
            review_size(&Ok((0, NonZeroU64::new(7).unwrap()))).context,
            "kithara/pr-size"
        );
    }

    #[test]
    fn a_source_error_replaces_old_green_without_masking_the_other_host() {
        let latest = BTreeMap::from([
            ("GitHub / lint".into(), json!({"state":"success"})),
            ("GitLab / apple:test".into(), json!({"state":"success"})),
        ]);
        for (failed_prefix, failed_summary, healthy_prefix, healthy_summary) in [
            (
                "GitHub / ",
                "kithara/github-ci",
                "GitLab / ",
                "GitLab / pipeline",
            ),
            (
                "GitLab / ",
                "GitLab / pipeline",
                "GitHub / ",
                "kithara/github-ci",
            ),
        ] {
            let failed = project_source(
                failed_prefix,
                failed_summary,
                Err(anyhow!("source unavailable")),
                &latest,
            );
            assert!(
                failed
                    .iter()
                    .any(|status| status.context == failed_summary && status.state == "error")
            );
            assert!(
                failed
                    .iter()
                    .filter(|status| status.context.starts_with(failed_prefix))
                    .all(|status| status.state != "success")
            );
            let healthy = project_source(
                healthy_prefix,
                healthy_summary,
                Ok(Snapshot {
                    evidence: None,
                    statuses: vec![
                        check(healthy_summary, "success", "passed", None),
                        check(
                            latest
                                .keys()
                                .find(|context| context.starts_with(healthy_prefix))
                                .unwrap(),
                            "success",
                            "success",
                            None,
                        ),
                    ],
                    complete: true,
                    target_url: None,
                }),
                &latest,
            );
            assert!(
                healthy
                    .iter()
                    .any(|status| status.context == healthy_summary && status.state == "success")
            );
        }
    }

    #[test]
    fn missing_checks_are_cleared_when_complete_and_pending_during_reruns_or_errors() {
        let latest = BTreeMap::from([
            ("GitHub / old".into(), json!({"state": "success"})),
            ("GitLab / keep".into(), json!({"state": "failure"})),
        ]);
        let mut snapshot = Snapshot {
            evidence: None,
            statuses: Vec::new(),
            complete: false,
            target_url: None,
        };
        reset_missing(&mut snapshot, "GitHub / ", &latest);
        assert_eq!(snapshot.statuses.len(), 1);
        assert_eq!(snapshot.statuses[0].state, "pending");
        snapshot.statuses.clear();
        snapshot.complete = true;
        reset_missing(&mut snapshot, "GitHub / ", &latest);
        assert_eq!(snapshot.statuses[0].state, "success");
        assert!(snapshot.statuses[0].description.contains("Not scheduled"));
        snapshot.statuses.clear();
        snapshot.complete = false;
        reset_missing(&mut snapshot, "GitLab / ", &latest);
        assert_eq!(snapshot.statuses.len(), 1);
        assert_eq!(snapshot.statuses[0].context, "GitLab / keep");
        assert_eq!(snapshot.statuses[0].state, "pending");
        snapshot.statuses.clear();
        snapshot.complete = true;
        reset_missing(&mut snapshot, "GitLab / ", &latest);
        assert_eq!(snapshot.statuses[0].state, "success");
        assert!(snapshot.statuses[0].description.contains("Not scheduled"));

        let retired = check_context("GitLab", "unit:draft", b"unit:draft");
        let current = check_context("GitLab", "unit:full", b"unit:full");
        let latest = BTreeMap::from([
            (retired.clone(), json!({"state": "failure"})),
            ("GitLab / unit:keep".into(), json!({"state": "failure"})),
        ]);
        let current_run = |complete, pending_retry: bool| {
            let mut statuses = vec![
                check("GitLab / pipeline", "success", "passed", None),
                check(current.clone(), "success", "success", None),
            ];
            if pending_retry {
                statuses.push(check(
                    "GitLab / unit:retry",
                    "pending",
                    "Required job has no successful execution evidence",
                    None,
                ));
            }
            Snapshot {
                evidence: None,
                statuses,
                complete,
                target_url: None,
            }
        };
        let statuses = project_source(
            "GitLab / ",
            "GitLab / pipeline",
            Ok(current_run(true, false)),
            &latest,
        );
        for context in [retired.as_str(), "GitLab / unit:keep"] {
            assert!(statuses.iter().any(|status| {
                status.context == context
                    && status.state == "success"
                    && status.description.contains("Not scheduled")
            }));
        }
        assert!(
            statuses
                .iter()
                .any(|status| status.context == "GitLab / pipeline" && status.state == "success")
        );

        let pending = project_source(
            "GitLab / ",
            "GitLab / pipeline",
            Ok(current_run(false, true)),
            &latest,
        );
        for context in [
            retired.as_str(),
            "GitLab / unit:keep",
            "GitLab / unit:retry",
            "GitLab / pipeline",
        ] {
            assert!(
                pending
                    .iter()
                    .any(|status| status.context == context && status.state == "pending")
            );
        }

        let unavailable_prior = project_source(
            "GitLab / ",
            "GitLab / pipeline",
            Ok(current_run(false, false)),
            &latest,
        );
        assert!(unavailable_prior.iter().any(|status| {
            status.context == retired
                && status.state == "pending"
                && !status.description.contains("Not scheduled")
        }));
    }

    #[test]
    fn long_matrix_names_stay_readable_and_collisions_stay_distinct() {
        let jobs = json!([
            {"name": format!("Gate / lane ({}) / linux-lint", "args".repeat(100))},
            {"name": "Gate / lane (one) / tests"},
            {"name": "Gate / lane (two) / tests"},
            {"name": "x".repeat(200)}
        ]);
        let contexts = job_contexts("GitHub", jobs.as_array().unwrap()).unwrap();
        assert!(contexts[0].0.starts_with("GitHub / Gate / linux-lint ["));
        assert_ne!(contexts[1].0, contexts[2].0);
        assert!(
            contexts
                .iter()
                .all(|(context, _)| context.chars().count() <= 100)
        );
    }

    #[test]
    fn context_identities_survive_suffix_lookalikes_and_case_insensitive_publication() {
        let long = format!("status: {}", "a".repeat(90));
        let lookalike = format!("status: {} [fd420d32c3430a63]", "a".repeat(63));
        let contexts = check_contexts("GitHub", &[&long, &lookalike, "lint", "Lint"]);
        assert_eq!(
            contexts
                .iter()
                .map(|name| name.to_lowercase())
                .collect::<BTreeSet<_>>()
                .len(),
            4
        );
        assert!(
            contexts
                .iter()
                .all(|context| context.chars().count() <= 100)
        );
    }
}
