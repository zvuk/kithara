use std::fs;

use anyhow::{Context, Result, bail};
use base64::{Engine, engine::general_purpose::STANDARD};
use kithara_devtools::test::PR_TESTS_ENV;
use reqwest::{Method, Url};
use serde_json::Value;

use super::{
    super::{
        command::BridgeConfig,
        ledger::Repeat,
        model::{PipelineObservation, PullRequest, Scope, pipeline_observation},
    },
    http::{Api, Payload, paginated},
    sources::pull_request,
};
use crate::{
    ci::{partial, run::PipelineKind},
    consts,
};

pub(in crate::ci::bridge) struct Github {
    pub(super) config: BridgeConfig,
    api: Api,
    token: String,
}

impl Github {
    pub(in crate::ci::bridge) fn new(config: &BridgeConfig) -> Result<Self> {
        let token = read_secret(&config.github_token_file, "GitHub token")?;
        Ok(Self {
            config: config.clone(),
            api: Api::new()?,
            token,
        })
    }

    pub(in crate::ci::bridge) fn head(&self) -> Result<String> {
        let response = self.request(
            &Method::GET,
            &format!(
                "/repos/{}/git/ref/heads/{}",
                self.config.github_repo, self.config.github_branch
            ),
            None,
        )?;
        string_field(&response, &["object", "sha"], "GitHub branch SHA")
    }

    pub(in crate::ci::bridge) fn merged_pull_request(&self, sha: &str) -> Result<Option<u64>> {
        merged_pull_number(
            &self.config.github_repo,
            sha,
            &self.config.github_branch,
            |path| self.request(&Method::GET, path, None),
        )
    }

    pub(in crate::ci::bridge) fn open_pull_requests(&self) -> Result<Vec<PullRequest>> {
        const PAGE_SIZE: usize = 100;
        let mut page = 1;
        let mut result = Vec::new();
        loop {
            let response = self.request(
                &Method::GET,
                &format!(
                    "/repos/{}/pulls?state=open&base={}&per_page={PAGE_SIZE}&page={page}",
                    self.config.github_repo, self.config.github_branch
                ),
                None,
            )?;
            let pulls = response
                .as_array()
                .context("GitHub pull list response was not an array")?;
            for pull in pulls {
                let branch = pull
                    .pointer("/base/ref")
                    .and_then(Value::as_str)
                    .context("GitHub pull response has no base branch")?;
                if branch != self.config.github_branch {
                    continue;
                }
                result.push(pull_request(pull)?);
            }
            if pulls.len() < PAGE_SIZE {
                return Ok(result);
            }
            page += 1;
        }
    }

    /// Starts the `CI` workflow of the repository a pull request's head lives
    /// in, on its head branch. GitHub runs no fork workflow on an upstream
    /// pull request event, so a draft that turns ready would otherwise wait
    /// for its next push to run in full.
    pub(in crate::ci::bridge) fn dispatch_ci(&self, repository: &str, branch: &str) -> Result<()> {
        self.request(
            &Method::POST,
            &format!("/repos/{repository}/actions/workflows/ci.yml/dispatches"),
            Some(&serde_json::json!({ "ref": branch })),
        )
        .map(drop)
    }

    pub(in crate::ci::bridge) fn git_header(&self) -> String {
        let basic = STANDARD.encode(format!("x-access-token:{}", self.token));
        format!("Authorization: Basic {basic}")
    }

    pub(super) fn request(
        &self,
        method: &Method,
        path: &str,
        body: Option<&Value>,
    ) -> Result<Value> {
        let url = Url::parse(&format!("https://api.github.com{path}"))
            .with_context(|| format!("building GitHub API URL for {path}"))?;
        let payload = body.map(Payload::Json);
        self.api.request(
            method,
            &url,
            ("Authorization", &format!("Bearer {}", self.token)),
            payload.as_ref(),
        )
    }
}

pub(in crate::ci::bridge) struct Gitlab {
    pub(super) config: BridgeConfig,
    api: Api,
    token: String,
}

