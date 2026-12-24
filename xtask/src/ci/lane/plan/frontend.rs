//! Native projections consume a resolved plan without selecting coverage again.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};

use super::{catalog::Catalog, resolve::Plan};
use crate::{
    ci::lane::select::{Fleet, github_runner},
    config::CiProjectConfig,
    consts,
};

pub(crate) fn admission_variable(name: &str) -> String {
    format!(
        "KITHARA_ADMIT_{}",
        name.replace('-', "_").to_ascii_uppercase()
    )
}

fn narrow_variable(name: &str) -> String {
    format!(
        "KITHARA_NARROW_{}",
        name.replace('-', "_").to_ascii_uppercase()
    )
}

fn narrow_origin_variable(name: &str) -> String {
    format!(
        "KITHARA_NARROW_ORIGIN_{}",
        name.replace('-', "_").to_ascii_uppercase()
    )
}

pub(super) fn compact_projection(resolved: &Value) -> Result<Value> {
    let provider = resolved["provider"]
        .as_str()
        .context("projection missing provider")?;
    let plan = &resolved["plan"];
    let github_checks: Vec<Value> = plan["providers"]["github"]
        .as_array()
        .context("projection missing github provider admissions")?
        .iter()
        .map(|entry| entry["check"].clone())
        .collect();
    let checks = plan["checks"]
        .as_object()
        .context("projection missing checks")?;
    let narrow = checks
        .iter()
        .filter_map(|(id, check)| {
            check["narrow"]
                .as_str()
                .map(|filter| (id.clone(), Value::String(filter.to_owned())))
        })
        .collect::<serde_json::Map<_, _>>();
    let narrow_origin = checks
        .iter()
        .filter_map(|(id, check)| {
            check["narrow_origin"]
                .as_str()
                .map(|origin| (id.clone(), Value::String(origin.to_owned())))
        })
        .collect::<serde_json::Map<_, _>>();
    Ok(json!({
        "provider": provider,
        "plan": {
            "generation": plan["generation"],
            "contract_digest": plan["contract_digest"],
            "catalog_digest": plan["catalog_digest"],
            "request": {
                "identity": plan["request"]["identity"],
                "kind": plan["request"]["kind"],
                "parameters": plan["request"]["parameters"],
            },
            "providers": {
                "github": github_checks,
            },
            "narrow": narrow,
            "narrow_origin": narrow_origin,
        },
        "admission": resolved["admission"],
    }))
}

pub(super) fn verify_projection(resolved: &Value, supplied: &Value) -> Result<()> {
    let compact = compact_projection(resolved)?;
    ensure!(
        resolved == supplied || &compact == supplied,
        "native projection differs from the resolved request and policy"
    );
    Ok(())
}

pub(super) fn verify_gitlab_env(resolved: &Value) -> Result<()> {
    let vars: BTreeMap<String, String> = std::env::vars().collect();
    verify_gitlab_vars(resolved, &vars)
}

pub(super) fn verify_gitlab_vars(resolved: &Value, vars: &BTreeMap<String, String>) -> Result<()> {
    let expected = resolved["variables"]
        .as_object()
        .context("GitLab projection missing variables")?;
    for (key, value) in expected {
        if key.starts_with("KITHARA_ADMIT_") {
            let want = value
                .as_str()
                .with_context(|| format!("GitLab projection variable {key} must be a string"))?;
            let actual = vars
                .get(key)
                .with_context(|| format!("missing frozen admission flag: {key}"))?;
            ensure!(
                actual == want,
                "frozen admission flag {key} does not match the resolved plan"
            );
        }
    }
    for key in vars.keys() {
        if key.starts_with("KITHARA_ADMIT_") {
            ensure!(
                expected.contains_key(key),
                "unexpected frozen admission flag: {key}"
            );
        }
    }
    if let Some(kind) = vars
        .get("KITHARA_PIPELINE_KIND")
        .filter(|value| !value.is_empty())
    {
        let want = expected
            .get("KITHARA_PIPELINE_KIND")
            .and_then(Value::as_str)
            .context("GitLab projection missing KITHARA_PIPELINE_KIND")?;
        ensure!(
            kind == want,
            "KITHARA_PIPELINE_KIND does not match the resolved plan"
        );
    }
    let want_narrow = expected.get("KITHARA_NARROW").and_then(Value::as_str);
    let actual_narrow = vars
        .get("KITHARA_NARROW")
        .map(String::as_str)
        .filter(|value| !value.is_empty());
    ensure!(
        actual_narrow == want_narrow,
        "KITHARA_NARROW does not match the resolved plan"
    );
    for (key, value) in expected {
        if !key.starts_with("KITHARA_NARROW_") {
            continue;
        }
        let want = value
            .as_str()
            .with_context(|| format!("GitLab projection variable {key} must be a string"))?;
        let actual = vars
            .get(key)
            .map(String::as_str)
            .filter(|value| !value.is_empty())
            .with_context(|| format!("missing frozen narrow flag: {key}"))?;
        ensure!(actual == want, "{key} does not match the resolved plan");
    }
    for key in vars.keys() {
        if key.starts_with("KITHARA_NARROW_") {
            ensure!(
                expected.contains_key(key),
                "unexpected frozen narrow flag: {key}"
            );
        }
    }
    let want_pr_tests = expected
        .get("KITHARA_PR_TESTS")
        .and_then(Value::as_str)
        .context("GitLab projection missing KITHARA_PR_TESTS")?;
    let actual_pr_tests = vars.get("KITHARA_PR_TESTS").map_or("", String::as_str);
    ensure!(
        actual_pr_tests == want_pr_tests,
        "KITHARA_PR_TESTS does not match the resolved plan"
    );
    Ok(())
}

