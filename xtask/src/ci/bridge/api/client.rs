use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
};

use anyhow::{Context, Result, bail, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use kithara_devtools::test::PR_TESTS_ENV;
use reqwest::{Method, Url};
use serde_json::Value;
use tracing::warn;

use super::{
    super::{
        command::BridgeConfig,
        ledger::{LedgerEntry, Repeat},
        model::{
            PipelineObservation, PullRequest, Scope, dispatcher, pipeline_finished,
            pipeline_observation, simple_repository, validate_sha,
        },
        placement::{Cancellation, Execution, Placement, StopReport},
    },
    http::{Api, Payload, dispatch_rejection, paginated},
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
    pub(in crate::ci::bridge) const CI_WORKFLOW_PATH: &'static str = ".github/workflows/ci.yml";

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

    /// Dispatches `CI` on `branch` only while it matches `expected_sha`;
    /// cancels active mismatched runs.
    pub(in crate::ci::bridge) fn dispatch_ci(
        &self,
        repository: &str,
        branch: &str,
        expected_sha: &str,
    ) -> Result<()> {
        dispatch_verified_ci(
            DispatchTarget {
                repository,
                branch,
                expected_sha,
            },
            || self.branch_head(repository, branch),
            |payload| {
                if !simple_repository(repository) || !safe_branch_path(branch) {
                    bail!("invalid GitHub workflow dispatch target {repository}:{branch}");
                }
                self.request(
                    &Method::POST,
                    &format!("/repos/{repository}/actions/workflows/ci.yml/dispatches"),
                    Some(payload),
                )
                .map(drop)
            },
            || self.workflow_dispatch_runs(repository, branch),
            |run_id| self.cancel_workflow_run(repository, run_id),
        )
    }

    pub(in crate::ci::bridge) fn dispatch_placement<F>(
        &self,
        placement: &Placement,
        mut record: F,
    ) -> Result<()>
    where
        F: FnMut(Result<Option<u64>, u16>) -> Result<()>,
    {
        let plan = &placement.plan;
        let repository = &plan.request.identity.repository;
        let branch = &placement.branch;
        let expected_sha = &plan.request.identity.head;
        check_dispatch_head(
            DispatchTarget {
                repository,
                branch,
                expected_sha,
            },
            &self.branch_head(repository, branch)?,
        )?;
        let mut body = dispatch_payload(branch, expected_sha);
        body["inputs"]["plan-request"] = serde_json::to_string(&plan.request)?.into();
        body["inputs"]["plan-policy"] = plan.policy.clone().into();
        let projection = plan.github.as_deref().context("missing projection")?;
        body["inputs"]["plan"] = projection.into();
        body["return_run_details"] = true.into();
        record(Ok(None))?;
        let response = self.request(
            &Method::POST,
            &format!("/repos/{repository}/actions/workflows/ci.yml/dispatches"),
            Some(&body),
        );
        if let Err(error) = &response
            && let Some(code) = dispatch_rejection(error)
        {
            record(Err(code))?;
        }
        let id = response?["workflow_run_id"].as_u64().filter(|id| *id != 0);
        record(Ok(Some(id.context("missing GitHub run receipt")?)))
    }

    fn branch_head(&self, repository: &str, branch: &str) -> Result<String> {
        if !simple_repository(repository) || !safe_branch_path(branch) {
            bail!("invalid GitHub branch reference {repository}:{branch}");
        }
        let response = self.request(
            &Method::GET,
            &format!("/repos/{repository}/git/ref/heads/{branch}"),
            None,
        )?;
        string_field(&response, &["object", "sha"], "GitHub branch head SHA")
    }

    pub(in crate::ci::bridge) fn job_runner(
        &self,
        run: &Execution,
        check: &Value,
    ) -> Result<Option<u64>> {
        let repo = &run.placement.plan.request.identity.repository;
        let id = run.github_run.context("missing run")?;
        let prefix = format!("https://github.com/{repo}/actions/runs/{id}/job/");
        let Some(job) = check["html_url"]
            .as_str()
            .and_then(|url| url.strip_prefix(&prefix)?.parse::<u64>().ok())
        else {
            return Ok(None);
        };
        let path = format!("/repos/{repo}/actions/jobs/{job}");
        let receipt = self.request(&Method::GET, &path, None)?;
        Ok(receipt["runner_id"].as_u64().filter(|_| {
            receipt["run_id"] == id
                && receipt["run_attempt"] == 1
                && receipt["id"] == job
                && check["url"].is_string()
                && receipt["check_run_url"] == check["url"]
                && receipt["conclusion"] == "success"
        }))
    }

    fn workflow_dispatch_runs(&self, repository: &str, branch: &str) -> Result<Vec<Value>> {
        workflow_dispatch_runs_pages(repository, branch, |url| {
            self.request_url(&Method::GET, url, None)
        })
    }

    fn cancel_workflow_run(&self, repository: &str, run_id: u64) -> Result<()> {
        if !simple_repository(repository) {
            bail!("invalid GitHub repository {repository}");
        }
        self.request(
            &Method::POST,
            &format!("/repos/{repository}/actions/runs/{run_id}/cancel"),
            None,
        )
        .map(drop)
    }

    pub(in crate::ci::bridge) fn stop_placement(
        &self,
        run: &Execution,
    ) -> Result<Option<Cancellation>> {
        if !run.github_requested || run.github_cancellation == Some(Cancellation::Observed) {
            return Ok(run.github_cancellation);
        }
        let id = run.github_run.context("no hosted run receipt to cancel")?;
        let identity = &run.placement.plan.request.identity;
        let repository = &identity.repository;
        ensure!(simple_repository(repository), "invalid hosted repository");
        let workflow = self.request(
            &Method::GET,
            &format!("/repos/{repository}/actions/runs/{id}"),
            None,
        )?;
        if workflow["run_attempt"]
            .as_u64()
            .is_some_and(|attempt| attempt > 1)
        {
            let original = self.request(
                &Method::GET,
                &format!("/repos/{repository}/actions/runs/{id}/attempts/1"),
                None,
            )?;
            ensure!(
                hosted_finished(run, &original)?,
                "original hosted attempt is not terminal"
            );
            return Ok(Some(Cancellation::Observed));
        }
        if hosted_finished(run, &workflow)? {
            return Ok(Some(Cancellation::Observed));
        }
        if run.github_cancellation.is_none() {
            self.cancel_workflow_run(repository, id)?;
        }
        Ok(Some(Cancellation::Requested))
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
        self.request_url(method, &url, body)
    }

    fn request_url(&self, method: &Method, url: &Url, body: Option<&Value>) -> Result<Value> {
        let payload = body.map(Payload::Json);
        self.api.request(
            method,
            url,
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
        let answered = self.proven_draft_jobs(run);
        let form = pipeline_form(reference, head_sha, base_sha, run, &answered);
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
            let variables = self.pipeline_variables(id)?;
            verification_variables(&variables, head_sha, base_sha)?;
            recovered_scope_from_variables(&variables)?;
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

    /// Cancels unfinished pipelines on `reference` (deleting a branch leaves
    /// queued runs holding resource-group slots).
    pub(in crate::ci::bridge) fn cancel_pipelines(&self, reference: &str) -> Result<()> {
        for source in [None, Some("parent_pipeline")] {
            let pipelines = paginated(
                |page| {
                    let mut url = self.project_url("pipelines")?;
                    url.query_pairs_mut()
                        .append_pair("ref", reference)
                        .append_pair("per_page", "100")
                        .append_pair("page", &page.to_string());
                    if let Some(source) = source {
                        url.query_pairs_mut().append_pair("source", source);
                    }
                    self.api
                        .request(&Method::GET, &url, ("PRIVATE-TOKEN", &self.token), None)
                },
                None,
            )?;
            cancel_ref_pipelines(reference, &pipelines, |id| {
                self.request(&Method::POST, &format!("pipelines/{id}/cancel"), None)?;
                Ok(())
            })?;
        }
        Ok(())
    }

    pub(in crate::ci::bridge) fn recover_placement(
        &self,
        placement: &Placement,
        attempt: u64,
        recorded: Option<u64>,
    ) -> Result<u64> {
        let reference = placement.reference(attempt);
        let identity = &placement.plan.request.identity;
        let candidates = if recorded.is_none() {
            self.verification_pipelines(&reference, &identity.head, &identity.base)?
        } else {
            Vec::new()
        };
        let parent = placement_parent(recorded, &candidates)?;
        ensure!(
            self.check_placement(placement, attempt, parent)?,
            "unowned placement parent"
        );
        Ok(parent)
    }

    pub(in crate::ci::bridge) fn cancel_placement<F>(
        &self,
        entry: &LedgerEntry,
        bind: F,
    ) -> Result<StopReport>
    where
        F: FnOnce(u64, Option<u64>) -> Result<()>,
    {
        let run = entry.execution.as_ref().context("missing execution")?;
        if !run.gitlab_requested {
            return Ok(StopReport::Terminal(vec![]));
        }
        let placement = &run.placement;
        let reference = placement.reference(entry.attempt);
        let parent = self.recover_placement(placement, entry.attempt, entry.pipeline_id)?;
        let bridges = self.pipeline_bridges(parent)?;
        ensure!(bridges.len() <= 1, "ambiguous placement downstream");
        let parent_receipt = self.pipeline(parent)?;
        ensure!(
            parent_receipt["id"] == parent,
            "wrong placement parent response"
        );
        let mut pipelines = vec![parent_receipt];
        for bridge in &bridges {
            ensure!(
                bridge["name"] == dispatcher(placement.scope().kind()),
                "wrong placement dispatcher"
            );
            if !bridge["downstream_pipeline"].is_null() {
                ensure!(
                    bridge["downstream_pipeline"]["project_id"] == self.config.gitlab_project_id,
                    "wrong child project"
                );
            }
        }
        let observed = bridges
            .first()
            .and_then(|bridge| bridge["downstream_pipeline"]["id"].as_u64());
        let child = placement_child(run.gitlab_child, observed)?;
        if let Some(id) = child {
            let receipt = self.pipeline(id)?;
            ensure!(
                receipt["id"] == id
                    && receipt["project_id"] == self.config.gitlab_project_id
                    && receipt["ref"] == reference
                    && receipt["sha"] == placement.merge_commit
                    && receipt["source"] == "parent_pipeline",
                "unowned placement child"
            );
            pipelines.push(receipt);
        }
        bind(parent, child)?;
        let mut requested = false;
        for pipeline in &pipelines {
            let state = pipeline["status"]
                .as_str()
                .context("missing pipeline status")?;
            if !pipeline_finished(state) || state == "manual" {
                let id = pipeline["id"].as_u64().context("missing pipeline ID")?;
                self.request(&Method::POST, &format!("pipelines/{id}/cancel"), None)?;
                requested = true;
            }
        }
        if requested {
            return Ok(StopReport::Requested);
        }
        ensure!(
            termination_graph(&pipelines[0], &bridges),
            "incomplete terminal placement graph"
        );
        ensure!(
            self.pipeline_bridges(parent)? == bridges,
            "placement graph changed while confirming stop"
        );
        for pipeline in &pipelines {
            let id = pipeline["id"].as_u64().context("missing pipeline ID")?;
            let current = self.pipeline(id)?;
            ensure!(
                ["id", "status", "sha", "ref", "source", "project_id"]
                    .iter()
                    .all(|field| current[*field] == pipeline[*field]),
                "placement termination changed"
            );
        }
        Ok(StopReport::Terminal(vec![parent]))
    }

    /// Pipeline variables GitLab stored for `pipeline_id`.
    pub(in crate::ci::bridge) fn pipeline_variables(&self, pipeline_id: u64) -> Result<Value> {
        let mut keys = BTreeSet::new();
        let mut variables = Vec::new();
        let mut page = 1_u64;
        loop {
            let url = self.project_url(&format!(
                "pipelines/{pipeline_id}/variables?per_page=100&page={page}"
            ))?;
            let response = self.api.gitlab_get(&url, &self.token)?;
            let next = response
                .headers()
                .get("x-next-page")
                .map(|value| value.to_str().map(str::to_owned))
                .transpose()?;
            let entries: Vec<Value> = response.json()?;
            for variable in &entries {
                let key = variable["key"].as_str().context("missing variable name")?;
                ensure!(
                    keys.insert(key.to_owned()),
                    "duplicate GitLab variable {key}"
                );
            }
            let count = entries.len();
            variables.extend(entries);
            match next.as_deref() {
                Some("") => break,
                Some(number) => ensure!(
                    count != 0 && number.parse::<u64>()? == page + 1,
                    "invalid GitLab variable pagination"
                ),
                None if count != 100 => break,
                None => {}
            }
            page += 1;
        }
        Ok(Value::Array(variables))
    }

    pub(in crate::ci::bridge) fn check_review_ref(&self, reference: &str, sha: &str) -> Result<()> {
        let branch = reference.replace('/', "%2F");
        let value = self.request(&Method::GET, &format!("repository/branches/{branch}"), None)?;
        ensure!(
            value["name"] == reference
                && value["commit"]["id"] == sha
                && value["protected"] == false,
            "GitLab must run the exact review commit on an unprotected ref"
        );
        Ok(())
    }

    pub(in crate::ci::bridge) fn report(&self, id: u64, file: &str) -> Result<String> {
        let url = self.project_url(&format!("jobs/{id}/artifacts/.ci-artifacts/junit/{file}"))?;
        Ok(String::from_utf8(
            self.api.gitlab_get(&url, &self.token)?.bytes()?.to_vec(),
        )?)
    }

    pub(in crate::ci::bridge) fn create_placement(
        &self,
        placement: &Placement,
        attempt: u64,
    ) -> Result<u64> {
        let variables = placement
            .variables(attempt)?
            .into_iter()
            .map(|(key, value)| serde_json::json!({"key": key, "value": value, "raw": true}))
            .collect::<Vec<_>>();
        let body = serde_json::json!({"ref": placement.reference(attempt), "variables": variables});
        let response = self.request(&Method::POST, "pipeline", Some(&Payload::Json(&body)))?;
        response["id"]
            .as_u64()
            .filter(|id| *id != 0)
            .context("missing pipeline id")
    }

    pub(in crate::ci::bridge) fn check_placement(
        &self,
        placement: &Placement,
        attempt: u64,
        pipeline_id: u64,
    ) -> Result<bool> {
        let pipeline = self.pipeline(pipeline_id)?;
        if pipeline["id"] != pipeline_id
            || pipeline["project_id"] != self.config.gitlab_project_id
            || pipeline["ref"] != placement.reference(attempt)
            || pipeline["sha"] != placement.merge_commit
            || pipeline["source"] != "api"
        {
            return Ok(false);
        }
        let variables = self.pipeline_variables(pipeline_id)?;
        Ok(check_variables(&placement.variables(attempt)?, &variables).is_ok())
    }

    pub(in crate::ci::bridge) fn placement_pipelines(
        &self,
        reference: &str,
        source: &str,
    ) -> Result<Vec<Value>> {
        let mut url = self.project_url("pipelines")?;
        url.query_pairs_mut()
            .append_pair("ref", reference)
            .append_pair("source", source)
            .append_pair("per_page", "2");
        let pipelines =
            self.api
                .request(&Method::GET, &url, ("PRIVATE-TOKEN", &self.token), None)?;
        let entries = pipelines
            .as_array()
            .context("missing placement pipeline list")?;
        ensure!(
            entries.iter().all(|pipeline| pipeline["ref"] == reference),
            "unexpected placement ref"
        );
        Ok(entries.clone())
    }

    delegate::delegate! {
        to self {
            /// Classify the controls GitLab stored for this pipeline.
            #[expr(recovered_scope_from_variables(&$?))]
            #[call(pipeline_variables)]
            pub(in crate::ci::bridge) fn recovered_scope(&self, pipeline_id: u64) -> Result<RecoveredScope>;

            /// Whether stored controls prove that this pipeline runs its whole scope.
            #[expr(full_scope_variables(&$?))]
            #[call(pipeline_variables)]
            pub(in crate::ci::bridge) fn has_full_scope(&self, pipeline_id: u64) -> Result<bool>;
            /// Draft test scope bound to `pipeline_id`, including a proven empty block.
            #[expr(draft_tests_from_variables(&$?))]
            #[call(pipeline_variables)]
            pub(in crate::ci::bridge) fn bound_draft_tests(
                &self,
                pipeline_id: u64,
            ) -> Result<BoundDraftTests>;
        }
    }

    /// Jobs the source Draft proved, using the same owner as create.
    pub(in crate::ci::bridge) fn proven_draft_jobs(&self, run: Run<'_>) -> Vec<String> {
        answered_draft_jobs(run, |id| {
            if !self.draft_reuse_scope_matches(run, id) {
                return Vec::new();
            }
            match self.downstream_jobs(id).and_then(|jobs| jobs.succeeded()) {
                Ok(jobs) => jobs,
                Err(error) => {
                    warn!(
                        pipeline = id,
                        error = %format_args!("{error:#}"),
                        "draft job evidence is unavailable; the ready run keeps the full plan"
                    );
                    Vec::new()
                }
            }
        })
    }

    /// Whether Ready can reuse `pipeline_id` for the recorded Draft tests.
    fn draft_reuse_scope_matches(&self, run: Run<'_>, pipeline_id: u64) -> bool {
        match self
            .pipeline_variables(pipeline_id)
            .and_then(|variables| draft_reuse_variables_match(run, &variables))
        {
            Ok(true) => true,
            Ok(false) => {
                warn!(
                    pipeline = pipeline_id,
                    "draft test scope does not match pipeline variables; the ready run keeps the full plan"
                );
                false
            }
            Err(error) => {
                warn!(
                    pipeline = pipeline_id,
                    error = %format_args!("{error:#}"),
                    "draft test scope evidence is unavailable; the ready run keeps the full plan"
                );
                false
            }
        }
    }

    pub(in crate::ci::bridge) fn pipeline_observation(
        &self,
        pipeline_id: u64,
        kind: PipelineKind,
        required: &[String],
    ) -> Result<PipelineObservation> {
        let parent = self.request(&Method::GET, &format!("pipelines/{pipeline_id}"), None)?;
        let parent_status = parent["status"]
            .as_str()
            .context("GitLab pipeline response has no status")?;
        if !pipeline_finished(parent_status) {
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
        let observation = pipeline_observation(kind, parent_status, &children);
        if observation == PipelineObservation::Succeeded
            && !required.is_empty()
            && !self.has_full_scope(pipeline_id)?
        {
            let passed = self.downstream_jobs(pipeline_id)?.succeeded()?;
            let unpassed = required
                .iter()
                .filter(|name| !passed.contains(name))
                .cloned()
                .collect::<Vec<_>>();
            if !unpassed.is_empty() {
                return Ok(PipelineObservation::Invalid(format!(
                    "GitLab required jobs have no successful execution: {}",
                    unpassed.join(", ")
                )));
            }
        }
        Ok(observation)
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

fn cancel_ref_pipelines(
    reference: &str,
    pipelines: &[Value],
    mut cancel: impl FnMut(u64) -> Result<()>,
) -> Result<()> {
    for pipeline in pipelines {
        if pipeline["ref"].as_str() != Some(reference) {
            bail!("GitLab cancellation query for {reference} returned another ref");
        }
        let status = pipeline["status"]
            .as_str()
            .context("GitLab pipeline list entry has no status")?;
        if !pipeline_finished(status) {
            let id = pipeline["id"]
                .as_u64()
                .context("GitLab pipeline list entry has no numeric id")?;
            cancel(id)?;
        }
    }
    Ok(())
}

#[derive(Clone, Copy, Default)]
pub(in crate::ci::bridge) struct Run<'a> {
    pub(in crate::ci::bridge) scope: Scope,
    pub(in crate::ci::bridge) pr_tests: Option<&'a str>,
    pub(in crate::ci::bridge) repeat: Option<&'a Repeat>,
}

/// `KITHARA_PR_TESTS` bound to one Draft pipeline.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(in crate::ci::bridge) enum BoundDraftTests {
    /// The pipeline variables do not prove a scope.
    Unknown,
    /// The pipeline pins an empty block: required Draft tests only.
    Absent,
    /// The pipeline pins this test block.
    Block(String),
}

/// Quarantine controls GitLab stored for one recovered pipeline.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(in crate::ci::bridge) enum RecoveredScope {
    /// Empty selection flags. `draft` is the stored Draft bit.
    Whole { draft: bool },
    /// Ready reuse of a proven Draft run and its stored job selector.
    Rest {
        tests: BoundDraftTests,
        draft_jobs: String,
    },
    /// Retired failed-only job selection.
    Jobs,
}

/// Jobs the prior draft answered for. Unknown or failed evidence names none,
/// so the ready run keeps the full newly eligible plan.
fn answered_draft_jobs(run: Run<'_>, query: impl FnOnce(u64) -> Vec<String>) -> Vec<String> {
    if run.scope != Scope::Full {
        return Vec::new();
    }
    match run.repeat {
        Some(Repeat::RestOfDraft {
            pipeline: Some(id), ..
        }) => query(*id),
        _ => Vec::new(),
    }
}

/// Build the form with explicit scope, selection, and reuse flags. Reuse
/// requires successful source jobs. Empty selection flags keep the full plan.
fn pipeline_form(
    reference: &str,
    head_sha: &str,
    base_sha: &str,
    run: Run<'_>,
    answered: &[String],
) -> Vec<(String, String)> {
    let mut form = vec![("ref".into(), reference.into())];
    pipeline_controls(head_sha, base_sha, run, answered, |key, value| {
        form.push(("variables[][key]".into(), key.into()));
        form.push(("variables[][value]".into(), value.into()));
    });
    form
}

pub(in crate::ci::bridge) fn pipeline_controls<F>(
    head_sha: &str,
    base_sha: &str,
    run: Run<'_>,
    answered: &[String],
    mut variable: F,
) where
    F: FnMut(&str, &str),
{
    variable("KITHARA_QUARANTINE_SHA", head_sha);
    variable("KITHARA_QUARANTINE_BASE_SHA", base_sha);
    match run.scope {
        Scope::Draft => {
            variable("KITHARA_QUARANTINE_DRAFT", "1");
            variable(PR_TESTS_ENV, run.pr_tests.unwrap_or(""));
        }
        Scope::Full => variable("KITHARA_QUARANTINE_DRAFT", ""),
    }
    match (run.scope, run.repeat) {
        (Scope::Full, Some(Repeat::RestOfDraft { tests, .. })) if !answered.is_empty() => {
            variable(consts::QUARANTINE_REUSED_ENV, "1");
            variable(
                consts::QUARANTINE_DRAFT_JOBS_ENV,
                &partial::pattern(answered),
            );
            variable(PR_TESTS_ENV, tests.as_deref().unwrap_or(""));
            variable(consts::QUARANTINE_JOBS_ENV, "");
        }
        (_, None)
        | (_, Some(Repeat::Failed { .. }))
        | (Scope::Draft, Some(Repeat::RestOfDraft { .. }))
        | (Scope::Full, Some(Repeat::RestOfDraft { .. })) => {
            variable(consts::QUARANTINE_REUSED_ENV, "");
            variable(consts::QUARANTINE_DRAFT_JOBS_ENV, "");
            variable(consts::QUARANTINE_JOBS_ENV, "");
        }
    }
}

fn check_variables(expected: &BTreeMap<String, String>, variables: &Value) -> Result<()> {
    let stored = variables.as_array().context("invalid pipeline variables")?;
    ensure!(
        stored.len() == expected.len(),
        "unexpected placement variable count"
    );
    for (name, value) in expected {
        ensure!(
            optional_variable(stored, name)? == Some(value.as_str()),
            "incorrect placement variable {name}"
        );
    }
    Ok(())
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

fn verification_variables(value: &Value, head_sha: &str, base_sha: &str) -> Result<()> {
    let variables = value
        .as_array()
        .context("GitLab pipeline variables response was not an array")?;
    require_variable(variables, "KITHARA_QUARANTINE_SHA", head_sha)?;
    require_variable(variables, "KITHARA_QUARANTINE_BASE_SHA", base_sha)
}

fn full_scope_variables(value: &Value) -> Result<bool> {
    let variables = value
        .as_array()
        .context("GitLab pipeline variables response was not an array")?;
    Ok(
        optional_variable(variables, consts::QUARANTINE_JOBS_ENV)? == Some("")
            && optional_variable(variables, consts::QUARANTINE_REUSED_ENV)? == Some("")
            && optional_variable(variables, consts::QUARANTINE_DRAFT_JOBS_ENV)? == Some(""),
    )
}

/// Classify stored controls. Missing, duplicate, or mixed flags fail closed.
fn recovered_scope_from_variables(value: &Value) -> Result<RecoveredScope> {
    let variables = value
        .as_array()
        .context("GitLab pipeline variables response was not an array")?;
    let draft = require_present(variables, "KITHARA_QUARANTINE_DRAFT")?;
    let jobs = require_present(variables, consts::QUARANTINE_JOBS_ENV)?;
    let reused = require_present(variables, consts::QUARANTINE_REUSED_ENV)?;
    let draft_jobs = require_present(variables, consts::QUARANTINE_DRAFT_JOBS_ENV)?;
    let draft = match draft {
        "1" => true,
        "" => false,
        other => bail!("GitLab pipeline Draft control is {other:?}"),
    };
    if !jobs.is_empty() {
        if reused.is_empty() && draft_jobs.is_empty() {
            return Ok(RecoveredScope::Jobs);
        }
        bail!("GitLab pipeline mixes failed-only jobs with reuse controls");
    }
    if reused == "1" && !draft_jobs.is_empty() && !draft {
        rest_selector_jobs(draft_jobs)?;
        return Ok(RecoveredScope::Rest {
            tests: draft_tests_from_variables(value)?,
            draft_jobs: draft_jobs.to_owned(),
        });
    }
    if reused.is_empty() && draft_jobs.is_empty() {
        return Ok(RecoveredScope::Whole { draft });
    }
    bail!("GitLab pipeline reuse controls are inconsistent")
}

/// Whether stored controls can answer the ledger intent.
///
/// A whole run is valid even when the ledger still names Rest. That fallback
/// is conservative. A Rest run is valid only for known Rest intent with the
/// same Draft tests. Failed-only jobs never match.
pub(in crate::ci::bridge) fn recovered_scope_matches(
    scope: Scope,
    repeat: Option<&Repeat>,
    actual: &RecoveredScope,
    proven: &[String],
) -> bool {
    match actual {
        RecoveredScope::Whole { draft } => *draft == (scope == Scope::Draft),
        RecoveredScope::Rest { tests, draft_jobs } => {
            scope == Scope::Full
                && rest_selector_matches(draft_jobs, proven).unwrap_or(false)
                && matches!(
                    repeat,
                    Some(Repeat::RestOfDraft {
                        tests: recorded,
                        pipeline: Some(_),
                    }) if recorded_draft_tests_match(recorded.as_deref(), tests)
                )
        }
        RecoveredScope::Jobs => false,
    }
}

fn require_present<'a>(variables: &'a [Value], key: &str) -> Result<&'a str> {
    optional_variable(variables, key)?
        .with_context(|| format!("GitLab pipeline variable {key} is missing"))
}

/// Parse a stored Draft job selector with the existing job-list owner.
fn rest_selector_jobs(selector: &str) -> Result<BTreeSet<String>> {
    partial::draft_jobs_in(&|key| {
        (key == consts::QUARANTINE_DRAFT_JOBS_ENV).then(|| std::ffi::OsString::from(selector))
    })?
    .context("GitLab pipeline Rest selector names no job list")
}

/// Whether a Rest selector is exactly the proven Draft success list.
fn rest_selector_matches(selector: &str, answered: &[String]) -> Result<bool> {
    if answered.is_empty() {
        return Ok(false);
    }
    let parsed = rest_selector_jobs(selector)?;
    Ok(parsed == answered.iter().cloned().collect() && selector == partial::pattern(answered))
}

/// Read the Draft test block GitLab stored on the pipeline.
///
/// A missing key is unknown. An empty value is a proven absence. Those two
/// states are different scopes.
fn draft_tests_from_variables(value: &Value) -> Result<BoundDraftTests> {
    let variables = value
        .as_array()
        .context("GitLab pipeline variables response was not an array")?;
    match optional_variable(variables, PR_TESTS_ENV)? {
        None => Ok(BoundDraftTests::Unknown),
        Some("") => Ok(BoundDraftTests::Absent),
        Some(block) => Ok(BoundDraftTests::Block(block.to_owned())),
    }
}

/// Whether recorded Draft tests match the pipeline variables.
///
/// Historical rows store no block as `None`. That matches only a proven empty
/// pipeline value. Unknown evidence never matches.
fn recorded_draft_tests_match(recorded: Option<&str>, evidence: &BoundDraftTests) -> bool {
    match evidence {
        BoundDraftTests::Unknown => false,
        BoundDraftTests::Absent => recorded.is_none_or(str::is_empty),
        BoundDraftTests::Block(actual) => recorded == Some(actual.as_str()),
    }
}

/// Whether Ready can reuse the Draft pipeline named by `run`.
fn draft_reuse_variables_match(run: Run<'_>, variables: &Value) -> Result<bool> {
    if run.scope != Scope::Full {
        return Ok(false);
    }
    let Some(Repeat::RestOfDraft { tests, .. }) = run.repeat else {
        return Ok(false);
    };
    Ok(recorded_draft_tests_match(
        tests.as_deref(),
        &draft_tests_from_variables(variables)?,
    ))
}

fn optional_variable<'a>(variables: &'a [Value], key: &str) -> Result<Option<&'a str>> {
    let values = variables
        .iter()
        .filter(|variable| variable["key"].as_str() == Some(key))
        .map(|variable| variable["value"].as_str())
        .collect::<Vec<_>>();
    match values.as_slice() {
        [] => Ok(None),
        [Some(value)] => Ok(Some(*value)),
        [None] => bail!("GitLab pipeline variable {key} has no string value"),
        _ => bail!(
            "GitLab pipeline must have at most one {key} variable; observed {}",
            values.len()
        ),
    }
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

#[derive(Clone, Copy)]
struct DispatchTarget<'a> {
    repository: &'a str,
    branch: &'a str,
    expected_sha: &'a str,
}