impl Gitlab {
    pub(in crate::ci::bridge) fn new(config: &BridgeConfig) -> Result<Self> {
        let token = read_secret(&config.gitlab_token_file, "GitLab token")?;
        Ok(Self {
            config: config.clone(),
            api: Api::new()?,
            token,
        })
    }

    pub(in crate::ci::bridge) fn head(&self) -> Result<String> {
        let response = self.request(
            &Method::GET,
            &format!("repository/branches/{}", self.config.gitlab_branch),
            None,
        )?;
        string_field(&response, &["commit", "id"], "GitLab branch SHA")
    }

    pub(in crate::ci::bridge) fn create_pipeline(
        &self,
        reference: &str,
        head_sha: &str,
        base_sha: &str,
        run: Run<'_>,
    ) -> Result<u64> {
        let form = pipeline_form(reference, head_sha, base_sha, run);
        let payload = Payload::Form(&form);
        let response = self.request(&Method::POST, "pipeline", Some(&payload))?;
        response["id"]
            .as_u64()
            .context("GitLab pipeline response has no numeric id")
    }

    pub(in crate::ci::bridge) fn verification_pipelines(
        &self,
        reference: &str,
        head_sha: &str,
        base_sha: &str,
    ) -> Result<Vec<u64>> {
        let mut url = self.project_url("pipelines")?;
        url.query_pairs_mut()
            .append_pair("ref", reference)
            .append_pair("per_page", "2");
        let response =
            self.api
                .request(&Method::GET, &url, ("PRIVATE-TOKEN", &self.token), None)?;
        let pipelines = response
            .as_array()
            .context("GitLab pipeline list response was not an array")?;
        let mut ids = Vec::with_capacity(pipelines.len());
        for pipeline in pipelines {
            let pipeline_ref = pipeline["ref"]
                .as_str()
                .context("GitLab pipeline list entry has no ref")?;
            if pipeline_ref != reference {
                bail!(
                    "GitLab pipeline query for {reference} returned unexpected ref {pipeline_ref}"
                );
            }
            let id = pipeline["id"]
                .as_u64()
                .context("GitLab pipeline list entry has no numeric id")?;
            let variables =
                self.request(&Method::GET, &format!("pipelines/{id}/variables"), None)?;
            verification_variables(&variables, head_sha, base_sha)?;
            ids.push(id);
        }
        Ok(ids)
    }

    pub(in crate::ci::bridge) fn default_branch_pipeline(&self, sha: &str) -> Result<Option<u64>> {
        let reference = &self.config.gitlab_branch;
        let mut url = self.project_url("pipelines")?;
        url.query_pairs_mut()
            .append_pair("ref", reference)
            .append_pair("sha", sha)
            .append_pair("source", "push")
            .append_pair("order_by", "id")
            .append_pair("sort", "desc")
            .append_pair("per_page", "1");
        let response =
            self.api
                .request(&Method::GET, &url, ("PRIVATE-TOKEN", &self.token), None)?;
        let pipelines = response
            .as_array()
            .context("GitLab pipeline list response was not an array")?;
        let Some(pipeline) = pipelines.first() else {
            return Ok(None);
        };
        let pipeline_ref = pipeline["ref"]
            .as_str()
            .context("GitLab pipeline list entry has no ref")?;
        let pipeline_sha = pipeline["sha"]
            .as_str()
            .context("GitLab pipeline list entry has no sha")?;
        if pipeline_ref != reference || pipeline_sha != sha {
            bail!(
                "GitLab pipeline query for {reference} at {sha} returned unexpected ref \
                 {pipeline_ref} at {pipeline_sha}"
            );
        }
        Ok(Some(
            pipeline["id"]
                .as_u64()
                .context("GitLab pipeline list entry has no numeric id")?,
        ))
    }