pub(super) fn gitlab_dotenv(resolved: &Value) -> Result<String> {
    let variables = resolved["variables"]
        .as_object()
        .context("GitLab projection missing variables")?;
    let mut output = String::from("KITHARA_PLAN_VERIFIED=1\n");
    for (key, value) in variables {
        let value = value
            .as_str()
            .with_context(|| format!("GitLab projection variable {key} must be a string"))?;
        if value.contains('\n') || value.contains('\r') {
            ensure!(
                key == "KITHARA_PR_TESTS",
                "GitLab dotenv variable {key} cannot contain newlines"
            );
            continue;
        }
        output.push_str(key);
        output.push('=');
        output.push_str(value);
        output.push('\n');
    }
    Ok(output)
}

pub(super) fn project(
    catalog: &Catalog,
    config: &CiProjectConfig,
    plan: &Plan,
    provider: Fleet,
    entrypoint: Option<&str>,
    role: Option<&str>,
    priority: bool,
) -> Result<Value> {
    ensure!(
        role.is_none_or(|role| consts::LANE_ROLES.contains(&role)),
        "unknown native lane role"
    );
    let prefix = match provider {
        Fleet::Github => ".github/",
        Fleet::Gitlab => ".gitlab",
    };
    ensure!(
        entrypoint
            .is_none_or(|name| name.starts_with(prefix) && catalog.bindings.contains_key(name)),
        "unknown native entrypoint for this provider"
    );
    let admitted: BTreeSet<_> = plan
        .providers
        .get(&provider)
        .into_iter()
        .flatten()
        .map(|a| a.check.as_str())
        .collect();
    let jobs = native_bindings(catalog, config, plan, &admitted, prefix);
    let variables = native_variables(catalog, config, plan, &admitted, provider)?;
    let waves = if provider == Fleet::Github {
        github_waves(config, plan, &admitted, &jobs, entrypoint, role, priority)?
    } else {
        Default::default()
    };
    let admission = jobs
        .iter()
        .map(|(native, jobs)| {
            (
                native.clone(),
                jobs.iter().any(|job| job["execute"] == true),
            )
        })
        .collect::<BTreeMap<_, _>>();
    let execute = entrypoint.map(|native| admission[native]);
    Ok(
        json!({"provider":provider,"plan":plan,"entrypoints":jobs,"admission":admission,"execute":execute,"variables":variables,"matrix":waves[0],"dependent":waves[1],"dependent_final":waves[2]}),
    )
}

fn native_bindings(
    catalog: &Catalog,
    config: &CiProjectConfig,
    plan: &Plan,
    admitted: &BTreeSet<&str>,
    prefix: &str,
) -> BTreeMap<String, Vec<Value>> {
    let mut jobs = BTreeMap::new();
    for (native, targets) in &catalog.bindings {
        if !native.starts_with(prefix) {
            continue;
        }
        let checks = plan.checks.iter().filter(|(_, check)| {
            targets.contains(&check.definition) || targets.iter().filter_map(|target| target.strip_prefix("catalog:")).any(|role| {
                config.lanes.get(&check.definition).is_some_and(|lane| role == "all" || lane.role == role)
            })
        }).map(|(id, check)| json!({"check": id, "contract": check, "execute": admitted.contains(id.as_str())})).collect::<Vec<_>>();
        jobs.insert(native.clone(), checks);
    }
    jobs
}

