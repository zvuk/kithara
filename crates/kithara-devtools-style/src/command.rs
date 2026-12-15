use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use anyhow::Result;
#[cfg(test)]
use cargo_metadata::MetadataCommand;
use clap::Args;
use kithara_devtools_context::{
    Ctx,
    common::{project::ProjectConfig, scope::Scope},
};
use kithara_devtools_ratchet::{
    Namespace,
    command::{OutputOptions, RatchetOutput, resolve_check_filter},
    exclude::{apply_lint_excludes, cfg_test_module_globs},
    report,
    scan::Scan,
    thresholds::{Thresholds, register_plugins},
    verdict_cache::VerdictCache,
    violation::{Report, Violation},
};
use rayon::prelude::*;

use super::{
    checks::{Check, Context, registry},
    config::StyleConfig,
};

#[derive(Debug, Default, Args)]
pub struct StyleArgs {
    /// Write a markdown report to the given path.
    #[arg(long)]
    pub report: Option<PathBuf>,
    /// Override config directory (default `.config/style`).
    #[arg(long, default_value = ".config/style")]
    pub config_dir: PathBuf,
    /// Run only one check by id. Repeatable.
    #[arg(long = "check")]
    pub check: Vec<String>,
    /// Restrict scan to specific crate(s) by name. Repeatable.
    #[arg(long = "crate", value_name = "NAME")]
    pub crates: Vec<String>,
    /// Restrict scan to workspace-relative path(s). Repeatable.
    #[arg(long = "path", value_name = "PATH")]
    pub paths: Vec<PathBuf>,
    /// Skip the dirty-tree gate that protects `--fix` from mixing with
    /// uncommitted user edits.
    #[arg(long = "allow-dirty")]
    pub allow_dirty: bool,
    /// Apply each check's autofix in place. Refuses to run on a dirty
    /// working tree unless `--allow-dirty`. After fixes, re-runs the
    /// checks so the printed report reflects what remains.
    #[arg(long)]
    pub fix: bool,
    /// Emit JSON to stdout (suppresses human output).
    #[arg(long)]
    pub json: bool,
    /// Re-write baseline.toml from current observations (does not fail on regressions).
    /// Print each check's wall time to stderr, slowest first.
    #[arg(long)]
    pub timings: bool,
    #[arg(long = "update-baseline")]
    pub update_baseline: bool,
}

/// Run style fitness checks and optional autofixes according to `args`.
///
/// # Errors
/// Returns an error if configuration loading, checks, fixing, or reporting fails.
pub fn run(args: &StyleArgs, workspace: &Ctx) -> Result<()> {
    let scan = Scan::new(&workspace.root);
    let indexes = kithara_devtools_ratchet::SharedIndexes::default();
    run_with_checks(args, workspace, &[], &scan, &indexes)
}

