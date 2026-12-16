use std::{collections::HashSet, path::PathBuf};

use anyhow::Result;
#[cfg(test)]
use cargo_metadata::MetadataCommand;
use clap::Args;
use kithara_devtools_context::{Ctx, common::scope::Scope};
use kithara_devtools_ratchet::{
    Namespace,
    command::{
        CheckRun, OutputOptions, check_in_filter, prepare_run, registry_filter, select_checks,
    },
    scan::Scan,
    thresholds::register_plugins,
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
    let (config, thresholds) =
        prepare_run(&config_dir, &builtins, plugins, |_, thresholds, ids| {
            thresholds.built_ins(ids)
        })?;
    let mut registry = builtins;
    register_plugins(&mut registry, &thresholds, plugins)?;
    let scope = Scope::new(args.crates.clone(), args.paths.clone()).with_metadata(metadata);

    let ctx = Context::new(&config, metadata, &workspace_root, &scope, scan, indexes);
    let filter = registry_filter(Namespace::Style, &registry, &args.check)?;
    let selected = select_checks(registry.iter().map(Box::as_ref), &filter);
    let exclude = &workspace.config.lint_exclude;
    let run = CheckRun {
        output,
        namespace: Namespace::Style,
        config_dir: &config_dir,
        thresholds: &thresholds,
        exclude_paths: &exclude.paths,
        modules: &exclude.modules,
        timings: args.timings,
    };
    ctx.with_fixes(
        args.fix,
        |ctx| run_fix(&registry, &filter, ctx, args.allow_dirty),
        |ctx| {
            run.execute(ctx, &selected, |batch| {
                selected.par_iter().map(|check| batch.run(*check)).collect()
            })
        },
    )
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
            if !check_in_filter(check.id(), filter) {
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