fn safe_branch_path(branch: &str) -> bool {
    !branch.is_empty()
        && !branch.starts_with('/')
        && !branch.ends_with('/')
        && branch
            .split('/')
            .all(|segment| !segment.is_empty() && segment != "." && segment != "..")
        && !branch.bytes().any(|byte| {
            byte.is_ascii_control()
                || byte.is_ascii_whitespace()
                || matches!(byte, b'?' | b'#' | b'\\' | b'%')
        })
}

fn workflow_dispatch_runs_pages(
    repository: &str,
    branch: &str,
    mut fetch: impl FnMut(&Url) -> Result<Value>,
) -> Result<Vec<Value>> {
    if !simple_repository(repository) || !safe_branch_path(branch) {
        bail!("invalid GitHub workflow run query {repository}:{branch}");
    }
    paginated(
        |page| {
            let mut url = Url::parse(&format!(
                "https://api.github.com/repos/{repository}/actions/workflows/ci.yml/runs"
            ))
            .with_context(|| format!("building GitHub Actions runs URL for {repository}"))?;
            url.query_pairs_mut()
                .append_pair("branch", branch)
                .append_pair("event", "workflow_dispatch")
                .append_pair("per_page", "100")
                .append_pair("page", &page.to_string());
            fetch(&url)
        },
        Some("workflow_runs"),
    )
    .context("reading GitHub workflow_dispatch runs")
}

