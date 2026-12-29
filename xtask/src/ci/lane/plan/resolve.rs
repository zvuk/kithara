use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context, Result, ensure};
use serde::Serialize;
use serde_json::{Value, json};

use super::{
    catalog::{Catalog, CheckDefinition, canonical_digest, commands, normalize_kind},
    request::{PlacementMode, PlanRequest, PlanningPolicy, Platform, Pool, Purpose},
};
use crate::{
    affected::ready_clock_filter,
    ci::{
        lane::{declared, select::Fleet},
        run::PipelineKind,
    },
    config::CiProjectConfig,
    consts,
};

#[derive(Serialize)]
pub(super) struct Check {
    pub(super) id: String,
    pub(super) definition: String,
    pub(super) purpose: Purpose,
    pub(super) platform: Platform,
    pub(super) expected_tree: String,
    pub(super) timeout_minutes: u32,
    pub(super) reports: BTreeSet<String>,
    pub(super) needs: BTreeSet<String>,
    pub(super) contract: Value,
    pub(super) digest: String,
    pub(super) narrow: Option<String>,
}

#[derive(Serialize)]
pub(super) struct Admission {
    pub(super) check: String,
    pub(super) pool: String,
}

#[derive(Serialize)]
pub(super) struct Plan {
    schema: u32,
    pub(super) request: PlanRequest,
    catalog_digest: String,
    pub(super) contract_digest: String,
    pub(super) generation: String,
    pub(super) checks: BTreeMap<String, Check>,
    graph: Value,
    pub(super) availability: BTreeMap<String, Pool>,
    pub(super) providers: BTreeMap<Fleet, Vec<Admission>>,
}

pub(super) fn resolve(
    catalog: &Catalog,
    config: &CiProjectConfig,
    request: PlanRequest,
    policy: &PlanningPolicy,
) -> Result<Plan> {
    policy.validate()?;
    let request = request.normalized()?;
    let fingerprint = validate_inputs(catalog, &request, policy)?;
    validate_acyclic(catalog.checks.iter().map(|(id, check)| (id, &check.needs)))?;
    let selected = select_checks(catalog, config, &request)?;
    let checks = instantiate_checks(catalog, config, &request, policy, &selected)?;
    validate_acyclic(checks.iter().map(|(id, check)| (id, &check.needs)))?;
    ensure!(
        policy
            .qualification
            .iter()
            .all(|id| checks.contains_key(id)),
        "qualification names checks outside this selected plan"
    );
    let contract_digest = canonical_digest(&json!({"request":request,"checks":checks}))?;
    let providers = admit_checks(catalog, &checks, policy)?;
    let availability = policy.pools.clone();
    let generation = canonical_digest(&json!({"contract":contract_digest,"policy":policy}))?;
    let graph = json!({"definitions":catalog.checks,"entrypoints":catalog.bindings,"non_validation":"comparison only; separate execution authority"});
    Ok(Plan {
        schema: 1,
        request,
        catalog_digest: fingerprint,
        contract_digest,
        generation,
        checks,
        graph,
        availability,
        providers,
    })
}

/// Freeze Ready coverage in the trusted policy, including full suites.
pub(super) fn freeze_ready_narrow(
    catalog: &Catalog,
    config: &CiProjectConfig,
    policy: &mut PlanningPolicy,
    plan: &mut Plan,
) -> Result<()> {
    ensure!(
        policy.ready_narrow.is_none(),
        "placement requires an unbound Ready selection"
    );
    let selected = plan
        .checks
        .values()
        .map(|check| check.definition.clone())
        .collect();
    policy.ready_narrow = Some(ready_lane_narrow(catalog, config, &plan.request, &selected));
    bind_ready_narrow(catalog, config, policy, plan)
}

