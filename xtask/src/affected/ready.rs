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

fn lane_inputs(source: &str, lane: &str) -> Option<toml::Value> {
    let mut input = toml::from_str::<toml::Value>(source).ok()?;
    let lanes = input
        .get_mut("ext")?
        .get_mut("ci")?
        .get_mut("lanes")?
        .as_table_mut()?;
    let selected = lanes.remove(lane)?;
    lanes.clear();
    lanes.insert(lane.to_owned(), selected);
    Some(input)
}

fn unchanged_inputs(root: &Path, base: &str, lane: &str) -> Option<bool> {
    use super::revisions::required_git;

    let revision = required_git(root, &["merge-base", "--", base, "HEAD"]).ok()?;
    let previous = required_git(
        root,
        &["show", &format!("{}:.config/xtask.toml", revision.trim())],
    )
    .ok()?;
    let current = std::fs::read_to_string(root.join(".config/xtask.toml")).ok()?;
    Some(lane_inputs(&previous, lane)? == lane_inputs(&current, lane)?)
}

/// An empty selection requires a known diff and an independent lane.
pub(crate) fn ready_paths(
    root: &Path,
    ci: &CiProjectConfig,
    lane: &str,
    kind: PipelineKind,
    base: &str,
    paths: Option<&[String]>,
) -> Option<Vec<String>> {
    let paths = paths.filter(|paths| !paths.is_empty())?;
    let config = ci.lanes.get(lane)?;
    if !config.affected_tests
        || base.is_empty()
        || !matches!(kind, PipelineKind::MergeRequest | PipelineKind::Quarantine)
        || std::env::var_os("KITHARA_AFFECTED").is_some_and(|mode| mode == "all")
        || config
            .steps
            .iter()
            .any(|step| step.args_in(kind.name()) != step.args_in("main"))
        || ci
            .lanes
            .values()
            .any(|other| other.needs.iter().any(|need| need == lane))
    {
        return None;
    }
    Some(
        paths
            .iter()
            .filter(|path| {
                if path.as_str() == ".config/xtask.toml" {
                    return unchanged_inputs(root, base, lane) != Some(true);
                }
                !path.starts_with(".config/")
                    || !ci.tooling_config.iter().any(|entry| covers(entry, path))
            })
            .cloned()
            .collect(),
    )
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
    base: &str,
    paths: &[String],
) -> Option<String> {
    match ready_clock_narrow(root, project, ci, lane, base, paths) {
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
/// Keep the full suite for shared inputs. Apply the filter to test execution.
/// Keep all targets for compile-only steps.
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
    base: &str,
    paths: &[String],
) -> Result<ReadyClockNarrow> {
    if paths.is_empty() {
        return Ok(ReadyClockNarrow::Full {
            reason: "Explicit lane request".to_owned(),
        });
    }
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

#[cfg(test)]
mod tests {
    use std::{fs, path::Path, process::Command};

    use super::{lane_inputs, ready_paths};
    use crate::{
        ci::PipelineKind,
        config::{CiLaneConfig, CiLaneStep, CiProjectConfig},
    };

    fn clock_lane() -> CiLaneConfig {
        CiLaneConfig {
            affected_tests: true,
            steps: vec![CiLaneStep {
                args: vec!["test".to_owned(), "run".to_owned()],
                ..CiLaneStep::default()
            }],
            ..CiLaneConfig::default()
        }
    }

    fn clock_ci() -> CiProjectConfig {
        let mut ci = CiProjectConfig::default();
        ci.tooling_config = vec![".config/lint/".to_owned(), ".config/lint.toml".to_owned()];
        ci.lanes.insert("clock".to_owned(), clock_lane());
        ci
    }

    fn paths(
        root: &Path,
        ci: &CiProjectConfig,
        kind: PipelineKind,
        base: &str,
        changed: &[&str],
    ) -> Option<Vec<String>> {
        let changed = changed
            .iter()
            .map(|path| (*path).to_owned())
            .collect::<Vec<_>>();
        ready_paths(root, ci, "clock", kind, base, Some(&changed))
    }

    fn git(root: &Path, args: &[&str]) -> String {
        let output = Command::new("git")
            .current_dir(root)
            .env_remove("GIT_DIR")
            .env_remove("GIT_INDEX_FILE")
            .env_remove("GIT_WORK_TREE")
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "git {args:?}");
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    }

    fn commit_lane_table(root: &Path, body: &str) -> String {
        fs::create_dir_all(root.join(".config")).unwrap();
        fs::write(root.join(".config/xtask.toml"), body).unwrap();
        git(root, &["init", "--quiet"]);
        git(root, &["config", "user.name", "Ready Test"]);
        git(root, &["config", "user.email", "ready@example.com"]);
        git(root, &["add", "."]);
        git(root, &["commit", "--quiet", "-m", "base"]);
        git(root, &["rev-parse", "HEAD"])
    }

    #[test]
    fn only_sibling_settings_can_change_without_affecting_a_lane() {
        let inputs = |shared, selected, other| {
            lane_inputs(
                &format!("shared = {shared}\n[ext.ci.lanes]\na = {selected}\nb = {other}"),
                "a",
            )
        };
        let before = inputs(1, 2, 3);
        assert!(before.is_some());
        assert_eq!(before, inputs(1, 2, 4));
        assert_ne!(before, inputs(1, 4, 3));
        assert_ne!(before, inputs(4, 2, 3));
        assert_eq!(lane_inputs("[ext.ci.lanes]", "a"), None);
    }

    /// Lint-only inputs drop out. Product, shared, and xtask paths stay.
    /// A missing base, an empty inventory, or a full kind keeps the full suite.
    #[test]
    fn ready_paths_omit_lint_inputs_and_keep_product_shared_and_xtask_paths() {
        let root = Path::new("/unused");
        let ci = clock_ci();
        assert_eq!(
            paths(
                root,
                &ci,
                PipelineKind::MergeRequest,
                "base",
                &[".config/lint.toml", ".config/lint/rule.toml"]
            ),
            Some(Vec::new())
        );
        assert_eq!(
            paths(
                root,
                &ci,
                PipelineKind::Quarantine,
                "base",
                &[
                    ".config/lint.toml",
                    "crates/product/src/lib.rs",
                    "crates/shared/src/lib.rs",
                    "xtask/src/tool.rs",
                    ".config/other.toml",
                ]
            ),
            Some(vec![
                "crates/product/src/lib.rs".to_owned(),
                "crates/shared/src/lib.rs".to_owned(),
                "xtask/src/tool.rs".to_owned(),
                ".config/other.toml".to_owned(),
            ])
        );
        assert_eq!(
            ready_paths(
                root,
                &ci,
                "clock",
                PipelineKind::MergeRequest,
                "",
                Some(&["crates/product/src/lib.rs".to_owned()])
            ),
            None
        );
        assert_eq!(
            ready_paths(root, &ci, "clock", PipelineKind::MergeRequest, "base", None),
            None
        );
        assert_eq!(
            ready_paths(
                root,
                &ci,
                "clock",
                PipelineKind::MergeRequest,
                "base",
                Some(&[])
            ),
            None
        );
        assert_eq!(
            paths(
                root,
                &ci,
                PipelineKind::Main,
                "base",
                &["crates/product/src/lib.rs"]
            ),
            None
        );
    }

    /// A change to sibling lane settings alone drops `.config/xtask.toml`.
    /// A change to the selected lane or to shared settings keeps that path.
    #[test]
    fn ready_paths_omit_xtask_toml_when_only_sibling_lane_settings_change() {
        let checkout = tempfile::tempdir().unwrap();
        let root = checkout.path();
        let before = "shared = 1\n[ext.ci.lanes]\nclock = 2\nother = 3\n";
        let base = commit_lane_table(root, before);
        let ci = clock_ci();
        let selected = |body: &str| {
            fs::write(root.join(".config/xtask.toml"), body).unwrap();
            paths(
                root,
                &ci,
                PipelineKind::MergeRequest,
                &base,
                &[".config/xtask.toml", "crates/product/src/lib.rs"],
            )
        };
        assert_eq!(
            selected("shared = 1\n[ext.ci.lanes]\nclock = 2\nother = 4\n"),
            Some(vec!["crates/product/src/lib.rs".to_owned()])
        );
        assert_eq!(
            selected("shared = 1\n[ext.ci.lanes]\nclock = 5\nother = 3\n"),
            Some(vec![
                ".config/xtask.toml".to_owned(),
                "crates/product/src/lib.rs".to_owned(),
            ])
        );
        assert_eq!(
            selected("shared = 9\n[ext.ci.lanes]\nclock = 2\nother = 3\n"),
            Some(vec![
                ".config/xtask.toml".to_owned(),
                "crates/product/src/lib.rs".to_owned(),
            ])
        );
    }
}