fn dispatch_payload(branch: &str, expected_sha: &str) -> Value {
    serde_json::json!({
        "ref": branch,
        "inputs": {
            "expected_sha": expected_sha,
        },
    })
}

fn cancel_mismatched_runs(
    runs: Vec<Value>,
    expected_sha: &str,
    cancel_run: &mut impl FnMut(u64) -> Result<()>,
) -> Result<Vec<u64>> {
    let mut cancelled = Vec::new();
    for run in runs {
        if run["status"].as_str() == Some("completed")
            || run["head_sha"].as_str() == Some(expected_sha)
        {
            continue;
        }
        let id = run["id"]
            .as_u64()
            .context("GitHub workflow run has no numeric id")?;
        cancel_run(id)?;
        cancelled.push(id);
    }
    Ok(cancelled)
}

fn placement_child(recorded: Option<u64>, observed: Option<u64>) -> Result<Option<u64>> {
    ensure!(
        recorded
            .zip(observed)
            .is_none_or(|(bound, current)| bound == current),
        "placement child changed"
    );
    let child = recorded.or(observed);
    ensure!(child.is_none_or(|id| id > 0), "invalid placement child");
    Ok(child)
}

fn termination_graph(parent: &Value, bridges: &[Value]) -> bool {
    let status = parent["status"].as_str().unwrap_or_default();
    pipeline_finished(status)
        && status != "manual"
        && (status != "success"
            || matches!(bridges,
        [bridge] if bridge["downstream_pipeline"]["id"].as_u64().is_some_and(|id| id > 0)))
}

