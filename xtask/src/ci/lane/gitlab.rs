//! Validate manual lane requests before the workers start.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
};

use anyhow::{Context, Result, ensure};
use kithara_devtools::Ctx;

use crate::config::{CiLaneConfig, CiProjectConfig, KitharaExt};

pub(crate) fn manual(ctx: &Ctx) -> Result<()> {
    let ext = KitharaExt::from_ctx(ctx)?;
    ext.ci.validate()?;
    let only = std::env::var("KITHARA_ONLY")?;
    let selected = manual_lanes(&ext.ci, super::select::Fleet::Gitlab, &only)?;
    let contracts = selected
        .iter()
        .map(|name| {
            let lane = &ext.ci.lanes[name];
            let steps: Vec<_> = lane
                .steps
                .iter()
                .map(|step| {
                    serde_json::json!({
                        "program": step.program.as_deref().unwrap_or(&lane.program),
                        "args": step.args_in("platforms"),
                        "env": step.env,
                        "rebuild_check": step.rebuild_check
                    })
                })
                .collect();
            (name, steps)
        })
        .collect::<BTreeMap<_, _>>();
    let unavailable = ext
        .ci
        .lanes
        .iter()
        .filter_map(|(name, lane)| {
            lane.gitlab
                .unavailable
                .as_ref()
                .map(|reason| (name, reason))
        })
        .collect::<BTreeMap<_, _>>();
    let directory = ctx.root.join(".ci-artifacts");
    fs::create_dir_all(&directory)?;
    fs::write(
        directory.join("manual-selection.json"),
        serde_json::to_vec_pretty(
            &serde_json::json!({"scope": only, "contracts": contracts, "unavailable": unavailable}),
        )?,
    )?;
    Ok(())
}

/// A manual full request has exactly the dispatch `only=all` union, before
/// provider placement. Explicit names may reach a dedicated validation lane.
pub(crate) fn full_lane(lane: &CiLaneConfig) -> bool {
    if !lane.semantics.as_ref().is_some_and(|s| s.kind.validates()) {
        return false;
    }
    lane.kinds_github
        .iter()
        .chain(&lane.kinds_gitlab)
        .any(|kind| {
            matches!(
                kind.as_str(),
                "main" | "platforms" | "nightly" | "weekly" | "release"
            ) && lane
                .semantics
                .as_ref()
                .and_then(|s| s.automatic_kinds.as_ref())
                .is_none_or(|kinds| kinds.contains(kind))
        })
}

pub(crate) fn manual_lanes(
    config: &CiProjectConfig,
    provider: super::select::Fleet,
    only: &str,
) -> Result<BTreeSet<String>> {
    let names: BTreeSet<_> = only.split_ascii_whitespace().collect();
    ensure!(
        !names.is_empty(),
        "manual validation requires lane names or all"
    );
    ensure!(
        !names.contains("all") || names.len() == 1,
        "all cannot be combined with lane names"
    );
    ensure!(
        names
            .iter()
            .all(|name| *name == "all" || config.lanes.contains_key(*name)),
        "unknown manual lane"
    );
    let selected = config
        .lanes
        .iter()
        .filter(|(name, lane)| {
            (names.contains(name.as_str()) || (names.contains("all") && full_lane(lane)))
                && (provider != super::select::Fleet::Gitlab || lane.gitlab.unavailable.is_none())
                && lane.semantics.as_ref().is_some_and(|s| s.kind.validates())
        })
        .map(|(name, _)| name.clone())
        .collect::<BTreeSet<_>>();
    ensure!(
        !selected.is_empty(),
        "manual request has no eligible GitLab validation lanes"
    );
    ensure!(
        names.contains("all") || names.iter().all(|name| selected.contains(*name)),
        "manual request names unavailable or non-validation lanes"
    );
    let selected = dependency_closure(config, &selected)?;
    for name in &selected {
        let lane = &config.lanes[name];
        ensure!(
            lane.semantics.as_ref().is_some_and(|s| s.kind.validates())
                && (provider != super::select::Fleet::Gitlab || lane.gitlab.unavailable.is_none()),
            "manual dependency {name} is unavailable or requires separate authorization"
        );
    }
    Ok(selected)
}

fn dependency_closure(
    config: &CiProjectConfig,
    requested: &BTreeSet<String>,
) -> Result<BTreeSet<String>> {
    let mut selected = requested.clone();
    let mut pending = requested.iter().cloned().collect::<Vec<_>>();
    while let Some(name) = pending.pop() {
        let lane = config
            .lanes
            .get(&name)
            .with_context(|| format!("unknown manual dependency {name}"))?;
        for need in &lane.needs {
            if selected.insert(need.clone()) {
                pending.push(need.clone());
            }
        }
    }
    Ok(selected)
}
