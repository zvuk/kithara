//! Ready-PR clock-lane narrowing from the canonical affected graph.

use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

use anyhow::{Context, Result};
use kithara_devtools::common::project::ProjectConfig;
use tracing::{debug, warn};

use super::{
    attribution::{self, NamedInput},
    command::{CatalogSpec, Decision, PlanContext, Planned, catalog_entries, plan_changes},
};
use crate::{
    ci::{PipelineKind, planned_pins},
    config::CiProjectConfig,
    consts,
};

/// Outcome of Ready-PR narrowing for one clock lane.
#[derive(Clone, Debug, Eq, PartialEq)]
enum ReadyClockNarrow {
    /// Keep the lane's full workspace suite.
    Full { reason: String },
    /// Run the lane with this nextest filterset.
    Selected { filter: String, reason: String },
}

/// True when `path` forces a full Ready clock-lane run.
fn workspace_wide(path: &str) -> bool {
    attribution::global(path)
        || attribution::graph_input(path)
        || attribution::rendered_input(path)
        || consts::WORKSPACE_INPUTS
            .iter()
            .chain(consts::GLOBAL_CI_INPUTS)
            .any(|entry| covers(entry, path))
        || matches!(path, "rust-toolchain.toml" | "rust-toolchain")
        || consts::SHARED_OWNERS.iter().any(|owner| {
            path == format!("crates/{owner}") || path.starts_with(&format!("crates/{owner}/"))
        })
}

fn covers(entry: &str, path: &str) -> bool {
    entry
        .strip_suffix('/')
        .map_or(path == entry, |dir| path.starts_with(entry) || path == dir)
}

/// Ready filter for one clock lane, or none when the lane stays full.
///
/// Graph unreadability keeps the full suite. Callers use this at the CI
/// boundary so a missing unit graph cannot drop Ready coverage.
pub(crate) fn ready_clock_filter(
    root: &Path,
    project: &ProjectConfig,
    ci: &CiProjectConfig,
    lane: &str,
    kind: PipelineKind,
    base: &str,
    paths: Option<&[String]>,
) -> Option<String> {
    match ready_clock_narrow(root, project, ci, lane, kind, base, paths) {
        Ok(ReadyClockNarrow::Selected { filter, reason }) => {
            debug!(lane, %reason, "Ready clock lane uses affected tests");
            Some(filter)
        }
        Ok(ReadyClockNarrow::Full { reason }) => {
            debug!(lane, %reason, "Ready clock lane keeps the full suite");
            None
        }
        Err(error) => {
            warn!(lane, %error, "Ready clock narrowing failed; keeping the full suite");
            None
        }
    }
}