    /// Stop every run still holding a slot on `reference`.
    ///
    /// Deleting the branch does not stop its pipeline: a queued run keeps its
    /// place in the resource group after the ref it names is gone, and on a
    /// runner that takes one job at a time that slot is the whole cost. A
    /// finished pipeline refuses the cancel, so only the unfinished are asked.
    pub(in crate::ci::bridge) fn cancel_pipelines(&self, reference: &str) -> Result<()> {
        let mut url = self.project_url("pipelines")?;
        url.query_pairs_mut().append_pair("ref", reference);
        let response =
            self.api
                .request(&Method::GET, &url, ("PRIVATE-TOKEN", &self.token), None)?;
        let pipelines = response
            .as_array()
            .context("GitLab pipeline list response was not an array")?;
        for pipeline in pipelines {
            let status = pipeline["status"]
                .as_str()
                .context("GitLab pipeline list entry has no status")?;
            if finished(status) {
                continue;
            }
            let id = pipeline["id"]
                .as_u64()
                .context("GitLab pipeline list entry has no numeric id")?;
            self.request(&Method::POST, &format!("pipelines/{id}/cancel"), None)?;
        }
        Ok(())
    }

    pub(in crate::ci::bridge) fn pipeline_observation(
        &self,
        pipeline_id: u64,
        kind: PipelineKind,
    ) -> Result<PipelineObservation> {
        let parent = self.request(&Method::GET, &format!("pipelines/{pipeline_id}"), None)?;
        let parent_status = parent["status"]
            .as_str()
            .context("GitLab pipeline response has no status")?;
        if !finished(parent_status) {
            return Ok(PipelineObservation::Running);
        }
        if parent_status != "success" {
            return Ok(pipeline_observation(kind, parent_status, &[]));
        }
        let bridges = self.pipeline_bridges(pipeline_id)?;
        let children = bridges
            .iter()
            .map(|bridge| {
                (
                    bridge["name"].as_str().unwrap_or(""),
                    bridge
                        .pointer("/downstream_pipeline/status")
                        .and_then(Value::as_str),
                )
            })
            .collect::<Vec<_>>();
        Ok(pipeline_observation(kind, parent_status, &children))
    }

    pub(in crate::ci::bridge) fn ensure_issue(&self, title: &str, description: &str) -> Result<()> {
        let mut url = self.project_url("issues")?;
        url.query_pairs_mut()
            .append_pair("state", "opened")
            .append_pair("search", title);
        let issues = self
            .api
            .request(&Method::GET, &url, ("PRIVATE-TOKEN", &self.token), None)?;
        if issues
            .as_array()
            .into_iter()
            .flatten()
            .any(|issue| issue["title"].as_str() == Some(title))
        {
            return Ok(());
        }
        let form = vec![
            ("title".into(), title.into()),
            ("description".into(), description.into()),
            ("labels".into(), "ci-sync,incident".into()),
        ];
        let payload = Payload::Form(&form);
        self.request(&Method::POST, "issues", Some(&payload))?;
        Ok(())
    }

    pub(in crate::ci::bridge) fn project_variable(&self, key: &str) -> Result<Option<String>> {
        let url = self.project_url(&format!("variables/{key}"))?;
        let response =
            self.api
                .request_optional(&Method::GET, &url, ("PRIVATE-TOKEN", &self.token), None)?;
        parse_project_variable(response, key)
    }

    pub(in crate::ci::bridge) fn git_header(&self) -> String {
        let basic = STANDARD.encode(format!("{}:{}", self.config.gitlab_username, self.token));
        format!("Authorization: Basic {basic}")
    }

    pub(super) fn request(
        &self,
        method: &Method,
        path: &str,
        payload: Option<&Payload<'_>>,
    ) -> Result<Value> {
        let url = self.project_url(path)?;
        self.api
            .request(method, &url, ("PRIVATE-TOKEN", &self.token), payload)
    }