pub(super) fn bind_ready_narrow(
    catalog: &Catalog,
    config: &CiProjectConfig,
    policy: &PlanningPolicy,
    plan: &mut Plan,
) -> Result<()> {
    let selected = plan
        .checks
        .values()
        .map(|check| check.definition.clone())
        .collect::<BTreeSet<_>>();
    let lane_narrow = if let Some(filters) = &policy.ready_narrow {
        ensure!(
            filters.is_empty()
                || (plan.request.kind == PipelineKind::MergeRequest
                    && plan.request.changed_paths.is_some()
                    && plan.request.narrow.is_none()
                    && !plan.request.full
                    && filters.keys().all(|lane| selected.contains(lane))),
            "frozen Ready filters differ from selected coverage"
        );
        filters.clone()
    } else {
        ready_lane_narrow(catalog, config, &plan.request, &selected)
    };
    if lane_narrow.is_empty() && policy.ready_narrow.is_none() {
        return Ok(());
    }
    for check in plan.checks.values_mut() {
        let Some(filter) = lane_narrow.get(&check.definition) else {
            continue;
        };
        check.narrow = Some(filter.clone());
        check.contract["selection"]["narrow"] = json!(filter);
        check.digest = canonical_digest(&check.contract)?;
    }
    plan.contract_digest = canonical_digest(&json!({"request":plan.request,"checks":plan.checks}))?;
    plan.generation = canonical_digest(&json!({"contract":plan.contract_digest,"policy":policy}))?;
    Ok(())
}

fn validate_inputs(
    catalog: &Catalog,
    request: &PlanRequest,
    policy: &PlanningPolicy,
) -> Result<String> {
    if let Some(body) = &request.draft_tests {
        kithara_devtools::test::validate_pr_tests(&catalog.root, body)?;
    }
    let fingerprint = catalog.fingerprint()?;
    for (id, axis) in &policy.portable {
        ensure!(
            policy.platforms.contains(axis)
                && catalog.checks.get(id).is_some_and(|check| {
                    check.platforms.len() > 1 && check.platforms.contains(&axis.os)
                }),
            "invalid platform for portable check {id}"
        );
    }
    ensure!(
        policy.catalog_digest == fingerprint,
        "candidate catalog differs from trusted policy; refusing weakened or drifted contracts"
    );
    ensure!(
        request.identity.policy_revision == policy.revision,
        "request cannot choose another trusted policy revision"
    );
    ensure!(
        policy.inherited_timeouts.keys().all(|id| catalog
            .checks
            .get(id)
            .is_some_and(|check| check.timeout_minutes.is_none())),
        "trusted inherited timeouts cannot override declared budgets or name unknown checks"
    );
    ensure!(
        request
            .only
            .iter()
            .all(|id| catalog.checks.contains_key(id)),
        "request names an unknown check"
    );
    for (id, parameters) in &request.parameters {
        let check = catalog
            .checks
            .get(id)
            .with_context(|| format!("parameters name unknown check {id}"))?;
        ensure!(
            parameters
                .keys()
                .all(|name| check.parameters.contains(name)),
            "{id} has unsupported command parameters"
        );
    }
    Ok(fingerprint)
}

fn matches_changed_paths(check: &CheckDefinition, request: &PlanRequest) -> Result<bool> {
    if !request.only.is_empty()
        || request.full
        || request.kind.is_full()
        || check.path_globs.is_empty()
    {
        return Ok(true);
    }
    let Some(paths) = &request.changed_paths else {
        return Ok(true);
    };
    let globs = check
        .path_globs
        .iter()
        .map(|value| glob::Pattern::new(value))
        .collect::<std::result::Result<Vec<_>, _>>()?;
    Ok(globs
        .iter()
        .any(|pattern| paths.iter().any(|path| pattern.matches(path))))
}

