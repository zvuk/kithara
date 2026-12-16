use std::{
    collections::{BTreeSet, HashSet},
    path::{Path, PathBuf},
};

use anyhow::Result;
use cargo_metadata::Metadata;
use clap::Args;
use kithara_devtools_context::{Ctx, common::scope::Scope};
use kithara_devtools_ratchet::{
    Namespace,
    command::{
        CheckRun, OutputOptions, check_in_filter, prepare_run, registry_filter, select_checks,
    },
    thresholds::register_plugins,
};
use rayon::prelude::*;

use super::{
    checks::{
        Check, Context, dep_boundaries::DepBoundaries, direction::Direction,
        redundant_accessors::RedundantAccessors, registry,
    },
    config::ArchConfig,
};

/// Collect redundant public-field accessor keys for cross-check deduplication.
///
/// # Errors
/// Returns an error if architecture configuration fails to load or the check fails.
pub fn redundant_accessor_keys(
    metadata: &Metadata,
    workspace_root: &Path,
    scope: &Scope,
) -> Result<BTreeSet<String>> {
    let table: toml::Table = kithara_devtools_context::common::project::load_optional_config(
        &workspace_root.join(".config/arch/thresholds.toml"),
        "architecture thresholds",
    )?;
    let mut config = ArchConfig::default();
    if let Some(value) = table.get("redundant_accessors") {
        config.thresholds.redundant_accessors = value.clone().try_into()?;
    }
    let scan = kithara_devtools_ratchet::scan::Scan::new(workspace_root);

    let indexes = kithara_devtools_ratchet::SharedIndexes::default();

    let ctx = Context::new(&config, metadata, workspace_root, scope, &scan, &indexes);
    let violations = Check::run(&RedundantAccessors, &ctx)?;
    Ok(violations
        .into_iter()
        .map(|violation| violation.key)
        .collect())
}

#[derive(Debug, Default, Args)]
pub struct ArchArgs {
    /// Write a markdown report to the given path.
    #[arg(long)]
    pub report: Option<PathBuf>,
    /// Override config directory (default `.config/arch`).
    #[arg(long, default_value = ".config/arch")]
    pub config_dir: PathBuf,
    /// Run only one check by id (e.g. `direction`, `canonical_types`). Repeatable.
    #[arg(long = "check")]
    pub check: Vec<String>,
    /// Restrict scan to specific crate(s) by name. Repeatable.
    #[arg(long = "crate", value_name = "NAME")]
    pub crates: Vec<String>,
    /// Restrict scan to workspace-relative path(s). Repeatable.
    #[arg(long = "path", value_name = "PATH")]
    pub paths: Vec<PathBuf>,
    /// With `--fix`, write changes to disk (otherwise only report the plan).
    #[arg(long)]
    pub apply: bool,
    /// Run each selected check's autofix instead of reporting. Dry run unless
    /// `--apply` is also passed.
    #[arg(long)]
    pub fix: bool,
    /// Emit JSON to stdout (suppresses human output).
    #[arg(long)]
    pub json: bool,
    /// Re-write baseline.toml from current observations (does not fail on regressions).
    #[arg(long = "update-baseline")]
    pub update_baseline: bool,
}

/// Run architectural checks according to `args`.
///
/// # Errors
/// Returns an error if configuration loading, checking, fixing, or reporting fails.
pub fn run(args: &ArchArgs, workspace: &Ctx) -> Result<()> {
    let scan = kithara_devtools_ratchet::scan::Scan::new(&workspace.root);
    let indexes = kithara_devtools_ratchet::SharedIndexes::default();
    run_with_checks(args, workspace, &[], &scan, &indexes)
}

/// Run built-ins and registered workspace checks in one namespace.
///
/// # Errors
/// Returns configuration, check, fix or report errors.
pub fn run_with_checks(
    args: &ArchArgs,
    workspace: &Ctx,
    plugins: &[&dyn Check],
    scan: &kithara_devtools_ratchet::scan::Scan,
    indexes: &kithara_devtools_ratchet::SharedIndexes,
) -> Result<()> {
    let output = OutputOptions::new(args.report.as_deref(), args.json, args.update_baseline);
    output.validate()?;

    let metadata = workspace.metadata()?;
    let workspace_root = workspace.root.clone();
    let config_dir = workspace_root.join(&args.config_dir);
    let builtins = registry();
    let (config, thresholds) = prepare_run(
        &config_dir,
        &builtins,
        plugins,
        ArchConfig::load_with_thresholds,
    )?;
    let mut registry = builtins;
    register_plugins(&mut registry, &thresholds, plugins)?;
    let direction_selected = !config.direction.layers.is_empty()
        && (args.check.is_empty() || args.check.iter().any(|id| id == Direction.id()));
    let boundaries_selected = !config.thresholds.dep_boundaries.rules.is_empty()
        && (args.check.is_empty() || args.check.iter().any(|id| id == DepBoundaries.id()));
    let resolved = if direction_selected || boundaries_selected {
        Some(workspace.resolved_metadata()?)
    } else {
        None
    };
    let metadata = resolved.as_ref().unwrap_or(metadata);
    let scope = Scope::new(args.crates.clone(), args.paths.clone()).with_metadata(metadata);

    let ctx = Context::new(&config, metadata, &workspace_root, &scope, scan, indexes);

    let filter = registry_filter(Namespace::Arch, &registry, &args.check)?;

    if args.fix {
        return run_fix(&registry, &filter, &ctx, args.apply);
    }

    let selected = select_checks(registry.iter().map(Box::as_ref), &filter);
    let exclude = &workspace.config.lint_exclude;
    CheckRun {
        output,
        namespace: Namespace::Arch,
        config_dir: &config_dir,
        thresholds: &thresholds,
        exclude_paths: &exclude.runtime_paths(),
        modules: &exclude.modules,
        timings: false,
    }
    .execute(&ctx, &selected, |batch| {
        selected.par_iter().map(|check| batch.run(*check)).collect()
    })
}

fn run_fix(
    registry: &[Box<dyn Check<ArchConfig> + '_>],
    filter: &Option<HashSet<&str>>,
    ctx: &Context<'_>,
    apply: bool,
) -> Result<()> {
    let mut outcome = kithara_devtools_ratchet::fix::FixOutcome::default();
    for check in registry {
        if !check_in_filter(check.id(), filter) {
            continue;
        }
        if !check.is_fixable() {
            continue;
        }
        let effective = check.policy().scope(ctx.scope);
        let o = check.fix(
            &Context {
                scope: &effective,
                ..*ctx
            },
            apply,
        )?;
        outcome.writes += o.writes;
        outcome.skipped.extend(o.skipped);
        outcome.changes.extend(o.changes);
    }
    outcome.changes.sort();
    for c in &outcome.changes {
        println!("  - {c}");
    }
    let verb = if apply { "wrote" } else { "would change" };
    println!("{verb} {} file(s)", outcome.writes);
    for s in &outcome.skipped {
        println!("  skipped: {s}");
    }
    if !apply {
        println!("(dry run — pass --apply to write)");
    }
    Ok(())
}