/// Narrow one Ready clock lane from changed paths.
///
/// Missing paths, a non-Ready kind, an unknown lane, or any workspace-wide
/// input keep the full suite. A selected filter is the canonical affected
/// planner's nextest filterset for the lane's product suite. Compile-only
/// `--no-run` steps stay outside that filter.
///
/// # Errors
///
/// Returns an error when workspace metadata, the unit graph, or affected
/// attribution cannot be read.
fn ready_clock_narrow(
    root: &Path,
    project: &ProjectConfig,
    ci: &CiProjectConfig,
    lane: &str,
    kind: PipelineKind,
    base: &str,
    paths: Option<&[String]>,
) -> Result<ReadyClockNarrow> {
    if std::env::var_os("KITHARA_AFFECTED").is_some_and(|mode| mode == "all") {
        return Ok(ReadyClockNarrow::Full {
            reason: "KITHARA_AFFECTED=all".to_owned(),
        });
    }
    if !matches!(kind, PipelineKind::MergeRequest | PipelineKind::Quarantine) {
        return Ok(ReadyClockNarrow::Full {
            reason: format!("{} keeps a full clock-lane run", kind.name()),
        });
    }
    if !ci.lanes.get(lane).is_some_and(|config| {
        config.affected_tests
            && config
                .steps
                .iter()
                .all(|step| step.args_in(kind.name()) == step.args_in("main"))
    }) {
        return Ok(ReadyClockNarrow::Full {
            reason: format!("{lane} is outside Ready clock-lane narrowing"),
        });
    }
    let Some(paths) = paths.filter(|paths| !paths.is_empty()) else {
        return Ok(ReadyClockNarrow::Full {
            reason: "Ready narrowing needs a changed-path inventory".to_owned(),
        });
    };
    if let Some(path) = paths.iter().find(|path| workspace_wide(path)) {
        return Ok(ReadyClockNarrow::Full {
            reason: format!("workspace-wide input changed: {path}"),
        });
    }
    let pins = planned_pins(&root.join(&ci.pins))?;
    let catalog = catalog_entries(
        root,
        project,
        ci,
        &pins,
        CatalogSpec {
            requested: "merge-request",
            kind: PipelineKind::MergeRequest,
            needs_graphs: true,
        },
    )?;
    let catalog = catalog
        .into_iter()
        .filter(|(id, _)| id.split_once('/').is_some_and(|(name, _)| name == lane))
        .collect::<BTreeMap<_, _>>();
    anyhow::ensure!(
        !catalog.is_empty(),
        "Ready clock lane {lane} has no affected test configuration"
    );
    let named: BTreeMap<String, NamedInput> =
        toml::Value::Table(project.affected.clone()).try_into()?;
    let planned = plan_changes(
        &PlanContext {
            root,
            pins: &pins,
            base,
            requested: "merge-request",
            kind: PipelineKind::MergeRequest,
            execution_only: true,
            base_renderer: None,
        },
        &paths.iter().cloned().collect::<BTreeSet<_>>(),
        catalog,
        &named,
    )?;
    narrow_from_planned(ci, lane, &planned)
}

fn narrow_from_planned(
    ci: &CiProjectConfig,
    lane: &str,
    planned: &[Planned],
) -> Result<ReadyClockNarrow> {
    let lane_config = ci
        .lanes
        .get(lane)
        .with_context(|| format!("unknown Ready clock lane {lane}"))?;
    let suite_ids = suite_configuration_ids(lane, lane_config);
    anyhow::ensure!(
        !suite_ids.is_empty(),
        "Ready clock lane {lane} has no product suite step"
    );
    let product_id = &suite_ids[0];
    let product = planned
        .iter()
        .find(|entry| entry.configuration == *product_id)
        .with_context(|| format!("affected plan missed {product_id}"))?;
    match product.decision {
        Decision::Full => {
            return Ok(ReadyClockNarrow::Full {
                reason: product.reason.clone(),
            });
        }
        Decision::Skip => {
            return Ok(ReadyClockNarrow::Full {
                reason: format!(
                    "no affected product tests; keep conservative full run: {}",
                    product.reason
                ),
            });
        }
        Decision::Selected => {}
    }
    let filter = product
        .filter
        .clone()
        .context("selected Ready clock suite must carry a filterset")?;
    for id in suite_ids.iter().skip(1) {
        let step = planned
            .iter()
            .find(|entry| entry.configuration == *id)
            .with_context(|| format!("affected plan missed {id}"))?;
        if !matches!(step.decision, Decision::Selected) || step.filter != product.filter {
            return Ok(ReadyClockNarrow::Full {
                reason: format!("{id} cannot share the product filterset ({})", step.reason),
            });
        }
    }
    Ok(ReadyClockNarrow::Selected {
        filter,
        reason: product.reason.clone(),
    })
}

fn suite_configuration_ids(lane: &str, config: &crate::config::CiLaneConfig) -> Vec<String> {
    config
        .steps
        .iter()
        .enumerate()
        .filter(|(_, step)| {
            let args = step.args_in("merge-request");
            step.suite_execution_request(config, args).is_some()
        })
        .map(|(index, _)| format!("{lane}/{}", index + 1))
        .collect()
}
