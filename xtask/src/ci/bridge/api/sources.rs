use anyhow::{Context, Result, bail};
use reqwest::Method;
use serde_json::Value;

use super::{
    super::model::{PullRequest, Scope, simple_repository, validate_sha},
    Github, Gitlab,
    client::string_field,
    http::paginated,
};
use crate::consts;

impl Github {
    pub(in crate::ci::bridge) fn workflow_runs(
        &self,
        repository: &str,
        sha: &str,
    ) -> Result<Vec<Value>> {
        self.source_entries(
            repository,
            sha,
            &format!("actions/runs?head_sha={sha}&per_page=100"),
            Some("workflow_runs"),
        )
    }

    pub(in crate::ci::bridge) fn source_statuses(
        &self,
        repository: &str,
        sha: &str,
    ) -> Result<Vec<Value>> {
        self.source_entries(
            repository,
            sha,
            &format!("commits/{sha}/statuses?per_page=100"),
            None,
        )
    }

    pub(in crate::ci::bridge) fn source_check_runs(
        &self,
        repository: &str,
        sha: &str,
    ) -> Result<Vec<Value>> {
        self.source_entries(
            repository,
            sha,
            &format!("commits/{sha}/check-runs?filter=latest&per_page=100"),
            Some("check_runs"),
        )
    }

    fn source_entries(
        &self,
        repository: &str,
        sha: &str,
        path: &str,
        field: Option<&str>,
    ) -> Result<Vec<Value>> {
        if !simple_repository(repository) || !validate_sha(sha) {
            bail!("invalid GitHub source repository or head SHA");
        }
        paginated(
            |page| {
                self.request(
                    &Method::GET,
                    &format!("/repos/{repository}/{path}&page={page}"),
                    None,
                )
            },
            field,
        )
    }
}

impl Gitlab {
    pub(in crate::ci::bridge) fn pipeline(&self, pipeline_id: u64) -> Result<Value> {
        self.request(&Method::GET, &format!("pipelines/{pipeline_id}"), None)
    }

    pub(in crate::ci::bridge) fn pipeline_child(&self, downstream: &Value) -> Result<Value> {
        if downstream["project_id"].as_u64() != Some(self.config.gitlab_project_id) {
            bail!("GitLab downstream pipeline belongs to another project");
        }
        let id = downstream["id"]
            .as_u64()
            .context("GitLab downstream pipeline has no id")?;
        let child = self.pipeline(id)?;
        if child["id"].as_u64() != Some(id) {
            bail!("GitLab returned another downstream pipeline");
        }
        Ok(child)
    }

    pub(in crate::ci::bridge) fn pipeline_jobs(&self, pipeline_id: u64) -> Result<Vec<Value>> {
        self.pipeline_entries(pipeline_id, "jobs?include_retried=false")
    }

    pub(in crate::ci::bridge) fn pipeline_bridges(&self, pipeline_id: u64) -> Result<Vec<Value>> {
        self.pipeline_entries(pipeline_id, "bridges?")
    }

    /// The jobs of a verification's downstream pipelines.
    pub(in crate::ci::bridge) fn downstream_jobs(
        &self,
        pipeline_id: u64,
    ) -> Result<DownstreamJobs> {
        let mut jobs = Vec::new();
        for bridge in self.pipeline_bridges(pipeline_id)? {
            if bridge["downstream_pipeline"].is_null() {
                continue;
            }
            let child = self.pipeline_child(&bridge["downstream_pipeline"])?;
            let id = child["id"]
                .as_u64()
                .context("GitLab child pipeline has no id")?;
            jobs.extend(self.pipeline_jobs(id)?);
        }
        Ok(DownstreamJobs(jobs))
    }

    fn pipeline_entries(&self, pipeline_id: u64, entries: &str) -> Result<Vec<Value>> {
        paginated(
            |page| {
                self.request(
                    &Method::GET,
                    &format!("pipelines/{pipeline_id}/{entries}&per_page=100&page={page}"),
                    None,
                )
            },
            None,
        )
    }
}

/// The jobs a verification ran below its parent pipeline.
pub(in crate::ci::bridge) struct DownstreamJobs(Vec<Value>);

impl DownstreamJobs {
    /// Every failed gating job. When the verdict failed, this includes failed
    /// judged lanes beside it. The verdict read their reports; an unheld lane
    /// is red on its own.
    pub(in crate::ci::bridge) fn failed(&self) -> Result<Vec<String>> {
        let mut gating = Vec::new();
        let mut judged = Vec::new();
        for job in &self.0 {
            if job["status"].as_str() != Some("failed") {
                continue;
            }
            let name = job["name"]
                .as_str()
                .context("GitLab job has no name")?
                .to_owned();
            if job["allow_failure"].as_bool() == Some(true) {
                judged.push(name);
            } else {
                gating.push(name);
            }
        }
        if gating.iter().any(|name| name == consts::VERDICT_JOB) {
            gating.extend(judged);
        }
        gating.sort();
        gating.dedup();
        Ok(gating)
    }