fn select_checks(
    catalog: &Catalog,
    config: &CiProjectConfig,
    request: &PlanRequest,
) -> Result<BTreeSet<String>> {
    let mut selected = BTreeSet::new();
    for (id, check) in &catalog.checks {
        if !check.kind.validates() {
            continue;
        }
        if !check.needs.is_empty() {
            continue;
        }
        if !request.only.is_empty() {
            if !request.only.contains(id) {
                continue;
            }
        } else if !request.full && !check.kinds.contains(request.kind.name()) {
            continue;
        }
        if !matches_changed_paths(check, request)? {
            continue;
        }
        if let Some(lane) = config.lanes.get(id)
            && !declared::runs_anything(
                lane,
                request.kind,
                request.narrow.as_deref(),
                &catalog.root,
                &catalog.project,
                request.draft_tests.as_deref(),
            )?
        {
            continue;
        }
        selected.insert(id.clone());
    }
    loop {
        let mut consumers = Vec::new();
        for (id, check) in &catalog.checks {
            if check.kind.validates()
                && !selected.contains(id)
                && !check.needs.is_empty()
                && check.needs.iter().any(|need| selected.contains(need))
                && (request.full
                    || request.only.contains(id)
                    || (!request.only.is_empty() && config.lanes.contains_key(id))
                    || check.kinds.contains(request.kind.name()))
                && matches_changed_paths(check, request)?
            {
                consumers.push(id.clone());
            }
        }
        if consumers.is_empty() {
            break;
        }
        selected.extend(consumers);
    }
    ensure!(
        request.only.iter().all(|id| selected.contains(id)),
        "explicit check has no applicable validation or selected predecessor"
    );
    ensure!(
        !selected.is_empty(),
        "request selected no validation contracts"
    );
    for id in &selected {
        let check = &catalog.checks[id];
        ensure!(
            check.needs.is_empty() || check.needs.iter().any(|need| selected.contains(need)),
            "{id} has no selected predecessor"
        );
    }
    Ok(selected)
}

fn ready_lane_narrow(
    catalog: &Catalog,
    config: &CiProjectConfig,
    request: &PlanRequest,
    selected: &BTreeSet<String>,
) -> BTreeMap<String, String> {
    let mut narrow = BTreeMap::new();
    if request.narrow.is_some()
        || request.full
        || request.kind != PipelineKind::MergeRequest
        || request.changed_paths.is_none()
    {
        return narrow;
    }
    for lane in consts::READY_CLOCK_LANES {
        if !selected.contains(*lane) {
            continue;
        }
        if let Some(filter) = ready_clock_filter(
            &catalog.root,
            &catalog.project,
            config,
            lane,
            request.kind,
            &request.identity.base,
            request.changed_paths.as_deref(),
        ) {
            narrow.insert((*lane).to_owned(), filter);
        }
    }
    narrow
}

fn instantiate_checks(
    catalog: &Catalog,
    config: &CiProjectConfig,
    request: &PlanRequest,
    policy: &PlanningPolicy,
    selected: &BTreeSet<String>,
) -> Result<BTreeMap<String, Check>> {
    let test_and_build_digest = canonical_digest(&catalog.build_and_test)?;
    let pins_digest = canonical_digest(&catalog.pins)?;
    let mut checks = BTreeMap::new();
    for id in selected {
        let definition = &catalog.checks[id];
        let timeout_minutes = match definition.timeout_minutes {
            Some(value) => value,
            None => *policy.inherited_timeouts.get(id).with_context(|| {
                format!(
                    "{id} requires its existing inherited timeout to be frozen by trusted policy"
                )
            })?,
        };
        ensure!(timeout_minutes > 0, "{id} has no valid time budget");
        for platform in policy.platforms.iter().filter(|platform| {
            definition.platforms.contains(&platform.os)
                && policy.portable.get(id).is_none_or(|axis| axis == *platform)
                && definition
                    .capabilities
                    .iter()
                    .filter_map(|cap| cap.strip_prefix("arch:"))
                    .all(|arch| arch == platform.arch)
        }) {
            for (purpose, tree) in &request.identity.expected_trees {
                let key = check_id(id, *purpose, platform);
                let mut contract = definition.contract.clone();
                if let Some(lane) = config.lanes.get(id) {
                    contract["steps"] = commands(lane, normalize_kind(request.kind.name()));
                }
                let narrow = request.narrow.clone();
                let contract = json!({"definition":contract,"parameters":request.parameters.get(id),"verification":request.identity,"context":request.kind,"test_and_build_digest":test_and_build_digest,"pins_digest":pins_digest,"selection":{"narrow":narrow,"draft_tests":request.draft_tests},"job_retries":0,"timeout_minutes":timeout_minutes,"purpose":purpose,"platform":platform,"tree":tree});
                let needs = definition.needs.intersection(selected).cloned().collect();
                let check = Check {
                    id: key.clone(),
                    definition: id.clone(),
                    purpose: *purpose,
                    platform: platform.clone(),
                    expected_tree: tree.clone(),
                    timeout_minutes,
                    reports: definition.reports.clone(),
                    needs,
                    digest: canonical_digest(&contract)?,
                    contract,
                    narrow,
                };
                checks.insert(key, check);
            }
        }
        ensure!(
            checks.values().any(|check| check.definition == *id),
            "trusted platform axes cannot carry required check {id}"
        );
    }
    let dependencies: BTreeMap<_, _> = checks
        .iter()
        .map(|(id, check)| {
            let needs = checks
                .iter()
                .filter(|(_, producer)| {
                    check.needs.contains(&producer.definition) && producer.purpose == check.purpose
                })
                .map(|(id, _)| id.clone())
                .collect();
            (id.clone(), needs)
        })
        .collect();
    for (id, needs) in dependencies {
        let check = checks.get_mut(&id).context("planned check")?;
        check.needs = needs;
        check.contract["selected_dependencies"] = serde_json::to_value(&check.needs)?;
        check.digest = canonical_digest(&check.contract)?;
    }
    Ok(checks)
}

