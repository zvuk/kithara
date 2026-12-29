use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{
    PlanRequest, PlanningPolicy, Purpose,
    catalog::Catalog,
    frontend,
    request::{PlacementMode, Platform},
    resolve::{Check, Plan, freeze_ready_narrow, resolve},
};
use crate::{
    ci::{PipelineKind, lane::select::Fleet, verdict},
    config::{CiProjectConfig, KitharaExt},
};

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::ci) struct NativePool {
    pub(in crate::ci) provider: Fleet,
    pub(in crate::ci) platform: Platform,
    pub(in crate::ci) runners: BTreeSet<u64>,
}

pub(in crate::ci) type Routes = BTreeMap<String, NativePool>;

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(in crate::ci) struct Assignment {
    pub(in crate::ci) provider: Fleet,
    pub(in crate::ci) pool: String,
    pub(in crate::ci) runners: BTreeSet<u64>,
    pub(in crate::ci) digest: String,
    pub(in crate::ci) jobs: BTreeSet<String>,
    pub(in crate::ci) acceptance: String,
    pub(in crate::ci) reports: BTreeSet<String>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(in crate::ci) struct FrozenPlan {
    pub(in crate::ci) request: PlanRequest,
    pub(in crate::ci) policy: String,
    pub(in crate::ci) generation: String,
    pub(in crate::ci) contract: String,
    pub(in crate::ci) checks: BTreeMap<String, Assignment>,
    pub(in crate::ci) gitlab: BTreeMap<String, String>,
    pub(in crate::ci) github: Option<String>,
}

pub(in crate::ci) fn freeze(
    root: &Path,
    request: PlanRequest,
    policy: &PlanningPolicy,
    routes: &Routes,
    github_control: bool,
) -> Result<FrozenPlan> {
    let ci = KitharaExt::load(root)?.ci;
    ci.validate()?;
    let catalog = Catalog::load(root, &ci)?;
    freeze_catalog(&catalog, &ci, request, policy, routes, github_control)
}

pub(super) fn freeze_catalog(
    catalog: &Catalog,
    ci: &CiProjectConfig,
    request: PlanRequest,
    policy: &PlanningPolicy,
    routes: &Routes,
    github_control: bool,
) -> Result<FrozenPlan> {
    let mut policy = policy.clone();
    let mut plan = resolve(catalog, ci, request, &policy)?;
    freeze_ready_narrow(catalog, ci, &mut policy, &mut plan)?;
    let project = |provider| frontend::project(catalog, ci, &plan, provider, None, None, false);
    let gitlab = project(Fleet::Gitlab)?;
    let github = project(Fleet::Github)?;
    let mut variables: BTreeMap<String, String> =
        serde_json::from_value(gitlab["variables"].clone())?;
    let mut checks = BTreeMap::new();
    let mut owners = BTreeSet::new();
    for (provider, admissions) in &plan.providers {
        for admission in admissions {
            let check = &plan.checks[&admission.check];
            let definition = &check.definition;
            let route = routes
                .get(&admission.pool)
                .context("unqualified native pool")?;
            ensure!(
                route.provider == *provider
                    && route.platform == check.platform
                    && !route.runners.is_empty()
                    && !route.runners.contains(&0)
                    && routes.values().all(|other| {
                        other.provider != *provider
                            || other.platform == route.platform
                            || other.runners.is_disjoint(&route.runners)
                    }),
                "native runner qualification differs for {}",
                admission.pool
            );
            let jobs = match (*provider, check.purpose) {
                (Fleet::Gitlab, Purpose::Merge) => {
                    if ci
                        .lanes
                        .get(definition)
                        .and_then(|lane| lane.gitlab.pool.as_deref())
                        == Some(".linux-pool")
                    {
                        ensure!(
                            route.platform.os == "linux",
                            "non-Linux route for {definition}"
                        );
                    }
                    for report in &check.reports {
                        verdict::report_artifact_file(definition, report)?;
                    }
                    gitlab_jobs(catalog, definition)
                }
                (Fleet::Github, Purpose::SourceHead) => {
                    ensure!(
                        check.reports.is_empty(),
                        "no GitHub report binding for {definition}"
                    );
                    BTreeSet::from([github_job(ci, &github, check)?])
                }
                _ => anyhow::bail!("no isolated native checkout for {}", admission.check),
            };
            ensure!(!jobs.is_empty(), "{definition} has no native job");
            ensure!(
                check.reports.is_empty()
                    || jobs.iter().filter(|name| !name.ends_with("-build")).count() == 1,
                "ambiguous report producer for {definition}"
            );
            for job in &jobs {
                ensure!(
                    owners.insert((*provider, job.clone())),
                    "ambiguous native job: {job}"
                );
            }
            let acceptance = check.contract["definition"]["semantics"]["acceptance"]
                .as_str()
                .context("missing check acceptance policy")?;
            ensure!(
                acceptance == "native-exit",
                "no native evidence binding for {definition} policy {acceptance}"
            );
            let assignment = Assignment {
                provider: *provider,
                pool: admission.pool.clone(),
                runners: route.runners.clone(),
                digest: check.digest.clone(),
                jobs,
                acceptance: acceptance.to_owned(),
                reports: check.reports.clone(),
            };
            ensure!(
                checks.insert(check.id.clone(), assignment).is_none(),
                "qualification needs separate native receipts"
            );
        }
    }
    ensure!(
        !plan.providers[&Fleet::Gitlab].is_empty() && checks.len() == plan.checks.len(),
        "bridge placement needs GitLab verification and complete coverage"
    );
    ensure!(
        github_control
            || (policy.mode == PlacementMode::GitlabOnly
                && plan.providers[&Fleet::Github].is_empty()),
        "only a GitLab-only policy can omit hosted control"
    );
    if let Some(reports) = required_reports(&plan) {
        ensure!(
            plan.request.kind != PipelineKind::Branch,
            "Draft has no report verdict"
        );
        variables.insert("KITHARA_REQUIRED_CHECKS".into(), reports);
    }
    let compact = github_control
        .then(|| frontend::compact_projection(&github))
        .transpose()?;
    Ok(FrozenPlan {
        contract: plan.contract_digest,
        generation: plan.generation,
        request: plan.request,
        policy: serde_json::to_string(&policy)?,
        checks,
        gitlab: variables,
        github: compact.as_ref().map(serde_json::to_string).transpose()?,
    })
}

pub(super) fn required_reports(plan: &Plan) -> Option<String> {
    let names = plan.providers[&Fleet::Gitlab]
        .iter()
        .map(|admission| &plan.checks[&admission.check])
        .filter(|check| !check.reports.is_empty())
        .map(|check| check.definition.as_str())
        .collect::<BTreeSet<_>>();
    (!names.is_empty()).then(|| names.into_iter().collect::<Vec<_>>().join(","))
}

fn gitlab_jobs(catalog: &Catalog, definition: &str) -> BTreeSet<String> {
    catalog
        .bindings
        .iter()
        .filter(|(native, targets)| native.starts_with(".gitlab/") && targets.contains(definition))
        .filter_map(|(native, _)| native.split_once("::").map(|(_, job)| job.to_owned()))
        .collect()
}

fn github_job(ci: &CiProjectConfig, projection: &Value, check: &Check) -> Result<String> {
    if check.definition == "deep-ui" {
        return Ok("UI / UI tests and host parity".into());
    }
    let role = match ci
        .lanes
        .get(&check.definition)
        .map(|lane| lane.role.as_str())
    {
        Some("gate") => "Gate",
        Some("platforms") => "Platforms",
        Some("quality") => "Quality",
        Some("deep") => "Deep",
        _ => anyhow::bail!("no hosted workflow for {}", check.definition),
    };
    for (wave, job) in [
        ("matrix", "lane"),
        ("dependent", "dependent lane"),
        ("dependent_final", "final dependent lane"),
    ] {
        if projection[wave]
            .as_array()
            .context("missing workflow wave")?
            .iter()
            .any(|entry| entry["claim"] == check.id)
        {
            return Ok(format!("{role} / {job} / {}", check.definition));
        }
    }
    anyhow::bail!("check {} has no native matrix job", check.id)
}
