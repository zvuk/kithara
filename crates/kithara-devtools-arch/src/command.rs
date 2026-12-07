use std::{
    collections::{BTreeMap, BTreeSet, HashSet},
    fs,
    path::{Path, PathBuf},
};

use anyhow::{Context as _, Result, bail};
use cargo_metadata::Metadata;
use clap::Args;
use kithara_devtools_context::{
    Ctx,
    common::{project::ProjectConfig, scope::Scope},
};
use kithara_devtools_ratchet::{
    Namespace,
    baseline::Baseline,
    exclude::{apply_lint_excludes, cfg_test_module_globs},
    report,
    thresholds::{Thresholds, register_plugins},
    verdict_cache::VerdictCache,
    violation::Report,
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
    validate(args)?;

    let metadata = workspace.metadata()?;
    let workspace_root = workspace.root.clone();
    let config_dir = workspace_root.join(&args.config_dir);
    let builtins = registry();
    let built_in_ids: Vec<_> = builtins.iter().map(|check| check.id()).collect();
    let thresholds = Thresholds::load(
        &config_dir.join("thresholds.toml"),
        built_in_ids
            .iter()
            .copied()
            .chain(plugins.iter().map(|check| check.id())),
    )?;
    let config = ArchConfig::load_with_thresholds(&config_dir, &thresholds, &built_in_ids)?;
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

    let known_ids: HashSet<&str> = registry.iter().map(|c| c.id()).collect();

    let filter: Option<HashSet<&str>> = if args.check.is_empty() {
        None
    } else {
        for requested in &args.check {
            if !known_ids.contains(requested.as_str()) {
                bail!("unknown check id: '{requested}'");
            }
        }
        Some(args.check.iter().map(String::as_str).collect())
    };

    if args.fix {
        return run_fix(&registry, &filter, &ctx, args.apply);
    }

    let cache = VerdictCache::open(
        metadata.target_directory.as_std_path(),
        "arch",
        &std::env::current_exe().context("locate the running linter")?,
        &workspace_root,
        &format!("{config:?}{thresholds:?}"),
    )?;
    let selected: Vec<&dyn Check<ArchConfig>> = registry
        .iter()
        .map(Box::as_ref)
        .filter(|check| filter.as_ref().is_none_or(|ids| ids.contains(check.id())))
        .collect();
    let ran: Vec<_> = selected.iter().map(|check| check.id()).collect();
    let report = run_checks(&selected, &ctx, &workspace.config, &cache)?;

    if args.update_baseline {
        let new_baseline = Baseline::from_report(&report);
        let path = new_baseline.save(&config_dir)?;
        let total: usize = new_baseline.checks.values().map(BTreeMap::len).sum();
        println!(
            "wrote baseline ({} entry across {} check(s)) to {}",
            total,
            new_baseline.checks.len(),
            path.display(),
        );
        return Ok(());
    }

    let baseline = Baseline::load(&config_dir)?;
    let baseline = if scope.is_empty() {
        baseline
    } else {
        baseline.filter_keys(|k| scope.key_in_scope(k))
    };
    let diff = baseline.diff(&report.violations);

    if let Some(path) = &args.report {
        let path = workspace_root.join(path);
        let md = report::render_markdown(&report, &ran, &diff);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("create report dir: {}", parent.display()))?;
        }
        fs::write(&path, md).with_context(|| format!("write report: {}", path.display()))?;
        eprintln!("wrote markdown report to {}", path.display());
    } else if args.json {
        print!("{}", report::render_json(&report, &ran, &diff));
    } else {
        report::print_report(&report, &ran, &diff, None);
    }

    if diff.has_failures() {
        report::print_ratchet_failures(&diff);
        bail!(
            "architectural ratchet failed: {} regression(s), {} new violation(s)",
            diff.regressions.len(),
            diff.new_violations.len(),
        );
    }
    Ok(())
}

fn run_checks(
    selected: &[&dyn Check<ArchConfig>],
    ctx: &Context<'_>,
    project: &ProjectConfig,
    cache: &VerdictCache,
) -> Result<Report> {
    let test_module_paths = cfg_test_module_globs(ctx.workspace_root);
    let runtime_paths = project.lint_exclude.runtime_paths();
    let findings: Result<Vec<_>> = selected
        .par_iter()
        .map(|check| {
            let effective = check.policy().scope(ctx.scope);
            let check_ctx = Context {
                scope: &effective,
                ..*ctx
            };
            let mut findings = Report::default();
            findings.extend(kithara_devtools_ratchet::run_check(
                *check, &check_ctx, cache,
            )?);
            if !check.policy().keeps_source_findings() {
                apply_lint_excludes(
                    &mut findings,
                    &runtime_paths,
                    &project.lint_exclude.modules,
                    &test_module_paths,
                    ctx.workspace_root,
                );
            }
            Ok(findings.violations)
        })
        .collect();
    let mut report = Report::default();
    for (check, violations) in selected.iter().zip(findings?) {
        report.extend_with_autofix(violations, check.autofix_hint(Namespace::Arch).as_deref());
    }
    Ok(report)
}

fn run_fix(
    registry: &[Box<dyn Check<ArchConfig> + '_>],
    filter: &Option<HashSet<&str>>,
    ctx: &Context<'_>,
    apply: bool,
) -> Result<()> {
    let mut outcome = kithara_devtools_ratchet::fix::FixOutcome::default();
    for check in registry {
        if let Some(filter) = filter
            && !filter.contains(check.id())
        {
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

fn validate(args: &ArchArgs) -> Result<()> {
    if args.update_baseline && (args.report.is_some() || args.json) {
        bail!("--update-baseline cannot be combined with --report or --json");
    }
    if args.json && args.report.is_some() {
        bail!("--json and --report are mutually exclusive");
    }
    Ok(())
}
