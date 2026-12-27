use std::{fs, path::PathBuf};

use anyhow::{Context as _, Result, bail};
#[cfg(test)]
use cargo_metadata::MetadataCommand;
use clap::Args;
use kithara_devtools_context::{Ctx, common::scope::Scope, util::ensure_clean_tree};
use kithara_devtools_ratchet::{
    Namespace, SharedIndexes, execution, report,
    scan::Scan,
    thresholds::{Thresholds, register_plugins},
    verdict_cache::VerdictCache,
    violation::Report,
};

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

/// Run idiom checks and optional `--fix` passes.
/// # Errors
/// Returns config, check, fix, or report errors.
pub fn run(
    args: &IdiomsArgs,
    workspace: &Ctx,
    redundant_accessors: RedundantAccessorsLookup,
) -> Result<()> {
    let scan = Scan::new(&workspace.root);
    let indexes = SharedIndexes::default();
    run_with_checks(args, workspace, redundant_accessors, &[], &scan, &indexes)
}

/// Run built-in and registered checks.
/// # Errors
/// Returns config, check, fix, or report errors.
pub fn run_with_checks(
    args: &IdiomsArgs,
    workspace: &Ctx,
    redundant_accessors: RedundantAccessorsLookup,
    plugins: &[&dyn Check],
    scan: &Scan,
    indexes: &SharedIndexes,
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
    let config = IdiomsConfig::load_with_thresholds(&config_dir, &thresholds, &built_in_ids)?;
    let mut registry = builtins;
    register_plugins(&mut registry, &thresholds, plugins)?;
    let scope = Scope::new(args.crates.clone(), args.paths.clone()).with_metadata(metadata);

    let fix_scan = Scan::new(&workspace_root);
    let fix_indexes = SharedIndexes::default();
    let ctx = Context {
        indexes: if args.fix { &fix_indexes } else { indexes },
        metadata,
        redundant_accessors: Some(redundant_accessors),
        workspace_root: &workspace_root,
        config: &config,
        scope: &scope,
        scan: if args.fix { &fix_scan } else { scan },
    };

    let selected = execution::select_checks(&registry, &args.check, Namespace::Idioms)?;

    if args.fix {
        run_fix(&selected, &ctx, args.allow_dirty)?;
    }

    let project = &workspace.config;

    let refreshed_scan = Scan::new(&workspace_root);
    let refreshed_indexes = SharedIndexes::default();
    let ctx = Context {
        scan: if args.fix { &refreshed_scan } else { scan },
        indexes: if args.fix {
            &refreshed_indexes
        } else {
            indexes
        },
        ..ctx
    };

    let ran: Vec<&'static str> = selected.iter().map(|check| check.id()).collect();

    let cache = VerdictCache::open(
        metadata.target_directory.as_std_path(),
        "idioms",
        &std::env::current_exe().context("locate the running linter")?,
        &workspace_root,
        &format!("{config:?}{thresholds:?}"),
    )?;
    let outcomes = execution::run_checks(&selected, &ctx, project, Namespace::Idioms, &cache)?;

    if args.timings {
        let rows: Vec<_> = ran
            .iter()
            .copied()
            .zip(outcomes.iter().map(|(elapsed, _)| *elapsed))
            .collect();
        report::print_timings("idioms", &rows);
    }

    let mut report = Report::default();
    for (check, (_, violations)) in selected.iter().zip(outcomes) {
        report.extend_with_autofix(violations, check.autofix_hint(Namespace::Idioms).as_deref());
    }

    let Some(diff) = execution::baseline(
        &report,
        &config_dir,
        &scope,
        Namespace::Idioms,
        args.update_baseline,
    )?
    else {
        return Ok(());
    };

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
        report::print_report(&report, &ran, &diff, Some("idioms"));
    }

    if diff.has_failures() {
        report::print_ratchet_failures(&diff);
        bail!(
            "idioms ratchet failed: {} regression(s), {} new violation(s)",
            diff.regressions.len(),
            diff.new_violations.len(),
        );
    }
    Ok(())
}

fn run_fix(
    selected: &[&dyn Check<IdiomsConfig>],
    ctx: &Context<'_>,
    allow_dirty: bool,
) -> Result<()> {
    ensure_clean_tree(ctx.workspace_root, allow_dirty, "xtask lint idioms")?;
    let mut writes = 0;
    let mut changes = Vec::new();
    let mut skipped = Vec::new();
    execution::fix_checks(selected, ctx, true, |check, outcome| {
        let Some(outcome) = outcome else {
            return;
        };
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
    })?;
    println!("idioms fix: wrote {writes} file(s)");
    for change in changes {
        println!("  changed — {change}");
    }
    for reason in skipped {
        println!("  skipped — {reason}");
    }
    Ok(())
}

