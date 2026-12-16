use std::{collections::HashSet, path::PathBuf};

use anyhow::Result;
#[cfg(test)]
use cargo_metadata::MetadataCommand;
use clap::Args;
use kithara_devtools_context::{Ctx, common::scope::Scope, util::ensure_clean_tree};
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
    checks::{Check, Context, RedundantAccessorsLookup, registry},
    config::IdiomsConfig,
};

#[derive(Debug, Default, Args)]
pub struct IdiomsArgs {
    #[arg(long)]
    pub report: Option<PathBuf>,
    #[arg(long, default_value = ".config/idioms")]
    pub config_dir: PathBuf,
    #[arg(long = "check")]
    pub check: Vec<String>,
    /// Restrict scan to specific crate(s) by name. Repeatable.
    #[arg(long = "crate", value_name = "NAME")]
    pub crates: Vec<String>,
    /// Restrict scan to workspace-relative path(s). Repeatable.
    #[arg(long = "path", value_name = "PATH")]
    pub paths: Vec<PathBuf>,
    /// Skip the dirty-tree gate that protects `--fix` from uncommitted edits.
    #[arg(long = "allow-dirty")]
    pub allow_dirty: bool,
    /// Apply safe idiom collapses in place, then re-run detection.
    #[arg(long)]
    pub fix: bool,
    #[arg(long)]
    pub json: bool,
    /// Print each check's wall time to stderr, slowest first.
    #[arg(long)]
    pub timings: bool,
    #[arg(long = "update-baseline")]
    pub update_baseline: bool,
}

/// Run idiomatic Rust checks and optional `--fix` passes according to `args`.
///
/// # Errors
/// Returns an error if configuration loading, checks, fixing, or reporting fails.
pub fn run(
    args: &IdiomsArgs,
    workspace: &Ctx,
    redundant_accessors: RedundantAccessorsLookup,
) -> Result<()> {
    let scan = Scan::new(&workspace.root);
    let indexes = kithara_devtools_ratchet::SharedIndexes::default();
    run_with_checks(args, workspace, redundant_accessors, &[], &scan, &indexes)
}