fn placement_parent(recorded: Option<u64>, candidates: &[u64]) -> Result<u64> {
    let id = match (recorded, candidates) {
        (Some(id), _) => id,
        (None, [id]) => *id,
        (None, _) => bail!("unresolved placement parent receipt"),
    };
    ensure!(id > 0, "missing placement parent receipt");
    Ok(id)
}

fn hosted_finished(run: &Execution, workflow: &Value) -> Result<bool> {
    check_placement_run(run, workflow)?;
    Ok(workflow["status"] == "completed")
}

fn check_placement_run(run: &Execution, workflow: &Value) -> Result<()> {
    let identity = &run.placement.plan.request.identity;
    ensure!(
        workflow["id"].as_u64() == run.github_run
            && run.github_run.is_some()
            && workflow["run_attempt"] == 1
            && workflow["event"] == "workflow_dispatch"
            && workflow["path"] == Github::CI_WORKFLOW_PATH
            && workflow["head_sha"] == identity.head
            && workflow["head_branch"] == run.placement.branch
            && workflow["head_repository"]["full_name"] == identity.repository,
        "hosted run does not belong to this placement"
    );
    Ok(())
}

fn check_dispatch_head(target: DispatchTarget<'_>, actual: &str) -> Result<()> {
    if !simple_repository(target.repository)
        || !safe_branch_path(target.branch)
        || !validate_sha(target.expected_sha)
    {
        bail!(
            "invalid GitHub dispatch target {} branch {:?} sha {:?}",
            target.repository,
            target.branch,
            target.expected_sha
        );
    }
    if actual != target.expected_sha {
        bail!(
            "GitHub branch {}:{} moved from verified head {} to {} before dispatch",
            target.repository,
            target.branch,
            target.expected_sha,
            actual
        );
    }
    Ok(())
}