fn validate(args: &IdiomsArgs) -> Result<()> {
    if args.update_baseline && (args.report.is_some() || args.json) {
        bail!("--update-baseline cannot be combined with --report or --json");
    }
    if args.json && args.report.is_some() {
        bail!("--json and --report are mutually exclusive");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use kithara_devtools_context::common::{project::ProjectConfig, scope::Scope};
    use kithara_devtools_ratchet::violation::Violation;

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
            indexes: &SharedIndexes::default(),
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
            let keys: Vec<String> = execution::run_checks(
                &[&EveryFile],
                &ctx,
                &ProjectConfig::default(),
                Namespace::Idioms,
                &cache,
            )
            .unwrap()
            .into_iter()
            .flat_map(|(_, violations)| violations)
            .map(|violation| violation.key)
            .collect();
            assert_eq!(keys, whole, "{run}");
        }
    }

    type Findings = Vec<(String, String)>;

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
            indexes: &SharedIndexes::default(),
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
        let driver = findings(
            execution::run_checks(
                &[check],
                &ctx,
                &ProjectConfig::default(),
                Namespace::Idioms,
                cache,
            )
            .unwrap()
            .into_iter()
            .flat_map(|(_, violations)| violations)
            .collect(),
        );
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

    fn the_driver_follows_a_neighbour(
        check: &dyn Check<IdiomsConfig>,
        files: &[(&str, &str)],
        neighbour: (&str, &str),
    ) {
        // Canonicalize so fixture paths match cargo metadata (macOS `/var` -> `/private/var`).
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
            indexes: &SharedIndexes::default(),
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
        let snapshot = kithara_devtools_ratchet::run_check(&DerivableEvent, &ctx, &cache).unwrap();
        assert_eq!(snapshot.len(), 1);
        assert_eq!(snapshot[0].key, "crates/one/src/lib.rs::Internal");

        fs::write(&src, manual).unwrap();
        let scan = Scan::new(dir.path());
        let restored = kithara_devtools_ratchet::run_check(
            &DerivableEvent,
            &Context { scan: &scan, ..ctx },
            &cache,
        )
        .unwrap();
        assert_eq!(restored.len(), 1);
        assert_eq!(restored[0].key, snapshot[0].key);
        assert_eq!(restored[0].message, snapshot[0].message);
    }

    #[test]
    fn a_derivable_clone_verdict_is_cached_for_the_source_snapshot_it_judged() {
        use checks::derivable_clone::DerivableClone;

        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("crates/one/src/lib.rs");
        fs::create_dir_all(src.parent().unwrap()).unwrap();
        let manual = "struct Handle { inner: usize }\nimpl Clone for Handle { fn clone(&self) -> Self { Self { inner: self.inner.clone() } } }\n";
        fs::write(&src, manual).unwrap();
        let metadata = MetadataCommand::new().exec().unwrap();
        let config = IdiomsConfig::default();
        let scope = Scope::default();
        let scan = Scan::new(dir.path());
        assert_eq!(scan.source(&src).unwrap().as_str(), manual);
        let ctx = Context {
            indexes: &SharedIndexes::default(),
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

        fs::write(&src, "#[derive(Clone)] struct Handle { inner: usize }\n").unwrap();
        let snapshot = kithara_devtools_ratchet::run_check(&DerivableClone, &ctx, &cache).unwrap();
        assert_eq!(snapshot.len(), 1);
        assert_eq!(snapshot[0].key, "crates/one/src/lib.rs:2:0");

        fs::write(&src, manual).unwrap();
        let scan = Scan::new(dir.path());
        let restored = kithara_devtools_ratchet::run_check(
            &DerivableClone,
            &Context { scan: &scan, ..ctx },
            &cache,
        )
        .unwrap();
        assert_eq!(restored.len(), 1);
        assert_eq!(restored[0].key, snapshot[0].key);
        assert_eq!(restored[0].message, snapshot[0].message);
    }

    #[test]
    fn getter_fix_preserves_must_use_and_is_idempotent() -> Result<()> {
        use checks::derivable_getter::DerivableGetter;

        let dir = tempfile::tempdir()?;
        let root = dir.path().canonicalize()?;
        let package = root.join("crates/one");
        let manifest = package.join("Cargo.toml");
        let src = package.join("src/lib.rs");
        fs::create_dir_all(package.join("src"))?;
        fs::write(
            root.join("Cargo.toml"),
            "[workspace]\nmembers = [\"crates/one\"]\nresolver = \"2\"\n[workspace.dependencies]\nfieldwork = \"0.5\"\n",
        )?;
        fs::write(
            &manifest,
            "[package]\nname = \"one\"\nversion = \"0.0.0\"\nedition = \"2024\"\n[dependencies]\n",
        )?;
        let manual = "    #[must_use]\n    pub fn value(&self) -> u32 { self.value }";
        fs::write(
            &src,
            format!(
                "pub struct Item {{\n    value: u32,\n}}\nimpl Item {{\n{manual}\n    #[inline]\n    pub fn value_mut(&mut self) -> &mut u32 {{ &mut self.value }}\n    pub fn set_value(&mut self, value: u32) {{ self.value = value; }}\n}}\n"
            ),
        )?;
        let metadata = MetadataCommand::new()
            .manifest_path(root.join("Cargo.toml"))
            .no_deps()
            .exec()?;
        let apply = || {
            let ctx = Context {
                indexes: &SharedIndexes::default(),
                workspace_root: &root,
                config: &IdiomsConfig::default(),
                metadata: &metadata,
                scan: &Scan::new(&root),
                scope: &Scope::default().with_metadata(&metadata),
                redundant_accessors: Some(fake_redundant_accessors),
            };
            run_fix(&[&DerivableGetter], &ctx, true)
        };
        apply()?;
        let fixed = fs::read_to_string(&src)?;
        let dependencies = fs::read_to_string(&manifest)?;
        assert!(fixed.contains(manual));
        assert!(fixed.contains("get_mut"));
        assert!(fixed.contains("set(chain = false)"));
        assert!(!fixed.contains("fn value_mut"));
        assert!(!fixed.contains("fn set_value"));
        assert!(dependencies.contains("fieldwork = { workspace = true }"));
        apply()?;
        assert_eq!(fs::read_to_string(src)?, fixed);
        assert_eq!(fs::read_to_string(manifest)?, dependencies);
        Ok(())
    }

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