    fn project_url(&self, path: &str) -> Result<Url> {
        Url::parse(&format!(
            "{}/api/v4/projects/{}/{}",
            self.config.gitlab_origin(),
            self.config.gitlab_project_id,
            path.trim_start_matches('/')
        ))
        .with_context(|| format!("building GitLab project API URL for {path}"))
    }
}

/// What one verification run checks.
#[derive(Clone, Copy, Default)]
pub(in crate::ci::bridge) struct Run<'a> {
    pub(in crate::ci::bridge) scope: Scope,
    /// A draft's test block.
    pub(in crate::ci::bridge) pr_tests: Option<&'a str>,
    /// What an earlier run of the same head already answered for.
    pub(in crate::ci::bridge) repeat: Option<&'a Repeat>,
}

/// The form that starts a verification run. A draft says so, and the parent
/// pipeline dispatches it as a branch; its test block, when it has one, reaches
/// every job of the run as `KITHARA_PR_TESTS`. A full run that follows its
/// passed draft says so and hands down the draft's block, so the jobs that
/// draft ran whole are not created and its suites run less its scope. A repeat
/// of failed jobs names them, and no other job is created.
fn pipeline_form(
    reference: &str,
    head_sha: &str,
    base_sha: &str,
    run: Run<'_>,
) -> Vec<(String, String)> {
    let mut form = vec![
        ("ref".into(), reference.into()),
        ("variables[][key]".into(), "KITHARA_QUARANTINE_SHA".into()),
        ("variables[][value]".into(), head_sha.into()),
        (
            "variables[][key]".into(),
            "KITHARA_QUARANTINE_BASE_SHA".into(),
        ),
        ("variables[][value]".into(), base_sha.into()),
    ];
    let mut variable = |key: &str, value: &str| {
        form.push(("variables[][key]".into(), key.into()));
        form.push(("variables[][value]".into(), value.into()));
    };
    if run.scope == Scope::Draft {
        variable("KITHARA_QUARANTINE_DRAFT", "1");
        if let Some(block) = run.pr_tests {
            variable(PR_TESTS_ENV, block);
        }
    }
    match (run.scope, run.repeat) {
        (_, Some(Repeat::Failed { jobs, .. })) => {
            variable(consts::QUARANTINE_JOBS_ENV, &partial::pattern(jobs));
        }
        (Scope::Full, Some(Repeat::RestOfDraft { tests })) => {
            variable(consts::QUARANTINE_REUSED_ENV, "1");
            if let Some(block) = tests {
                variable(PR_TESTS_ENV, block);
            }
        }
        (_, None) | (Scope::Draft, Some(Repeat::RestOfDraft { .. })) => {}
    }
    form
}

fn read_secret(path: &std::path::Path, label: &str) -> Result<String> {
    let secret = fs::read_to_string(path)
        .with_context(|| format!("reading {label} {}", path.display()))?
        .trim()
        .to_string();
    if secret.is_empty() {
        bail!("{label} file is empty");
    }
    Ok(secret)
}

fn merged_pull_number(
    repository: &str,
    sha: &str,
    branch: &str,
    mut request: impl FnMut(&str) -> Result<Value>,
) -> Result<Option<u64>> {
    let pulls = paginated(
        |page| {
            request(&format!(
                "/repos/{repository}/pulls?state=closed&base={branch}&sort=updated&direction=desc&per_page=100&page={page}"
            ))
        },
        None,
    )
    .context("reading closed GitHub pull requests")?;
    Ok(pulls.iter().find_map(|pull| {
        let exact_commit = pull["merge_commit_sha"].as_str() == Some(sha);
        let merged = pull.get("merged_at").is_some_and(|value| !value.is_null());
        let exact_branch = pull.pointer("/base/ref").and_then(Value::as_str) == Some(branch);
        (exact_commit && merged && exact_branch)
            .then(|| pull.get("number").and_then(Value::as_u64))
            .flatten()
    }))
}

/// Whether a pipeline has reached a state it will not leave.
///
/// A pipeline outside this set is still holding its place in the resource
/// group, which is what both the observation and the cancel ask about.
fn finished(status: &str) -> bool {
    matches!(
        status,
        "success" | "failed" | "canceled" | "skipped" | "manual"
    )
}