/// Run built-ins and registered workspace checks in one namespace.
///
/// # Errors
/// Returns configuration, check, fix or report errors.
pub fn run_with_checks(
    args: &StyleArgs,
    workspace: &Ctx,
    plugins: &[&dyn Check],
    scan: &Scan,
    indexes: &kithara_devtools_ratchet::SharedIndexes,
) -> Result<()> {
    let output = OutputOptions::new(args.report.as_deref(), args.json, args.update_baseline);
    output.validate()?;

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
    let config = StyleConfig::load_with_thresholds(&config_dir, &thresholds, &built_in_ids)?;
    let mut registry = builtins;
    register_plugins(&mut registry, &thresholds, plugins)?;
    let scope = Scope::new(args.crates.clone(), args.paths.clone()).with_metadata(metadata);

    let fix_scan = Scan::new(&workspace_root);
    let fix_indexes = kithara_devtools_ratchet::SharedIndexes::default();
    let ctx = Context {
        indexes: if args.fix { &fix_indexes } else { indexes },
        redundant_accessors: None,
        workspace_root: &workspace_root,
        metadata,
        config: &config,
        scope: &scope,
        scan: if args.fix { &fix_scan } else { scan },
    };
    let project = &workspace.config;

    let known_ids: HashSet<&str> = registry.iter().map(|c| c.id()).collect();
    let filter = resolve_check_filter(&known_ids, &args.check, "style check id")?;

    if args.fix {
        run_fix(&registry, &filter, &ctx, args.allow_dirty)?;
    }

    let refreshed_scan = Scan::new(&workspace_root);
    let refreshed_indexes = kithara_devtools_ratchet::SharedIndexes::default();
    let ctx = Context {
        scan: if args.fix { &refreshed_scan } else { scan },
        indexes: if args.fix {
            &refreshed_indexes
        } else {
            indexes
        },
        ..ctx
    };

    let selected: Vec<&dyn Check<StyleConfig>> = registry
        .iter()
        .map(Box::as_ref)
        .filter(|check| filter.as_ref().is_none_or(|ids| ids.contains(check.id())))
        .collect();
    let ran: Vec<&'static str> = selected.iter().map(|check| check.id()).collect();

    let run = RatchetOutput {
        ran: &ran,
        ..RatchetOutput::new(Namespace::Style, &workspace_root, &config_dir, &scope)
    };
    let cache = run.open_cache(
        metadata.target_directory.as_std_path(),
        &format!("{config:?}{thresholds:?}"),
    )?;
    let outcomes = run_checks(&selected, &ctx, project, &workspace_root, &cache)?;

    if args.timings {
        let rows: Vec<_> = ran
            .iter()
            .copied()
            .zip(outcomes.iter().map(|(elapsed, _)| *elapsed))
            .collect();
        report::print_timings("style", &rows);
    }

    let mut report = Report::default();
    for (check, (_, violations)) in selected.iter().zip(outcomes) {
        report.extend_with_autofix(violations, check.autofix_hint(Namespace::Style).as_deref());
    }

    output.finish(&run, &report)
}

/// Runs each selected check, returning its wall time and its violations in
/// registry order.
///
/// Eleven of the twelve checks walked the tree themselves, so the namespace
/// scanned the workspace eleven times on one core. The shared scan does that
/// once and the checks spread over the machine; `collect` preserves registry
/// order, so the merged report is the one the sequential loop produced.
fn run_checks(
    selected: &[&dyn Check<StyleConfig>],
    ctx: &Context<'_>,
    project: &ProjectConfig,
    workspace_root: &Path,
    cache: &VerdictCache,
) -> Result<Vec<(Duration, Vec<Violation>)>> {
    let test_module_paths = cfg_test_module_globs(workspace_root);
    selected
        .par_iter()
        .map(|check| {
            let started = Instant::now();
            let scope = check.policy().scope(ctx.scope);
            let check_ctx = Context {
                scope: &scope,
                ..*ctx
            };
            let mut violations = kithara_devtools_ratchet::run_check(*check, &check_ctx, cache)?;
            if !check.policy().keeps_source_findings() {
                let mut check_report = Report::default();
                check_report.extend(violations);
                apply_lint_excludes(
                    &mut check_report,
                    &project.lint_exclude.paths,
                    &project.lint_exclude.modules,
                    &test_module_paths,
                    workspace_root,
                );
                violations = check_report.violations;
            }
            violations.sort_by(|a, b| a.key.cmp(&b.key));
            Ok((started.elapsed(), violations))
        })
        .collect()
}