fn dispatch_verified_ci<H, D, L, C>(
    target: DispatchTarget<'_>,
    mut read_head: H,
    dispatch: D,
    mut list_runs: L,
    mut cancel_run: C,
) -> Result<()>
where
    H: FnMut() -> Result<String>,
    D: FnOnce(&Value) -> Result<()>,
    L: FnMut() -> Result<Vec<Value>>,
    C: FnMut(u64) -> Result<()>,
{
    check_dispatch_head(target, &read_head()?)?;
    let pre_cancelled = cancel_mismatched_runs(list_runs()?, target.expected_sha, &mut cancel_run)?;
    if !pre_cancelled.is_empty() {
        bail!(
            "GitHub branch {}:{} has active workflow_dispatch runs on unverified commits before \
             dispatch (cancelled runs={:?})",
            target.repository,
            target.branch,
            pre_cancelled
        );
    }
    dispatch(&dispatch_payload(target.branch, target.expected_sha))?;
    let after_sha = read_head()?;
    let post_cancelled =
        cancel_mismatched_runs(list_runs()?, target.expected_sha, &mut cancel_run)?;
    if after_sha != target.expected_sha || !post_cancelled.is_empty() {
        bail!(
            "GitHub branch {}:{} diverged from verified head {} after dispatch (head={}, \
             cancelled runs={:?})",
            target.repository,
            target.branch,
            target.expected_sha,
            after_sha,
            post_cancelled
        );
    }
    Ok(())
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
    fn terminal_success_requires_a_child_and_early_cancellation_does_not() {
        let success = json!({"status":"success"});
        assert!(!termination_graph(&success, &[]));
        assert!(!termination_graph(
            &success,
            &[json!({"downstream_pipeline":null})]
        ));
        assert!(termination_graph(
            &success,
            &[json!({"downstream_pipeline":{"id":12}})]
        ));
        assert!(termination_graph(&json!({"status":"canceled"}), &[]));
        assert!(termination_graph(&json!({"status":"failed"}), &[]));
        assert!(!termination_graph(&json!({"status":"running"}), &[]));
    }

    #[test]
    fn placement_cancellation_selects_only_the_recorded_or_unique_parent() {
        assert_eq!(placement_parent(Some(11), &[11, 99]).unwrap(), 11);
        assert_eq!(placement_parent(None, &[11]).unwrap(), 11);
        assert!(placement_parent(None, &[]).is_err());
        assert!(placement_parent(None, &[11, 99]).is_err());
        assert!(placement_parent(Some(0), &[11]).is_err());
    }

    #[test]
    fn cancellation_keeps_the_bound_child_when_discovery_disappears() {
        assert_eq!(placement_child(Some(12), None).unwrap(), Some(12));
        assert_eq!(placement_child(None, Some(12)).unwrap(), Some(12));
        assert!(placement_child(Some(12), Some(13)).is_err());
        assert!(placement_child(None, Some(0)).is_err());
    }

    #[test]
    fn hosted_cancellation_requires_the_recorded_run_identity() {
        let mut placement = crate::ci::bridge::placement::tests::fixture();
        placement.branch = "topic".into();
        let mut run = Execution::new(placement).unwrap();
        run.github_run = Some(5);
        let workflow = json!({
            "id":5, "run_attempt":1, "event":"workflow_dispatch",
            "status":"completed",
            "path":Github::CI_WORKFLOW_PATH, "head_sha":run.placement.plan.request.identity.head,
            "head_branch":"topic", "head_repository":{"full_name":run.placement.plan.request.identity.repository},
        });
        check_placement_run(&run, &workflow).unwrap();
        assert!(hosted_finished(&run, &workflow).unwrap());
        let mut active = workflow.clone();
        active["status"] = json!("in_progress");
        assert!(!hosted_finished(&run, &active).unwrap());
        active["run_attempt"] = json!(2);
        assert!(hosted_finished(&run, &active).is_err());
        for (field, wrong) in [
            ("id", json!(6)),
            ("run_attempt", json!(2)),
            ("event", json!("push")),
            ("path", json!(".github/workflows/other.yml")),
            ("head_sha", json!("f".repeat(40))),
            ("head_branch", json!("other")),
            ("head_repository", json!({"full_name":"another/repository"})),
        ] {
            let mut observed = workflow.clone();
            observed[field] = wrong;
            assert!(check_placement_run(&run, &observed).is_err(), "{field}");
        }
        run.github_run = None;
        assert!(check_placement_run(&run, &workflow).is_err());
    }

    #[test]
    fn placement_recovery_requires_all_frozen_controls_exactly_once() {
        let expected = BTreeMap::from([
            ("KITHARA_PLAN_ATTEMPT".to_owned(), "2".to_owned()),
            ("KITHARA_CACHE_TRUST".to_owned(), "quarantine".to_owned()),
        ]);
        let current = json!([
            {"key":"KITHARA_PLAN_ATTEMPT", "value":"2"},
            {"key":"KITHARA_CACHE_TRUST", "value":"quarantine"}
        ]);
        check_variables(&expected, &current).unwrap();
        let mut changed = current.clone();
        changed[0]["value"] = "1".into();
        assert!(check_variables(&expected, &changed).is_err());
        changed[0] = current[1].clone();
        assert!(check_variables(&expected, &changed).is_err());
        changed[0] = current[0].clone();
        changed[1]["value"] = "trusted".into();
        assert!(check_variables(&expected, &changed).is_err());
    }

    #[test]
    fn cancelling_a_ref_stops_pending_and_running_but_never_another_ref() {
        let reference = "quarantine/gh/head-base/attempt-1";
        let pipelines = ["pending", "running", "success", "failed", "canceled"]
            .iter()
            .enumerate()
            .map(|(id, status)| serde_json::json!({"id": id, "ref": reference, "status": status}))
            .collect::<Vec<_>>();
        let mut cancelled = Vec::new();
        cancel_ref_pipelines(reference, &pipelines, |id| {
            cancelled.push(id);
            Ok(())
        })
        .unwrap();
        assert_eq!(cancelled, [0, 1]);
        let unrelated = [serde_json::json!({"id": 99, "ref": "develop", "status": "running"})];
        assert!(cancel_ref_pipelines(reference, &unrelated, |_| panic!("other ref")).is_err());
    }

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
    fn pull_head_and_repository_identity_come_from_api_response() {
        let head = "0123456789abcdef0123456789abcdef01234567";
        assert_eq!(
            pull_request(&json!({
                "number": 427,
                "draft": false,
                "head": {
                    "sha": head,
                    "ref": "feature",
                    "repo": {"id": 900, "full_name": "octocat/kithara", "owner": {"id": 55}}
                },
                "base": {"ref": "main", "repo": {"id": 100}},
                "user": {"id": 55, "login": "octocat"}
            }))
            .unwrap(),
            PullRequest {
                number: 427,
                head_sha: head.into(),
                head_repository: Some("octocat/kithara".into()),
                head_repository_owner_id: Some(55),
                head_is_base_repository: false,
                head_branch: "feature".into(),
                scope: Scope::Full,
                author_id: 55,
                author: "octocat".into(),
                tests: Ok(None),
            }
        );

        let same_repo = pull_request(&json!({
            "number": 428,
            "draft": false,
            "head": {
                "sha": head,
                "ref": "feature",
                "repo": {"id": 100, "full_name": "zvuk/kithara", "owner": {"id": 999}}
            },
            "base": {"ref": "main", "repo": {"id": 100}},
            "user": {"id": 55, "login": "octocat"}
        }))
        .unwrap();
        assert!(same_repo.head_is_base_repository);
        assert_eq!(same_repo.head_repository_owner_id, Some(999));

        for invalid_user in [
            json!({"login": "octocat"}),
            json!({"id": 0, "login": "octocat"}),
        ] {
            assert!(
                pull_request(&json!({
                    "number": 429,
                    "draft": false,
                    "head": {"sha": head, "ref": "feature"},
                    "user": invalid_user
                }))
                .is_err()
            );
        }
    }

    #[test]
    fn a_draft_pull_request_is_verified_as_a_draft() {
        let pull = pull_request(&json!({
            "number": 427,
            "draft": true,
            "head": {"sha": "0123456789abcdef0123456789abcdef01234567", "ref": "feature"},
            "user": {"id": 55, "login": "octocat"}
        }))
        .unwrap();

        assert_eq!(pull.scope, Scope::Draft);
        assert_eq!(pull.head_repository, None);
        assert_eq!(pull.head_repository_owner_id, None);
        assert!(!pull.head_is_base_repository);
        assert_eq!(pull.author_id, 55);
        assert!(
            pull_request(&json!({
                "number": 427,
                "head": {"sha": "0123456789abcdef0123456789abcdef01234567", "ref": "feature"},
                "user": {"id": 55, "login": "octocat"}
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
            "user": {"id": 55, "login": "octocat"}
        }))
        .unwrap();
        assert_eq!(pull.head_repository, None);
        assert_eq!(pull.head_repository_owner_id, None);
        assert!(!pull.head_is_base_repository);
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
                "user": {"id": 55, "login": "octocat"}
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
            &[],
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
                },
                &[],
            )
            .iter()
            .any(|(_, value)| value == "KITHARA_PR_TESTS")
        );
        assert!(
            pipeline_form(
                "ref",
                "head",
                "base",
                Run {
                    scope: Scope::Draft,
                    ..Run::default()
                },
                &[],
            )
            .windows(2)
            .any(|pair| pair[0].1 == "KITHARA_PR_TESTS" && pair[1].1.is_empty()),
            "a draft with no block pins an empty KITHARA_PR_TESTS"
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
                },
                &[],
            )
            .iter()
            .filter(|(key, _)| key == "variables[][key]")
            .map(|(_, value)| value.as_str())
            .collect::<Vec<_>>(),
            [
                "KITHARA_QUARANTINE_SHA",
                "KITHARA_QUARANTINE_BASE_SHA",
                "KITHARA_QUARANTINE_DRAFT",
                "KITHARA_PR_TESTS",
                "KITHARA_QUARANTINE_REUSED",
                "KITHARA_QUARANTINE_DRAFT_JOBS",
                "KITHARA_QUARANTINE_JOBS"
            ]
        );
        assert!(
            pipeline_form("ref", "head", "base", Run::default(), &[])
                .windows(2)
                .any(|pair| pair[0].1 == "KITHARA_QUARANTINE_DRAFT" && pair[1].1.is_empty()),
            "a full run pins an empty draft flag"
        );
    }

    #[test]
    fn only_a_full_run_names_what_an_earlier_run_answered_for() {
        let variables = |scope, repeat, answered: &[String]| {
            let run = Run {
                scope,
                repeat: Some(repeat),
                ..Run::default()
            };
            pipeline_form("ref", "head", "base", run, answered)[1..]
                .chunks(2)
                .map(|pair| (pair[0].1.clone(), pair[1].1.clone()))
                .collect::<Vec<_>>()
        };
        let named = |key: &str, value: &str| (key.to_owned(), value.to_owned());
        let rest = Repeat::RestOfDraft {
            tests: Some("filter = \"x\"".into()),
            pipeline: Some(41),
        };
        let answered = ["linux:lint".to_owned(), "web:chromium".to_owned()];
        let failed = Repeat::Failed {
            from: "head:old".into(),
            jobs: vec!["apple:test".into(), "verdict".into()],
            pipeline: Some(41),
        };

        assert_eq!(
            variables(Scope::Full, &rest, &answered),
            [
                named("KITHARA_QUARANTINE_SHA", "head"),
                named("KITHARA_QUARANTINE_BASE_SHA", "base"),
                named("KITHARA_QUARANTINE_DRAFT", ""),
                named("KITHARA_QUARANTINE_REUSED", "1"),
                named(
                    "KITHARA_QUARANTINE_DRAFT_JOBS",
                    "/^(linux:lint|web:chromium)$/",
                ),
                named("KITHARA_PR_TESTS", "filter = \"x\""),
                named("KITHARA_QUARANTINE_JOBS", ""),
            ]
        );
        assert_eq!(
            variables(Scope::Full, &rest, &[]),
            [
                named("KITHARA_QUARANTINE_SHA", "head"),
                named("KITHARA_QUARANTINE_BASE_SHA", "base"),
                named("KITHARA_QUARANTINE_DRAFT", ""),
                named("KITHARA_QUARANTINE_REUSED", ""),
                named("KITHARA_QUARANTINE_DRAFT_JOBS", ""),
                named("KITHARA_QUARANTINE_JOBS", ""),
            ],
            "unknown draft evidence keeps the full ready plan"
        );
        assert_eq!(
            variables(Scope::Full, &failed, &[]),
            [
                named("KITHARA_QUARANTINE_SHA", "head"),
                named("KITHARA_QUARANTINE_BASE_SHA", "base"),
                named("KITHARA_QUARANTINE_DRAFT", ""),
                named("KITHARA_QUARANTINE_REUSED", ""),
                named("KITHARA_QUARANTINE_DRAFT_JOBS", ""),
                named("KITHARA_QUARANTINE_JOBS", ""),
            ],
            "a failed-only repeat emits the whole current plan"
        );
        assert_eq!(
            variables(Scope::Draft, &rest, &answered),
            [
                named("KITHARA_QUARANTINE_SHA", "head"),
                named("KITHARA_QUARANTINE_BASE_SHA", "base"),
                named("KITHARA_QUARANTINE_DRAFT", "1"),
                named("KITHARA_PR_TESTS", ""),
                named("KITHARA_QUARANTINE_REUSED", ""),
                named("KITHARA_QUARANTINE_DRAFT_JOBS", ""),
                named("KITHARA_QUARANTINE_JOBS", ""),
            ],
            "a draft leaves nothing out"
        );
        assert_eq!(
            variables(Scope::Draft, &failed, &[]),
            [
                named("KITHARA_QUARANTINE_SHA", "head"),
                named("KITHARA_QUARANTINE_BASE_SHA", "base"),
                named("KITHARA_QUARANTINE_DRAFT", "1"),
                named("KITHARA_PR_TESTS", ""),
                named("KITHARA_QUARANTINE_REUSED", ""),
                named("KITHARA_QUARANTINE_DRAFT_JOBS", ""),
                named("KITHARA_QUARANTINE_JOBS", ""),
            ],
            "a failed-only draft repeat emits the whole current plan"
        );
    }

    #[test]
    fn unknown_or_missing_draft_pipeline_answers_for_no_jobs() {
        let rest = Repeat::RestOfDraft {
            tests: None,
            pipeline: None,
        };
        assert!(
            answered_draft_jobs(
                Run {
                    repeat: Some(&rest),
                    ..Run::default()
                },
                |_| vec!["linux:lint".to_owned()],
            )
            .is_empty()
        );
        let known = Repeat::RestOfDraft {
            tests: None,
            pipeline: Some(41),
        };
        assert_eq!(
            answered_draft_jobs(
                Run {
                    repeat: Some(&known),
                    ..Run::default()
                },
                |id| {
                    assert_eq!(id, 41);
                    vec!["linux:lint".to_owned()]
                },
            ),
            ["linux:lint"]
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

        let keys = [
            consts::QUARANTINE_JOBS_ENV,
            consts::QUARANTINE_REUSED_ENV,
            consts::QUARANTINE_DRAFT_JOBS_ENV,
        ];
        let controls = keys.map(|key| json!({"key": key, "value": ""}));
        let whole = |controls| full_scope_variables(&Value::Array(controls));
        assert!(whole(controls.to_vec()).unwrap());
        assert!(!full_scope_variables(&variables).unwrap());
        assert!(!whole(Vec::new()).unwrap());
        assert!(full_scope_variables(&json!({})).is_err());
        let recovered =
            |draft: &str, jobs: &str, reused: &str, draft_jobs: &str, tests: Option<&str>| {
                let mut values = vec![
                    json!({"key": "KITHARA_QUARANTINE_SHA", "value": "head"}),
                    json!({"key": "KITHARA_QUARANTINE_BASE_SHA", "value": "base"}),
                    json!({"key": "KITHARA_QUARANTINE_DRAFT", "value": draft}),
                    json!({"key": consts::QUARANTINE_JOBS_ENV, "value": jobs}),
                    json!({"key": consts::QUARANTINE_REUSED_ENV, "value": reused}),
                    json!({"key": consts::QUARANTINE_DRAFT_JOBS_ENV, "value": draft_jobs}),
                ];
                if let Some(tests) = tests {
                    values.push(json!({"key": PR_TESTS_ENV, "value": tests}));
                }
                recovered_scope_from_variables(&Value::Array(values))
            };
        assert_eq!(
            recovered("", "", "", "", None).unwrap(),
            RecoveredScope::Whole { draft: false }
        );
        assert_eq!(
            recovered("1", "", "", "", Some("filter = \"x\"")).unwrap(),
            RecoveredScope::Whole { draft: true }
        );
        assert_eq!(
            recovered("", "", "1", "/^(linux:lint)$/", Some("nightly")).unwrap(),
            RecoveredScope::Rest {
                tests: BoundDraftTests::Block("nightly".into()),
                draft_jobs: "/^(linux:lint)$/".into(),
            }
        );
        assert!(
            recovered("", "", "1", "apple:ios-test", Some("nightly")).is_err(),
            "a malformed Rest selector fails closed"
        );
        assert!(
            rest_selector_matches("/^(linux:lint)$/", &["linux:lint".into()]).unwrap(),
            "a proven Draft selector matches"
        );
        assert!(
            !rest_selector_matches("/^(apple:ios-test)$/", &["linux:lint".into()]).unwrap(),
            "an unproven Rest selector cannot masquerade as known Rest"
        );
        assert_eq!(
            recovered("", "/^(linux:lint)$/", "", "", None).unwrap(),
            RecoveredScope::Jobs
        );
        assert!(recovered("", "", "", "", None).is_ok());
        assert!(
            recovered_scope_from_variables(&variables).is_err(),
            "missing reuse controls fail closed"
        );
        assert!(recovered("", "/^(linux:lint)$/", "1", "/^(linux:lint)$/", None).is_err());
        assert!(recovered("", "", "1", "", None).is_err());
        let proven = ["linux:lint".to_owned()];
        assert!(recovered_scope_matches(
            Scope::Full,
            None,
            &RecoveredScope::Whole { draft: false },
            &proven
        ));
        assert!(
            !recovered_scope_matches(Scope::Full, None, &RecoveredScope::Jobs, &proven),
            "a job subset cannot inherit whole intent"
        );
        assert!(
            !recovered_scope_matches(
                Scope::Full,
                None,
                &RecoveredScope::Rest {
                    tests: BoundDraftTests::Absent,
                    draft_jobs: "/^(linux:lint)$/".into(),
                },
                &proven
            ),
            "Rest controls cannot masquerade as whole intent"
        );
        let rest = Repeat::RestOfDraft {
            tests: Some("nightly".into()),
            pipeline: Some(41),
        };
        assert!(recovered_scope_matches(
            Scope::Full,
            Some(&rest),
            &RecoveredScope::Rest {
                tests: BoundDraftTests::Block("nightly".into()),
                draft_jobs: "/^(linux:lint)$/".into(),
            },
            &proven
        ));
        assert!(
            !recovered_scope_matches(
                Scope::Full,
                Some(&rest),
                &RecoveredScope::Rest {
                    tests: BoundDraftTests::Block("nightly".into()),
                    draft_jobs: "/^(apple:ios-test)$/".into(),
                },
                &proven
            ),
            "an unproven Rest selector cannot become combined whole proof"
        );
        assert!(recovered_scope_matches(
            Scope::Full,
            Some(&rest),
            &RecoveredScope::Whole { draft: false },
            &proven
        ));
        for index in 0..controls.len() {
            let mut missing = controls.to_vec();
            missing.remove(index);
            assert!(!whole(missing).unwrap(), "missing {}", keys[index]);
            let mut partial = controls.to_vec();
            partial[index]["value"] = json!("selected");
            assert!(!whole(partial).unwrap(), "nonempty {}", keys[index]);
            let mut malformed = controls.to_vec();
            malformed[index]["value"] = json!(1);
            assert!(whole(malformed).is_err(), "non-string {}", keys[index]);
            let mut no_value = controls.to_vec();
            no_value[index].as_object_mut().unwrap().remove("value");
            assert!(whole(no_value).is_err(), "no value for {}", keys[index]);
            let mut duplicate = controls.to_vec();
            duplicate.push(controls[index].clone());
            assert!(whole(duplicate).is_err(), "duplicate {}", keys[index]);
        }
    }

    #[test]
    fn draft_pipeline_variables_distinguish_missing_empty_and_named_blocks() {
        let head_base = json!([
            {"key": "KITHARA_QUARANTINE_SHA", "value": "head"},
            {"key": "KITHARA_QUARANTINE_BASE_SHA", "value": "base"}
        ]);
        assert_eq!(
            draft_tests_from_variables(&head_base).unwrap(),
            BoundDraftTests::Unknown,
            "a missing key is not a proven absence"
        );

        let empty = json!([
            {"key": "KITHARA_QUARANTINE_SHA", "value": "head"},
            {"key": "KITHARA_QUARANTINE_BASE_SHA", "value": "base"},
            {"key": "KITHARA_PR_TESTS", "value": ""}
        ]);
        assert_eq!(
            draft_tests_from_variables(&empty).unwrap(),
            BoundDraftTests::Absent
        );

        let named = json!([
            {"key": "KITHARA_QUARANTINE_SHA", "value": "head"},
            {"key": "KITHARA_QUARANTINE_BASE_SHA", "value": "base"},
            {"key": "KITHARA_PR_TESTS", "value": "filter = \"x\""}
        ]);
        assert_eq!(
            draft_tests_from_variables(&named).unwrap(),
            BoundDraftTests::Block("filter = \"x\"".into())
        );
        assert!(
            draft_tests_from_variables(&json!([
                {"key": "KITHARA_PR_TESTS", "value": "a"},
                {"key": "KITHARA_PR_TESTS", "value": "b"}
            ]))
            .is_err()
        );
    }

    #[test]
    fn ready_reuse_requires_matching_draft_pipeline_variables() {
        fn run(repeat: &Repeat) -> Run<'_> {
            Run {
                repeat: Some(repeat),
                ..Run::default()
            }
        }

        let rest = |tests: Option<&str>| Repeat::RestOfDraft {
            tests: tests.map(str::to_owned),
            pipeline: Some(41),
        };
        let vars = |block: Option<&str>| {
            let mut variables = vec![
                json!({"key": "KITHARA_QUARANTINE_SHA", "value": "head"}),
                json!({"key": "KITHARA_QUARANTINE_BASE_SHA", "value": "base"}),
            ];
            if let Some(block) = block {
                variables.push(json!({"key": "KITHARA_PR_TESTS", "value": block}));
            }
            Value::Array(variables)
        };

        let named = rest(Some("filter = \"x\""));
        assert!(draft_reuse_variables_match(run(&named), &vars(Some("filter = \"x\""))).unwrap());
        assert!(
            !draft_reuse_variables_match(run(&named), &vars(Some("filter = \"all()\""))).unwrap(),
            "changed pipeline evidence keeps the full ready plan"
        );
        assert!(
            !draft_reuse_variables_match(run(&named), &vars(None)).unwrap(),
            "missing pipeline evidence keeps the full ready plan"
        );
        assert!(
            !draft_reuse_variables_match(run(&named), &vars(Some(""))).unwrap(),
            "an empty pipeline block does not match a named ledger block"
        );

        let historical_none = rest(None);
        assert!(
            pipeline_form(
                "ref",
                "head",
                "base",
                run(&historical_none),
                &["linux:lint".to_owned()]
            )
            .windows(2)
            .any(|pair| pair[0].1 == PR_TESTS_ENV && pair[1].1.is_empty()),
            "reuse with a proven empty block must override project variables"
        );
        assert!(draft_reuse_variables_match(run(&historical_none), &vars(Some(""))).unwrap());
        assert!(
            !draft_reuse_variables_match(run(&historical_none), &vars(None)).unwrap(),
            "unknown absence is not proven no-block scope"
        );

        let pinned_empty = rest(Some(""));
        assert!(draft_reuse_variables_match(run(&pinned_empty), &vars(Some(""))).unwrap());
        assert!(!draft_reuse_variables_match(run(&pinned_empty), &vars(None)).unwrap());
    }

    #[test]
    fn failed_only_pipeline_form_is_not_the_create_path() {
        let failed = Repeat::Failed {
            from: "head:base".into(),
            jobs: vec!["apple:test".into()],
            pipeline: Some(41),
        };
        let whole = pipeline_form(
            "ref",
            "head",
            "base",
            Run {
                repeat: None,
                ..Run::default()
            },
            &[],
        );
        assert!(
            whole
                .windows(2)
                .any(|pair| pair[0].1 == consts::QUARANTINE_JOBS_ENV && pair[1].1.is_empty()),
            "a resumed run posts the whole current plan"
        );
        assert!(
            pipeline_form(
                "ref",
                "head",
                "base",
                Run {
                    repeat: Some(&failed),
                    ..Run::default()
                },
                &[],
            )
            .windows(2)
            .any(|pair| pair[0].1 == consts::QUARANTINE_JOBS_ENV && pair[1].1.is_empty()),
            "a failed-only repeat emits the whole current plan"
        );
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

    #[test]
    fn dispatch_verified_ci_binds_dispatch_to_exact_sha_and_cancels_drifted_runs() {
        let expected = "a".repeat(40);
        let drifted = "b".repeat(40);
        let target = DispatchTarget {
            repository: "octocat/kithara",
            branch: "feature/topic",
            expected_sha: &expected,
        };

        let mut listed = false;
        let mut dispatched = false;
        let pre_err = dispatch_verified_ci(
            target,
            || Ok(drifted.clone()),
            |_| {
                dispatched = true;
                Ok(())
            },
            || {
                listed = true;
                Ok(Vec::new())
            },
            |_| Ok(()),
        )
        .unwrap_err();
        assert!(!listed);
        assert!(!dispatched);
        assert!(pre_err.to_string().contains("before dispatch"), "{pre_err}");

        let mut pre_cancelled = Vec::new();
        dispatched = false;
        let active_err = dispatch_verified_ci(
            target,
            || Ok(expected.clone()),
            |_| {
                dispatched = true;
                Ok(())
            },
            || {
                Ok(vec![
                    json!({"id": 5, "status": "in_progress", "head_sha": drifted}),
                    json!({"id": 6, "status": "completed", "head_sha": drifted}),
                ])
            },
            |id| {
                pre_cancelled.push(id);
                Ok(())
            },
        )
        .unwrap_err();
        assert!(!dispatched);
        assert_eq!(pre_cancelled, [5]);
        assert!(
            active_err.to_string().contains("before dispatch"),
            "{active_err}"
        );

        let mut cancelled = Vec::new();
        let mut captured_payload = None;
        dispatch_verified_ci(
            target,
            || Ok(expected.clone()),
            |payload| {
                captured_payload = Some(payload.clone());
                Ok(())
            },
            || {
                Ok(vec![
                    json!({"id": 1, "status": "completed", "head_sha": drifted}),
                    json!({"id": 2, "status": "queued", "head_sha": expected}),
                ])
            },
            |id| {
                cancelled.push(id);
                Ok(())
            },
        )
        .unwrap();
        assert!(cancelled.is_empty());
        assert_eq!(
            captured_payload,
            Some(json!({
                "ref": "feature/topic",
                "inputs": {
                    "expected_sha": expected,
                },
            }))
        );

        let mut reads = [expected.clone(), drifted.clone()].into_iter();
        let mut list_calls = 0usize;
        let post_err = dispatch_verified_ci(
            DispatchTarget {
                repository: "octocat/kithara",
                branch: "feature/topic",
                expected_sha: &expected,
            },
            || Ok(reads.next().unwrap()),
            |_| Ok(()),
            || {
                list_calls += 1;
                if list_calls == 1 {
                    Ok(Vec::new())
                } else {
                    Ok(vec![
                        json!({"id": 10, "status": "in_progress", "head_sha": drifted}),
                        json!({"id": 11, "status": "completed", "head_sha": drifted}),
                        json!({"id": 12, "status": "queued", "head_sha": expected}),
                    ])
                }
            },
            |id| {
                cancelled.push(id);
                Ok(())
            },
        )
        .unwrap_err();
        assert_eq!(cancelled, [10]);
        assert!(
            post_err.to_string().contains("after dispatch"),
            "{post_err}"
        );

        // ABA: head reverted to `expected_sha` while a mismatched run appears.
        cancelled.clear();
        let mut aba_calls = 0usize;
        let aba_err = dispatch_verified_ci(
            DispatchTarget {
                repository: "octocat/kithara",
                branch: "feature/topic",
                expected_sha: &expected,
            },
            || Ok(expected.clone()),
            |_| Ok(()),
            || {
                aba_calls += 1;
                if aba_calls == 1 {
                    Ok(Vec::new())
                } else {
                    Ok(vec![
                        json!({"id": 20, "status": "queued", "head_sha": drifted}),
                    ])
                }
            },
            |id| {
                cancelled.push(id);
                Ok(())
            },
        )
        .unwrap_err();
        assert_eq!(cancelled, [20]);
        assert!(aba_err.to_string().contains("after dispatch"), "{aba_err}");
    }

    #[test]
    fn workflow_dispatch_runs_paginates_all_pages() {
        let mut requested = Vec::new();
        let runs = workflow_dispatch_runs_pages("octocat/kithara", "feature/topic", |url| {
            requested.push(url.to_string());
            let page: usize = url
                .query_pairs()
                .find_map(|(k, v)| (k == "page").then(|| v.parse().unwrap()))
                .unwrap();
            let count = if page == 1 { 100 } else { 1 };
            let page_runs = (0..count)
                .map(|index| json!({"id": (page - 1) * 100 + index + 1}))
                .collect::<Vec<_>>();
            Ok(json!({
                "total_count": 101,
                "workflow_runs": page_runs,
            }))
        })
        .unwrap();

        assert_eq!(requested.len(), 2);
        assert!(requested[0].contains("branch=feature%2Ftopic"));
        assert!(requested[0].contains("event=workflow_dispatch"));
        assert!(requested[0].contains("per_page=100"));
        assert!(requested[0].contains("page=1"));
        assert!(requested[1].contains("page=2"));
        assert_eq!(runs.len(), 101);
        assert_eq!(runs[100]["id"], 101);
    }
}