fn verification_variables(value: &Value, head_sha: &str, base_sha: &str) -> Result<()> {
    let variables = value
        .as_array()
        .context("GitLab pipeline variables response was not an array")?;
    require_variable(variables, "KITHARA_QUARANTINE_SHA", head_sha)?;
    require_variable(variables, "KITHARA_QUARANTINE_BASE_SHA", base_sha)
}

fn require_variable(variables: &[Value], key: &str, expected: &str) -> Result<()> {
    let values = variables
        .iter()
        .filter(|variable| variable["key"].as_str() == Some(key))
        .map(|variable| variable["value"].as_str())
        .collect::<Vec<_>>();
    match values.as_slice() {
        [Some(value)] if *value == expected => Ok(()),
        [Some(value)] => {
            bail!("GitLab pipeline variable {key} is {value:?}, expected {expected:?}")
        }
        [None] => bail!("GitLab pipeline variable {key} has no string value"),
        _ => bail!(
            "GitLab pipeline must have exactly one {key} variable; observed {}",
            values.len()
        ),
    }
}

pub(super) fn string_field(value: &Value, path: &[&str], label: &str) -> Result<String> {
    let mut current = value;
    for part in path {
        current = current
            .get(part)
            .with_context(|| format!("{label} response is missing {part}"))?;
    }
    current
        .as_str()
        .map(str::to_string)
        .with_context(|| format!("{label} is not a string"))
}