    /// Every job that finished with success. Skipped, manual, canceled, failed
    /// and unfinished jobs are not evidence that the draft answered for them.
    pub(in crate::ci::bridge) fn succeeded(&self) -> Result<Vec<String>> {
        let mut names = Vec::new();
        for job in &self.0 {
            if job["status"].as_str() != Some("success") {
                continue;
            }
            names.push(
                job["name"]
                    .as_str()
                    .context("GitLab job has no name")?
                    .to_owned(),
            );
        }
        names.sort();
        names.dedup();
        Ok(names)
    }

    /// Every job of a stopped run that did not pass: failed, stopped or never
    /// started. Failed judged lanes are included because the rerun verdict
    /// expects only the lanes named to it.
    /// Optional unclicked manual offers (`status == "manual"` with
    /// `allow_failure: true`) stay excluded so cancelled-run retries repeat
    /// only unpassed required work.
    pub(in crate::ci::bridge) fn unpassed(&self) -> Result<Vec<String>> {
        let mut names = Vec::new();
        for job in &self.0 {
            let status = job["status"].as_str();
            if status == Some("success")
                || (status == Some("manual") && job["allow_failure"].as_bool() == Some(true))
            {
                continue;
            }
            names.push(
                job["name"]
                    .as_str()
                    .context("GitLab job has no name")?
                    .to_owned(),
            );
        }
        names.sort();
        names.dedup();
        Ok(names)
    }
}

fn positive_u64(value: Option<&Value>) -> Option<u64> {
    value.and_then(Value::as_u64).filter(|id| *id > 0)
}

pub(super) fn pull_request(value: &Value) -> Result<PullRequest> {
    let number = value["number"]
        .as_u64()
        .context("GitHub pull response has no numeric number")?;
    let head_sha = string_field(value, &["head", "sha"], "GitHub pull head SHA")?;
    let head_branch = string_field(value, &["head", "ref"], "GitHub pull head branch")?;
    let head_repository = value
        .pointer("/head/repo/full_name")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let head_repository_owner_id = positive_u64(value.pointer("/head/repo/owner/id"));
    let head_repo_id = positive_u64(value.pointer("/head/repo/id"));
    let base_repo_id = positive_u64(value.pointer("/base/repo/id"));
    let head_is_base_repository = base_repo_id.is_some() && head_repo_id == base_repo_id;
    let author_id = positive_u64(value.pointer("/user/id"))
        .context("GitHub pull response has no positive numeric user id")?;
    let author = string_field(value, &["user", "login"], "GitHub pull author login")?;
    let draft = value["draft"]
        .as_bool()
        .context("GitHub pull response has no draft flag")?;
    let tests = xtask::ci::github::pr_tests_block(value["body"].as_str().unwrap_or_default())
        .map_err(|error| error.to_string());
    Ok(PullRequest {
        number,
        head_sha,
        head_repository,
        head_repository_owner_id,
        head_is_base_repository,
        head_branch,
        scope: if draft { Scope::Draft } else { Scope::Full },
        author_id,
        author,
        tests,
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn job(name: &str, status: &str, allow_failure: bool) -> Value {
        json!({"name": name, "status": status, "allow_failure": allow_failure})
    }

    #[test]
    fn a_judged_lane_is_red_only_through_a_failed_verdict() {
        let lanes = [
            job("apple:test", "failed", true),
            job("linux:lint", "failed", false),
            job("apple:lint", "success", false),
        ];
        assert_eq!(
            DownstreamJobs(lanes.to_vec()).failed().unwrap(),
            ["linux:lint"]
        );

        let judged = [lanes.as_slice(), &[job("verdict", "failed", false)]].concat();
        assert_eq!(
            DownstreamJobs(judged).failed().unwrap(),
            ["apple:test", "linux:lint", "verdict"]
        );
    }

    #[test]
    fn a_stopped_run_answers_only_for_the_jobs_that_passed() {
        let jobs = [
            job("apple:lint", "success", false),
            job("apple:test", "failed", true),
            job("linux:arch", "manual", true),
            job("manual-blocking", "manual", false),
            job("linux:lint", "canceled", false),
            job("verdict", "created", false),
        ];
        assert_eq!(
            DownstreamJobs(jobs.to_vec()).unpassed().unwrap(),
            ["apple:test", "linux:lint", "manual-blocking", "verdict"]
        );
    }

    #[test]
    fn only_successful_draft_jobs_are_reuse_evidence() {
        let jobs = [
            job("apple:lint", "success", false),
            job("apple:test", "failed", true),
            job("linux:arch", "manual", true),
            job("linux:lint", "canceled", false),
            job("web:chromium", "skipped", false),
            job("verdict", "created", false),
            job("linux:msrv", "success", true),
        ];
        assert_eq!(
            DownstreamJobs(jobs.to_vec()).succeeded().unwrap(),
            ["apple:lint", "linux:msrv"]
        );
    }
}