/// Run built-ins and registered workspace checks in one namespace.
///
/// # Errors
/// Returns configuration, check, fix or report errors.
pub fn run_with_checks(
    args: &IdiomsArgs,
    workspace: &Ctx,
    redundant_accessors: RedundantAccessorsLookup,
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
    let ctx = Context {
        redundant_accessors: Some(redundant_accessors),
        ..ctx
    };
    let filter = registry_filter(Namespace::Idioms, &registry, &args.check)?;
    let selected = select_checks(registry.iter().map(Box::as_ref), &filter);
    let exclude = &workspace.config.lint_exclude;
    let run = CheckRun {
        output,
        namespace: Namespace::Idioms,
        config_dir: &config_dir,
        thresholds: &thresholds,
        exclude_paths: &exclude.runtime_paths(),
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

fn run_fix(
    registry: &[Box<dyn Check<IdiomsConfig> + '_>],
    filter: &Option<HashSet<&str>>,
    ctx: &Context<'_>,
    allow_dirty: bool,
) -> Result<()> {
    ensure_clean_tree(ctx.workspace_root, allow_dirty, "xtask lint idioms")?;
    let mut writes = 0;
    let mut changes = Vec::new();
    let mut skipped = Vec::new();
    for check in registry {
        if !check_in_filter(check.id(), filter) {
            continue;
        }
        let effective_scope = check.policy().scope(ctx.scope);
        let check_ctx = Context {
            scope: &effective_scope,
            ..*ctx
        };
        if !check.is_fixable() {
            continue;
        }
        let outcome = check.fix(&check_ctx, true)?;
        writes += outcome.writes;
        changes.extend(
            outcome
                .changes
                .into_iter()
                .map(|value| format!("idioms/{}: {value}", check.id())),
        );
        skipped.extend(
            outcome
                .skipped
                .into_iter()
                .map(|value| format!("idioms/{}: {value}", check.id())),
        );
    }
    println!("idioms fix: wrote {writes} file(s)");
    for change in changes {
        println!("  changed — {change}");
    }
    for reason in skipped {
        println!("  skipped — {reason}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::{fs, path::Path};

    use kithara_devtools_context::common::{project::ProjectConfig, scope::Scope};
    use kithara_devtools_ratchet::{
        run_check, thresholds::Thresholds, verdict_cache::VerdictCache, violation::Violation,
    };

    use super::*;
    use crate::checks;

    #[test]
    fn derivable_policy_adds_tests_and_xtask_only_to_empty_scope() {
        let root = Path::new("/workspace");
        assert_eq!(Scope::default().roots(root), vec![root.join("crates")]);
        assert_eq!(
            Scope::default().with_workspace_sources().roots(root),
            vec![root.join("crates"), root.join("tests"), root.join("xtask")]
        );
        let explicit = Scope::new(vec!["kithara-queue".into()], vec![]);
        assert_eq!(
            explicit.clone().with_workspace_sources().roots(root),
            explicit.roots(root)
        );
    }

    fn driver_findings(
        check: &dyn Check<IdiomsConfig>,
        ctx: &Context<'_>,
        cache: &VerdictCache,
    ) -> Vec<Violation> {
        let exclude = ProjectConfig::default().lint_exclude;
        CheckRun {
            namespace: Namespace::Idioms,
            config_dir: ctx.workspace_root,
            thresholds: &Thresholds::default(),
            exclude_paths: &exclude.runtime_paths(),
            modules: &exclude.modules,
            timings: false,
            output: OutputOptions::new(None, false, false),
        }
        .batch(ctx, cache)
        .run(check)
        .expect("check")
        .1
    }

    /// Reports each file of its scope by its path, in key order, as a check
    /// that sorts its findings does.
    struct EveryFile;

    impl Check<IdiomsConfig> for EveryFile {
        fn id(&self) -> &'static str {
            "every_file"
        }

        fn run(&self, ctx: &Context<'_>) -> Result<Vec<Violation>> {
            let mut found: Vec<Violation> = ctx
                .scan
                .rs_files(ctx.scope)?
                .iter()
                .map(|path| {
                    let key =
                        kithara_devtools_ratchet::walker::relative_to(ctx.workspace_root, path)
                            .to_string_lossy()
                            .into_owned();
                    Violation::warn(self.id(), key, "seen")
                })
                .collect();
            found.sort_by(|a, b| a.key.cmp(&b.key));
            Ok(found)
        }
    }

    /// A module file sorts before its directory's files by key and after
    /// them by path, so a check judged file by file meets its files in
    /// another order than the one it reports in over the whole scope.
    fn fake_redundant_accessors(
        _metadata: &cargo_metadata::Metadata,
        workspace_root: &Path,
        _scope: &Scope,
    ) -> Result<std::collections::BTreeSet<String>> {
        anyhow::ensure!(
            !workspace_root.as_os_str().is_empty(),
            "workspace root must be set"
        );
        let mut set = std::collections::BTreeSet::new();
        if let Ok(text) = fs::read_to_string(workspace_root.join("crates/one/src/b.rs"))
            && text.contains("pub name:")
        {
            set.insert("crates/one/src/a.rs::User::name".to_owned());
        }
        Ok(set)
    }

    #[test]
    fn a_check_judged_file_by_file_reports_as_it_does_over_the_whole_scope() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("crates").join("one").join("src");
        fs::create_dir_all(src.join("a")).unwrap();
        fs::write(src.join("a.rs"), "").unwrap();
        fs::write(src.join("a").join("b.rs"), "").unwrap();
        let metadata = MetadataCommand::new().exec().unwrap();
        let config = IdiomsConfig::default();
        let scope = Scope::default();
        let scan = Scan::new(dir.path());
        let ctx = Context {
            indexes: &kithara_devtools_ratchet::SharedIndexes::default(),
            config: &config,
            metadata: &metadata,
            workspace_root: dir.path(),
            scan: &scan,
            scope: &scope,
            redundant_accessors: Some(fake_redundant_accessors),
        };
        let cache = VerdictCache::open(
            &dir.path().join("target"),
            "idioms",
            &std::env::current_exe().unwrap(),
            dir.path(),
            "",
        )
        .unwrap();
        let whole: Vec<String> = EveryFile
            .run(&ctx)
            .unwrap()
            .into_iter()
            .map(|violation| violation.key)
            .collect();

        for run in ["cold", "warm"] {
            let keys: Vec<String> = driver_findings(&EveryFile, &ctx, &cache)
                .into_iter()
                .map(|violation| violation.key)
                .collect();
            assert_eq!(keys, whole, "{run}");
        }
    }

    /// Findings as sorted key and message pairs.
    type Findings = Vec<(String, String)>;

    /// What the driver reports for `check` over the tree at `root`, and what
    /// the check finds over its whole scope there.
    fn driver_and_whole(
        check: &dyn Check<IdiomsConfig>,
        root: &Path,
        cache: &VerdictCache,
    ) -> (Findings, Findings) {
        let metadata = MetadataCommand::new()
            .manifest_path(root.join("Cargo.toml"))
            .no_deps()
            .exec()
            .unwrap();
        let mut config = IdiomsConfig::default();
        config.thresholds.derivable_event.enabled = true;
        config.thresholds.derivable_event.owner_path = Some("crates/kithara-events".into());
        let workspace_root = metadata.workspace_root.as_std_path();
        let scope = Scope::default().with_metadata(&metadata);
        let scan = Scan::new(workspace_root);
        let ctx = Context {
            indexes: &kithara_devtools_ratchet::SharedIndexes::default(),
            workspace_root,
            config: &config,
            metadata: &metadata,
            scan: &scan,
            scope: &scope,
            redundant_accessors: Some(fake_redundant_accessors),
        };
        let findings = |violations: Vec<Violation>| {
            let mut pairs: Findings = violations
                .into_iter()
                .map(|violation| (violation.key, violation.message))
                .collect();
            pairs.sort();
            pairs
        };
        let driver = findings(driver_findings(check, &ctx, cache));
        let effective = check.policy().scope(&scope);
        let whole = findings(
            check
                .run(&Context {
                    scope: &effective,
                    ..ctx
                })
                .unwrap(),
        );
        (driver, whole)
    }

    /// The driver judges `files`, then `neighbour` is written beside them,
    /// and the driver must report what the check then finds over its whole
    /// scope. The neighbour changes those findings, or agreeing would prove
    /// nothing; a verdict kept per file for an unchanged file would miss it.
    fn the_driver_follows_a_neighbour(
        check: &dyn Check<IdiomsConfig>,
        files: &[(&str, &str)],
        neighbour: (&str, &str),
    ) {
        // Cargo metadata canonicalizes the workspace root (on macOS, `/var`
        // is a symlink to `/private/var`), and the driver pairs a source file
        // with the metadata's spelling of it by path identity. The fixture
        // must hand the driver the same spelling the metadata returns, or the
        // pairing degrades identically before and after a neighbour write and
        // the neighbour's effect on the verdict disappears.
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let write = |(rel, source): (&str, &str)| {
            let path = root.join(rel);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, source).unwrap();
        };
        write((
            "Cargo.toml",
            "[workspace]\nmembers = [\"crates/one\"]\nresolver = \"2\"\n",
        ));
        write((
            "crates/one/Cargo.toml",
            "[package]\nname = \"one\"\nversion = \"0.0.0\"\nedition = \"2024\"\n",
        ));
        write(("crates/one/src/lib.rs", ""));
        files.iter().copied().for_each(write);
        let cache = VerdictCache::open(
            &root.join("target"),
            "idioms",
            &std::env::current_exe().unwrap(),
            &root,
            "",
        )
        .unwrap();
        let (_, before) = driver_and_whole(check, &root, &cache);

        write(neighbour);
        let (driver, after) = driver_and_whole(check, &root, &cache);

        assert_ne!(before, after, "the neighbour changes nothing");
        assert_eq!(driver, after, "{}", check.id());
    }

    #[test]
    fn a_rust_only_event_needs_no_ffi_forwarding_and_manual_impls_stay_denied() {
        use checks::derivable_event::DerivableEvent;

        let dir = tempfile::tempdir().unwrap();
        // See `the_driver_follows_a_neighbour`: one canonical spelling of the
        // fixture root, the spelling cargo metadata returns.
        let root = dir.path().canonicalize().unwrap();
        let src = root.join("crates/one/src");
        fs::create_dir_all(&src).unwrap();
        fs::write(
            root.join("Cargo.toml"),
            "[workspace]\nmembers = [\"crates/one\"]\nresolver = \"2\"\n",
        )
        .unwrap();
        fs::write(
            src.parent().unwrap().join("Cargo.toml"),
            "[package]\nname = \"one\"\nversion = \"0.0.0\"\nedition = \"2024\"\n",
        )
        .unwrap();
        fs::write(
            src.join("lib.rs"),
            "#[derive(Clone, Debug, Event)] pub struct Internal;\n",
        )
        .unwrap();
        let cache = VerdictCache::open(
            &root.join("target"),
            "idioms",
            &std::env::current_exe().unwrap(),
            &root,
            "",
        )
        .unwrap();

        for run in ["cold", "warm"] {
            let (driver, whole) = driver_and_whole(&DerivableEvent, &root, &cache);
            assert!(whole.is_empty(), "{run}: {whole:?}");
            assert_eq!(driver, whole, "{run}");
        }

        let ffi = root.join("crates/kithara-ffi/src");
        fs::create_dir_all(&ffi).unwrap();
        fs::write(
            ffi.join("lib.rs"),
            "#[derive(EventSet)] pub enum All { Internal(Internal) }\n",
        )
        .unwrap();
        let (driver, whole) = driver_and_whole(&DerivableEvent, &root, &cache);
        assert!(whole.is_empty(), "{whole:?}");
        assert_eq!(driver, whole);

        fs::write(
            src.join("lib.rs"),
            "#[derive(Clone, Debug)] pub struct Internal;\nimpl Event for Internal {}\n",
        )
        .unwrap();
        let (driver, whole) = driver_and_whole(&DerivableEvent, &root, &cache);
        assert_eq!(
            whole,
            vec![(
                "crates/one/src/lib.rs::Internal".into(),
                "Internal implements Event by hand outside the configured Event owner".into(),
            )]
        );
        assert_eq!(driver, whole);
    }

    #[test]
    fn an_event_verdict_is_cached_for_the_source_snapshot_it_judged() {
        use checks::derivable_event::DerivableEvent;

        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("crates/one/src/lib.rs");
        fs::create_dir_all(src.parent().unwrap()).unwrap();
        let manual = "#[derive(Clone, Debug)] pub struct Internal;\nimpl Event for Internal {}\n";
        fs::write(&src, manual).unwrap();
        let metadata = MetadataCommand::new().exec().unwrap();
        let mut config = IdiomsConfig::default();
        config.thresholds.derivable_event.enabled = true;
        config.thresholds.derivable_event.owner_path = Some("crates/kithara-events".into());
        let scope = Scope::default();
        let scan = Scan::new(dir.path());
        assert_eq!(scan.source(&src).unwrap().as_str(), manual);
        let ctx = Context {
            indexes: &kithara_devtools_ratchet::SharedIndexes::default(),
            config: &config,
            metadata: &metadata,
            workspace_root: dir.path(),
            scan: &scan,
            scope: &scope,
            redundant_accessors: Some(fake_redundant_accessors),
        };
        let cache = VerdictCache::open(
            &dir.path().join("target"),
            "idioms",
            &std::env::current_exe().unwrap(),
            dir.path(),
            "",
        )
        .unwrap();

        fs::write(
            &src,
            "#[derive(Clone, Debug, Event)] pub struct Internal;\n",
        )
        .unwrap();
        let snapshot = run_check(&DerivableEvent, &ctx, &cache).expect("snapshot");
        assert_eq!(snapshot.len(), 1);
        assert_eq!(snapshot[0].key, "crates/one/src/lib.rs::Internal");

        fs::write(&src, manual).unwrap();
        let scan = Scan::new(dir.path());
        let restored =
            run_check(&DerivableEvent, &Context { scan: &scan, ..ctx }, &cache).expect("updated");
        assert_eq!(restored.len(), 1);
        assert_eq!(restored[0].key, snapshot[0].key);
        assert_eq!(restored[0].message, snapshot[0].message);
    }

    /// A getter is redundant when its declaration's public field already
    /// exposes it, even when that declaration lives in another module.
    #[test]
    fn a_getter_is_judged_with_the_fields_that_already_expose_it() {
        use checks::derivable_getter::DerivableGetter;

        the_driver_follows_a_neighbour(
            &DerivableGetter,
            &[
                ("crates/one/src/lib.rs", "mod a;\nmod b;\n"),
                (
                    "crates/one/src/a.rs",
                    "use crate::b::User;\nimpl User { pub fn name(&self) -> &str { &self.name } }\n",
                ),
                (
                    "crates/one/src/b.rs",
                    "pub struct User {\n    pub(super) name: String,\n}\n",
                ),
            ],
            (
                "crates/one/src/b.rs",
                "pub struct User {\n    pub name: String,\n}\n",
            ),
        );
    }

    /// A wrapper's economy counts the calls and the namesakes across its
    /// crate, so a second function of its name elsewhere makes it unknown.
    #[test]
    fn a_wrapper_is_judged_with_the_rest_of_its_crate() {
        use checks::thin_wrapper_economy::ThinWrapperEconomy;

        let calls = (0..7)
            .map(|index| {
                format!(
                    "    fn call_{index}() -> Result<(), DecodeError> {{\n        Err(channel_disconnected(\"output\"))\n    }}\n"
                )
            })
            .collect::<String>();
        let wrapper = "fn channel_disconnected(channel: &'static str) -> DecodeError {\n    DecodeError::backend(WebCodecsError::ChannelDisconnected { channel })\n}\n";
        the_driver_follows_a_neighbour(
            &ThinWrapperEconomy,
            &[
                // rustfmt measures what the wrapper saves under the
                // workspace's own configuration.
                ("rustfmt.toml", ""),
                (
                    "crates/one/src/a.rs",
                    &format!("{wrapper}\nstruct Codec;\n\nimpl Codec {{\n{calls}}}\n"),
                ),
            ],
            ("crates/one/src/b.rs", wrapper),
        );
    }

    #[test]
    fn event_policy_stays_production_only() {
        use checks::{Check, derivable_event::DerivableEvent};
        let event = DerivableEvent;
        assert_eq!(event.policy(), checks::CheckPolicy::Default);
    }
}