fn native_variables(
    catalog: &Catalog,
    config: &CiProjectConfig,
    plan: &Plan,
    admitted: &BTreeSet<&str>,
    provider: Fleet,
) -> Result<BTreeMap<String, String>> {
    let mut variables = BTreeMap::from([
        (
            "KITHARA_PLAN_GENERATION".to_owned(),
            plan.generation.clone(),
        ),
        (
            "KITHARA_PIPELINE_KIND".to_owned(),
            plan.request.kind.name().to_owned(),
        ),
        (
            "KITHARA_PR_TESTS".to_owned(),
            plan.request.draft_tests.clone().unwrap_or_default(),
        ),
    ]);
    if let Some(narrow) = &plan.request.narrow {
        variables.insert("KITHARA_NARROW".to_owned(), narrow.clone());
    }
    if provider == Fleet::Gitlab {
        for check in plan.checks.values() {
            if !admitted.contains(check.id.as_str())
                || !config
                    .lanes
                    .get(&check.definition)
                    .is_some_and(|lane| lane.affected_tests)
            {
                continue;
            }
            if let Some(filter) = &check.narrow {
                variables.insert(narrow_variable(&check.definition), filter.clone());
            }
            if let Some(origin) = check.narrow_origin {
                variables.insert(
                    narrow_origin_variable(&check.definition),
                    origin.as_str().to_owned(),
                );
            }
        }
    }
    for name in catalog.checks.keys() {
        let claims = plan
            .checks
            .iter()
            .filter(|(id, check)| check.definition == *name && admitted.contains(id.as_str()))
            .count();
        if provider == Fleet::Gitlab {
            ensure!(
                claims <= 1,
                "static GitLab entrypoints require one execution claim per definition; split source/merge or platform admissions into identified pipelines"
            );
            if claims != 0
                && let Some(reason) = config
                    .lanes
                    .get(name)
                    .and_then(|lane| lane.gitlab.unavailable.as_deref())
            {
                anyhow::bail!("assigned GitLab check {name} is unavailable: {reason}");
            }
        }
        let execute = claims != 0;
        variables.insert(
            admission_variable(name),
            if execute { "1" } else { "0" }.to_owned(),
        );
    }
    Ok(variables)
}

fn dependency_levels(plan: &Plan) -> BTreeMap<String, usize> {
    let mut levels = BTreeMap::new();
    for _ in 0..plan.checks.len() {
        let mut progressed = false;
        for (id, check) in &plan.checks {
            if levels.contains_key(id) || check.needs.iter().any(|need| !levels.contains_key(need))
            {
                continue;
            }
            let level = check
                .needs
                .iter()
                .filter_map(|need| levels.get(need))
                .max()
                .map_or(0, |level| level + 1);
            levels.insert(id.clone(), level);
            progressed = true;
        }
        if !progressed {
            break;
        }
    }
    levels
}

fn github_waves(
    config: &CiProjectConfig,
    plan: &Plan,
    admitted: &BTreeSet<&str>,
    jobs: &BTreeMap<String, Vec<Value>>,
    entrypoint: Option<&str>,
    role: Option<&str>,
    priority: bool,
) -> Result<[Vec<Value>; 3]> {
    let mut waves: [Vec<Value>; 3] = Default::default();
    let levels = dependency_levels(plan);
    for (id, check) in &plan.checks {
        if !admitted.contains(id.as_str()) {
            continue;
        }
        let Some(lane) = config.lanes.get(&check.definition) else {
            continue;
        };
        if let Some(native) = entrypoint {
            let bound = jobs[native]
                .iter()
                .any(|job| job["check"].as_str() == Some(id.as_str()));
            if !bound {
                continue;
            }
        }
        if role.is_some_and(|role| lane.role != role) {
            continue;
        }
        let level = levels[id];
        ensure!(
            level < waves.len(),
            "native fan-out supports two dependent waves"
        );
        let download = check
            .needs
            .iter()
            .filter_map(|need| {
                config
                    .lanes
                    .get(&plan.checks[need].definition)?
                    .artifact
                    .as_ref()
            })
            .map(|artifact| artifact.name.clone())
            .collect::<Vec<_>>();
        let runner = github_runner(lane, plan.request.kind, priority);
        waves[level].push(json!({"lane":check.definition,"claim":id,"tree":check.expected_tree,"kind":plan.request.kind,"narrow":check.narrow,"narrow_origin":check.narrow_origin,"draft_tests":plan.request.draft_tests,"timeout":check.timeout_minutes,"history":lane.history,"artifact":lane.artifact,"runner":runner,"os":check.platform.os,"download":download,"needs":check.needs}));
    }
    Ok(waves)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn admission_names_are_native_environment_keys() {
        assert_eq!(admission_variable("apple-test"), "KITHARA_ADMIT_APPLE_TEST");
    }
}