fn admit_checks(
    catalog: &Catalog,
    checks: &BTreeMap<String, Check>,
    policy: &PlanningPolicy,
) -> Result<BTreeMap<Fleet, Vec<Admission>>> {
    let mut providers = BTreeMap::from([(Fleet::Github, Vec::new()), (Fleet::Gitlab, Vec::new())]);
    for (id, check) in checks {
        let pools = policy
            .assignments
            .get(id)
            .with_context(|| format!("required check has no execution owner: {id}"))?;
        let dual =
            policy.mode == PlacementMode::DualQualification && policy.qualification.contains(id);
        ensure!(
            pools.len() == if dual { 2 } else { 1 },
            "{id} must have exactly one ordinary owner or two explicitly qualified owners"
        );
        let mut seen = BTreeSet::new();
        for name in pools {
            let pool = policy
                .pools
                .get(name)
                .with_context(|| format!("{id} references unknown pool {name}"))?;
            ensure!(
                seen.insert(pool.provider),
                "{id} has conflicting provider ownership"
            );
            ensure!(
                pool.enabled,
                "required check {id} is blocked: pool {name} disabled; no job admitted"
            );
            ensure!(
                pool.platform == check.platform,
                "{id} requires another platform/architecture"
            );
            ensure!(
                catalog.checks[&check.definition]
                    .capabilities
                    .is_subset(&pool.capabilities),
                "required check {id} is blocked: pool {name} lacks capabilities"
            );
            ensure!(
                policy.mode != PlacementMode::GitlabOnly || pool.provider == Fleet::Gitlab,
                "GitLab-only placement cannot require GitHub execution"
            );
            providers
                .get_mut(&pool.provider)
                .context("known provider")?
                .push(Admission {
                    check: id.clone(),
                    pool: name.clone(),
                });
        }
    }
    Ok(providers)
}

fn check_id(id: &str, purpose: Purpose, platform: &Platform) -> String {
    let purpose = match purpose {
        Purpose::SourceHead => "source-head",
        Purpose::Merge => "merge",
        Purpose::Revision => "revision",
    };
    format!("{id}@{purpose}/{}", platform.key())
}

fn validate_acyclic<'a>(
    dependencies: impl Iterator<Item = (&'a String, &'a BTreeSet<String>)>,
) -> Result<()> {
    let checks: BTreeMap<_, _> = dependencies
        .map(|(id, needs)| (id.clone(), needs))
        .collect();
    let mut remaining: BTreeSet<_> = checks.keys().cloned().collect();
    while !remaining.is_empty() {
        let ready: Vec<_> = remaining
            .iter()
            .filter(|id| checks[*id].iter().all(|need| !remaining.contains(need)))
            .cloned()
            .collect();
        ensure!(!ready.is_empty(), "plan contains a dependency cycle");
        for id in ready {
            remaining.remove(&id);
        }
    }
    Ok(())
}