/// Runs every selected fixer in registry order, then the whole chain again
/// while any of them still rewrote a file: a fixer can leave work for one that
/// ran before it, as a reorder that moves associated consts ahead of spaced
/// methods leaves those methods touching for `declaration_spacing`.
fn run_fix(
    registry: &[Box<dyn Check<StyleConfig> + '_>],
    filter: &Option<HashSet<&str>>,
    ctx: &Context<'_>,
    allow_dirty: bool,
) -> Result<()> {
    const MAX_PASSES: usize = 4;

    kithara_devtools_context::util::ensure_clean_tree(
        ctx.workspace_root,
        allow_dirty,
        "xtask lint style",
    )?;
    let mut total_writes = 0_usize;
    let mut all_skipped: Vec<String> = Vec::new();
    for pass in 1..=MAX_PASSES {
        all_skipped.clear();
        let mut pass_writes = 0_usize;
        for check in registry {
            if let Some(filter) = filter
                && !filter.contains(check.id())
            {
                continue;
            }
            if !check.is_fixable() {
                all_skipped.push(format!(
                    "style/{}: check '{}' has no autofix",
                    check.id(),
                    check.id()
                ));
                continue;
            }
            let effective = check.policy().scope(ctx.scope);
            let outcome = check.fix(
                &Context {
                    scope: &effective,
                    ..*ctx
                },
                true,
            )?;
            if outcome.writes > 0 {
                println!("style/{}: patched {} file(s)", check.id(), outcome.writes);
                pass_writes += outcome.writes;
            }
            for r in outcome.skipped {
                all_skipped.push(format!("style/{}: {}", check.id(), r));
            }
        }
        total_writes += pass_writes;
        if pass_writes == 0 {
            break;
        }
        if pass == MAX_PASSES {
            all_skipped.push(format!(
                "style fix: the fixers still rewrote files after {MAX_PASSES} passes"
            ));
        }
    }
    println!("style fix: wrote {total_writes} file(s)");
    for s in &all_skipped {
        println!("  skipped — {s}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    fn fixed_lib(source: &str, checks: [&str; 2]) -> String {
        let dir = tempfile::tempdir().expect("tempdir");
        let src = dir.path().join("crates/demo/src");
        fs::create_dir_all(&src).expect("mkdir");
        let manifest = dir.path().join("crates/demo/Cargo.toml");
        fs::write(
            &manifest,
            "[package]\nname = \"demo\"\nversion = \"0.0.0\"\nedition = \"2021\"\n\n[workspace]\n",
        )
        .expect("write manifest");
        let path = src.join("lib.rs");
        fs::write(&path, source).expect("write");
        let metadata = MetadataCommand::new()
            .manifest_path(&manifest)
            .no_deps()
            .exec()
            .expect("metadata");
        let config = StyleConfig::default();
        let scan = Scan::new(dir.path());
        let scope = Scope::default();
        let ctx = Context {
            indexes: &kithara_devtools_ratchet::SharedIndexes::default(),
            redundant_accessors: None,
            workspace_root: dir.path(),
            metadata: &metadata,
            scan: &scan,
            scope: &scope,
            config: &config,
        };

        run_fix(&registry(), &Some(HashSet::from(checks)), &ctx, true).expect("fix");
        fs::read_to_string(&path).expect("read")
    }

    #[test]
    fn the_chain_reruns_until_a_later_fix_leaves_no_work_for_an_earlier_one() {
        let src = "pub struct S;\n\nimpl S {\n    fn post(&self) {\n        let _ = self;\n    }\n\n    fn take(&self) {\n        let _ = self;\n    }\n    const A: u8 = 0;\n    const B: u8 = 1;\n}\n";

        assert_eq!(
            fixed_lib(src, ["declaration_spacing", "trait_item_order"]),
            "pub struct S;\n\nimpl S {\n    const A: u8 = 0;\n    const B: u8 = 1;\n\n    fn post(&self) {\n        let _ = self;\n    }\n\n    fn take(&self) {\n        let _ = self;\n    }\n}\n",
        );
    }

    #[test]
    fn every_fix_edits_the_text_the_previous_fix_left() {
        let src = "pub struct S {\n    b: u8,\n    a: u8,\n}\n\nimpl S {\n    fn b(&self) {}\n\n    fn a(&self) {}\n}\n";

        assert_eq!(
            fixed_lib(src, ["struct_field_order", "trait_item_order"]),
            "pub struct S {\n    a: u8,\n    b: u8,\n}\n\nimpl S {\n    fn a(&self) {}\n\n    fn b(&self) {}\n}\n",
        );
    }
}