fn parse_project_variable(response: Option<Value>, key: &str) -> Result<Option<String>> {
    response
        .map(|value| {
            string_field(
                &value,
                &["value"],
                &format!("GitLab project variable {key}"),
            )
        })
        .transpose()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn merged_provenance_requires_the_exact_commit_and_base() {
        let expected = "0123456789abcdef0123456789abcdef01234567";
        let pulls = json!([
            {
                "number": 1,
                "merged_at": "2026-08-13T00:00:00Z",
                "merge_commit_sha": "89abcdef0123456789abcdef0123456789abcdef",
                "base": {"ref": "main"}
            },
            {
                "number": 2,
                "merged_at": "2026-08-13T00:00:00Z",
                "merge_commit_sha": expected,
                "base": {"ref": "other"}
            },
            {
                "number": 3,
                "merged_at": "2026-08-13T00:00:00Z",
                "merge_commit_sha": expected,
                "base": {"ref": "main"}
            }
        ]);

        assert_eq!(
            merged_pull_number("owner/repo", expected, "main", |_| Ok(pulls.clone())).unwrap(),
            Some(3)
        );
    }

    #[test]
    fn merged_provenance_does_not_depend_on_the_commit_reverse_index() -> Result<()> {
        let expected = "0123456789abcdef0123456789abcdef01234567";
        let closed_path = "/repos/owner/repo/pulls?state=closed&base=main&sort=updated&direction=desc&per_page=100&page=1";
        let mut requested = Vec::new();
        let number = merged_pull_number("owner/repo", expected, "main", |path| {
            requested.push(path.to_owned());
            if path == format!("/repos/owner/repo/commits/{expected}/pulls") {
                Ok(json!([]))
            } else if path == closed_path {
                Ok(json!([{
                    "number": 776,
                    "merged_at": "2026-10-29T05:37:38Z",
                    "merge_commit_sha": expected,
                    "base": {"ref": "main"}
                }]))
            } else {
                bail!("unexpected GitHub request: {path}")
            }
        })?;

        assert_eq!(number, Some(776));
        assert_eq!(requested, [closed_path.to_owned()]);
        Ok(())
    }

    #[test]
    fn merged_provenance_is_found_on_a_later_closed_pull_page() -> Result<()> {
        let expected = "0123456789abcdef0123456789abcdef01234567";
        let mut requested = Vec::new();
        let number = merged_pull_number("owner/repo", expected, "main", |path| {
            requested.push(path.to_owned());
            if path.ends_with("&page=1") {
                Ok(json!(
                    (1..=100)
                        .map(|number| json!({"number": number, "merged_at": null}))
                        .collect::<Vec<_>>()
                ))
            } else if path.ends_with("&page=2") {
                Ok(json!([{
                    "number": 776,
                    "merged_at": "2026-10-29T05:37:38Z",
                    "merge_commit_sha": expected,
                    "base": {"ref": "main"}
                }]))
            } else {
                bail!("unexpected GitHub request: {path}")
            }
        })?;

        assert_eq!(number, Some(776));
        assert_eq!(requested.len(), 2);
        assert!(requested[0].ends_with("&page=1"));
        assert!(requested[1].ends_with("&page=2"));
        Ok(())
    }

    #[test]
    fn merged_provenance_preserves_later_page_errors() {
        for malformed in [false, true] {
            let mut requested = Vec::new();
            let result = merged_pull_number("owner/repo", "expected", "main", |path| {
                requested.push(path.to_owned());
                if path.ends_with("&page=1") {
                    Ok(json!(
                        (1..=100)
                            .map(|number| json!({"number": number, "merged_at": null}))
                            .collect::<Vec<_>>()
                    ))
                } else if malformed {
                    Ok(json!({"message": "not a pull list"}))
                } else {
                    bail!("second page unavailable")
                }
            });

            let error = format!("{:#}", result.unwrap_err());
            assert!(error.contains(if malformed {
                "API page was not an array"
            } else {
                "second page unavailable"
            }));
            assert_eq!(requested.len(), 2);
        }
    }

    #[test]
    fn merged_provenance_rejects_missing_and_invalid_proof() -> Result<()> {
        let expected = "0123456789abcdef0123456789abcdef01234567";
        let valid = json!({
            "number": 776,
            "merged_at": "2026-10-29T05:37:38Z",
            "merge_commit_sha": expected,
            "base": {"ref": "main"}
        });
        let mut unmerged = valid.clone();
        unmerged["merged_at"] = Value::Null;
        let mut wrong_commit = valid.clone();
        wrong_commit["merge_commit_sha"] = json!("another commit");
        let mut wrong_branch = valid.clone();
        wrong_branch["base"]["ref"] = json!("other");
        let mut invalid_number = valid.clone();
        invalid_number["number"] = json!("776");
        let mut missing_number = valid;
        missing_number.as_object_mut().unwrap().remove("number");

        for pulls in [
            json!([]),
            json!([unmerged]),
            json!([wrong_commit]),
            json!([wrong_branch]),
            json!([invalid_number]),
            json!([missing_number]),
        ] {
            assert_eq!(
                merged_pull_number("owner/repo", expected, "main", |_| Ok(pulls.clone()))?,
                None,
                "invalid proof: {pulls}"
            );
        }
        Ok(())
    }

    #[test]
    fn pull_head_is_taken_from_the_api_response_exactly() {
        let head = "0123456789abcdef0123456789abcdef01234567";
        assert_eq!(
            pull_request(&json!({
                "number": 427,
                "draft": false,
                "head": {"sha": head, "ref": "feature", "repo": {"full_name": "octocat/kithara"}},
                "user": {"login": "octocat"}
            }))
            .unwrap(),
            PullRequest {
                number: 427,
                head_sha: head.into(),
                head_repository: Some("octocat/kithara".into()),
                head_branch: "feature".into(),
                scope: Scope::Full,
                author: "octocat".into(),
                tests: Ok(None),
            }
        );
    }

    #[test]
    fn a_draft_pull_request_is_verified_as_a_draft() {
        let pull = pull_request(&json!({
            "number": 427,
            "draft": true,
            "head": {"sha": "0123456789abcdef0123456789abcdef01234567", "ref": "feature"},
            "user": {"login": "octocat"}
        }))
        .unwrap();

        assert_eq!(pull.scope, Scope::Draft);
        assert_eq!(pull.head_repository, None);
        assert!(
            pull_request(&json!({
                "number": 427,
                "head": {"sha": "0123456789abcdef0123456789abcdef01234567", "ref": "feature"},
                "user": {"login": "octocat"}
            }))
            .is_err()
        );
    }

    #[test]
    fn a_deleted_fork_does_not_stop_other_pull_requests_from_being_observed() {
        let pull = pull_request(&json!({
            "number": 427,
            "draft": false,
            "head": {"sha": "a".repeat(40), "ref": "feature", "repo": null},
            "user": {"login": "octocat"}
        }))
        .unwrap();
        assert_eq!(pull.head_repository, None);
        assert_eq!(pull.head_branch, "feature");
    }

    #[test]
    fn a_description_test_block_is_read_and_a_second_one_is_an_error() {
        let pull = |body: &str| {
            pull_request(&json!({
                "number": 427,
                "draft": true,
                "body": body,
                "head": {"sha": "a".repeat(40), "ref": "feature"},
                "user": {"login": "octocat"}
            }))
            .unwrap()
            .tests
        };

        assert_eq!(
            pull("Text\n```kithara-tests\npackages = [\"a\"]\n```\n"),
            Ok(Some("packages = [\"a\"]".to_owned()))
        );
        assert!(pull("```kithara-tests\n```\n```kithara-tests\n```\n").is_err());
    }

    #[test]
    fn a_draft_run_carries_its_test_block() {
        let form = pipeline_form(
            "ref",
            "head",
            "base",
            Run {
                scope: Scope::Draft,
                pr_tests: Some("filter = \"x\""),
                ..Run::default()
            },
        );
        let keys: Vec<&str> = form.iter().map(|(_, value)| value.as_str()).collect();

        assert!(
            keys.windows(2)
                .any(|pair| pair == ["KITHARA_PR_TESTS", "filter = \"x\""])
        );
        assert!(
            !pipeline_form(
                "ref",
                "head",
                "base",
                Run {
                    pr_tests: Some("filter = \"x\""),
                    ..Run::default()
                }
            )
            .iter()
            .any(|(_, value)| value == "KITHARA_PR_TESTS")
        );
    }

    #[test]
    fn a_draft_run_is_marked_for_the_dispatcher() {
        assert_eq!(
            pipeline_form(
                "ref",
                "head",
                "base",
                Run {
                    scope: Scope::Draft,
                    ..Run::default()
                }
            )
            .iter()
            .filter(|(key, _)| key == "variables[][key]")
            .map(|(_, value)| value.as_str())
            .collect::<Vec<_>>(),
            [
                "KITHARA_QUARANTINE_SHA",
                "KITHARA_QUARANTINE_BASE_SHA",
                "KITHARA_QUARANTINE_DRAFT"
            ]
        );
        assert!(
            !pipeline_form("ref", "head", "base", Run::default())
                .iter()
                .any(|(_, value)| value == "KITHARA_QUARANTINE_DRAFT")
        );
    }

    #[test]
    fn only_a_full_run_names_what_an_earlier_run_answered_for() {
        let variables = |run| {
            pipeline_form("ref", "head", "base", run)[1..]
                .chunks(2)
                .map(|pair| (pair[0].1.clone(), pair[1].1.clone()))
                .collect::<Vec<_>>()
        };
        let named = |key: &str, value: &str| (key.to_owned(), value.to_owned());
        let rest = Repeat::RestOfDraft {
            tests: Some("filter = \"x\"".into()),
        };
        let failed = Repeat::Failed {
            from: "head:old".into(),
            jobs: vec!["apple:test".into(), "verdict".into()],
        };

        assert_eq!(
            variables(Run {
                repeat: Some(&rest),
                ..Run::default()
            }),
            [
                named("KITHARA_QUARANTINE_SHA", "head"),
                named("KITHARA_QUARANTINE_BASE_SHA", "base"),
                named("KITHARA_QUARANTINE_REUSED", "1"),
                named("KITHARA_PR_TESTS", "filter = \"x\""),
            ]
        );
        assert_eq!(
            variables(Run {
                repeat: Some(&failed),
                ..Run::default()
            }),
            [
                named("KITHARA_QUARANTINE_SHA", "head"),
                named("KITHARA_QUARANTINE_BASE_SHA", "base"),
                named("KITHARA_QUARANTINE_JOBS", "/^(apple:test|verdict)$/"),
            ]
        );
        assert_eq!(
            variables(Run {
                scope: Scope::Draft,
                repeat: Some(&rest),
                ..Run::default()
            }),
            [
                named("KITHARA_QUARANTINE_SHA", "head"),
                named("KITHARA_QUARANTINE_BASE_SHA", "base"),
                named("KITHARA_QUARANTINE_DRAFT", "1"),
            ],
            "a draft leaves nothing out"
        );
        assert_eq!(
            variables(Run {
                scope: Scope::Draft,
                repeat: Some(&failed),
                ..Run::default()
            }),
            [
                named("KITHARA_QUARANTINE_SHA", "head"),
                named("KITHARA_QUARANTINE_BASE_SHA", "base"),
                named("KITHARA_QUARANTINE_DRAFT", "1"),
                named("KITHARA_QUARANTINE_JOBS", "/^(apple:test|verdict)$/"),
            ],
            "a stopped draft runs again only what it had not passed"
        );
    }

    #[test]
    fn recovery_requires_exact_head_and_base_variables() {
        let variables = json!([
            {"key": "KITHARA_QUARANTINE_SHA", "value": "head"},
            {"key": "KITHARA_QUARANTINE_BASE_SHA", "value": "base"}
        ]);
        verification_variables(&variables, "head", "base").unwrap();
        assert!(verification_variables(&variables, "other", "base").is_err());
        assert!(verification_variables(&json!([]), "head", "base").is_err());
    }

    #[test]
    fn project_variable_parsing_handles_missing_valid_and_malformed_responses() {
        assert_eq!(
            parse_project_variable(None, "TRUSTED_AUTHOR_LIST").unwrap(),
            None
        );
        assert_eq!(
            parse_project_variable(
                Some(json!({"key": "TRUSTED_AUTHOR_LIST", "value": "alice, bob"})),
                "TRUSTED_AUTHOR_LIST"
            )
            .unwrap(),
            Some("alice, bob".to_owned())
        );
        assert!(
            parse_project_variable(
                Some(json!({"key": "TRUSTED_AUTHOR_LIST"})),
                "TRUSTED_AUTHOR_LIST"
            )
            .is_err()
        );
        assert!(
            parse_project_variable(
                Some(json!({"key": "TRUSTED_AUTHOR_LIST", "value": 42})),
                "TRUSTED_AUTHOR_LIST"
            )
            .is_err()
        );
    }

    #[test]
    fn project_variable_url_targets_project_variables_endpoint() {
        let directory = tempfile::tempdir().unwrap();
        let token = directory.path().join("gitlab.token");
        fs::write(&token, "token\n").unwrap();
        let config = BridgeConfig {
            github_repo: "owner/repo".into(),
            github_token_file: token.clone(),
            gitlab_url: "https://gitlab.example/".parse().unwrap(),
            gitlab_project_id: 42,
            gitlab_project_path: "group/repo".into(),
            gitlab_username: "sync".into(),
            gitlab_token_file: token,
            github_branch: "main".into(),
            gitlab_branch: "develop".into(),
            state_dir: directory.path().to_path_buf(),
            trusted_authors: Vec::new(),
        };
        let gitlab = Gitlab::new(&config).unwrap();
        let url = gitlab.project_url("variables/TRUSTED_AUTHOR_LIST").unwrap();
        assert_eq!(
            url.as_str(),
            "https://gitlab.example/api/v4/projects/42/variables/TRUSTED_AUTHOR_LIST"
        );
    }
}
