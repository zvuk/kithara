#![cfg(feature = "lint")]

use std::{
    fs,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

use anyhow::{Result, ensure};
use kithara_devtools::{
    CoreCommand, Ctx, PluginRegistry,
    arch::ArchArgs,
    lint::{LintArgs, LintCommand},
    run_with_plugins,
    style::StyleArgs,
};
use kithara_devtools_ratchet::{
    Check, CheckContext, Namespace, ScanPolicy, fix::FixOutcome, thresholds::Thresholds,
    violation::Violation,
};
use serde::Deserialize;

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Settings {
    enabled: bool,
}

struct WorkspaceCheck(Arc<AtomicUsize>);

impl Check for WorkspaceCheck {
    fn id(&self) -> &'static str {
        "workspace_policy"
    }

    fn caches_by_file(&self) -> bool {
        true
    }

    fn policy(&self) -> ScanPolicy {
        ScanPolicy::Unfiltered
    }

    fn validate_config(&self, config: &Thresholds) -> Result<()> {
        config.parse::<Settings>(self.id()).map(|_| ())
    }

    fn run(&self, ctx: &CheckContext<'_>) -> Result<Vec<Violation>> {
        self.0.fetch_add(1, Ordering::SeqCst);
        if !ctx.config.parse::<Settings>(self.id())?.enabled {
            return Ok(Vec::new());
        }
        Ok(ctx
            .scan
            .rs_files(ctx.scope)?
            .iter()
            .map(|path| {
                let rel = path
                    .strip_prefix(ctx.workspace_root)
                    .expect("workspace source");
                Violation::deny(self.id(), rel.display().to_string(), "workspace policy")
            })
            .collect())
    }
}

fn workspace() -> Result<(tempfile::TempDir, Ctx)> {
    let dir = tempfile::tempdir()?;
    fs::create_dir(dir.path().join("src"))?;
    fs::create_dir_all(dir.path().join(".config/style"))?;
    fs::write(
        dir.path().join("Cargo.toml"),
        "[package]\nname = 'sdk-fixture'\nversion = '0.0.0'\nedition = '2024'\nautotests = false\n[workspace]\n",
    )?;
    fs::write(dir.path().join("src/lib.rs"), "pub struct Fixture;\n")?;
    let ctx = Ctx::load_from_manifest(&dir.path().join("Cargo.toml"))?;
    Ok((dir, ctx))
}

#[test]
fn plugins_share_baselines_and_warm_verdicts_and_validate_before_execution() -> Result<()> {
    let (dir, ctx) = workspace()?;
    let config = dir.path().join(".config/style/thresholds.toml");
    fs::write(&config, "[workspace_policy]\nenabled = true\n")?;
    let calls = Arc::new(AtomicUsize::new(0));
    let mut plugins = PluginRegistry::default();
    plugins.add_check(Namespace::Style, WorkspaceCheck(Arc::clone(&calls)));
    let command = |update_baseline| {
        CoreCommand::Lint(LintArgs {
            command: Some(LintCommand::Style(StyleArgs {
                config_dir: ".config/style".into(),
                check: vec!["workspace_policy".into()],
                update_baseline,
                ..StyleArgs::default()
            })),
            crates: Vec::new(),
            paths: Vec::new(),
            allow_dirty: false,
            fix: false,
        })
    };
    run_with_plugins(&command(true), &ctx, &plugins)?;
    assert!(
        fs::read_to_string(dir.path().join(".config/style/baseline.toml"))?
            .contains("workspace_policy")
    );
    let cold = calls.load(Ordering::SeqCst);
    assert_eq!(cold, 1);
    for _ in 0..3 {
        run_with_plugins(&command(false), &ctx, &plugins)?;
    }
    assert_eq!(calls.load(Ordering::SeqCst), cold);
    fs::write(&config, "[workspace_policy]\nenabld = true\n")?;
    assert!(run_with_plugins(&command(false), &ctx, &plugins).is_err());
    fs::write(&config, "[unregistered]\n")?;
    assert!(run_with_plugins(&command(false), &ctx, &plugins).is_err());
    assert_eq!(calls.load(Ordering::SeqCst), cold);
    Ok(())
}

struct FixScope;

impl Check for FixScope {
    fn id(&self) -> &'static str {
        "fix_scope"
    }

    fn policy(&self) -> ScanPolicy {
        ScanPolicy::WorkspaceSources
    }

    fn is_fixable(&self) -> bool {
        true
    }

    fn run(&self, _ctx: &CheckContext<'_>) -> Result<Vec<Violation>> {
        Ok(Vec::new())
    }

    fn fix(&self, ctx: &CheckContext<'_>, apply: bool) -> Result<FixOutcome> {
        let path = ctx.workspace_root.join("tests/policy.rs");
        ensure!(
            apply && ctx.scan.rs_files(ctx.scope)?.contains(&path),
            "fix must see workspace sources"
        );
        ctx.scan.write(&path, "fn fixed() {}\n".into())?;
        Ok(FixOutcome {
            writes: 1,
            ..FixOutcome::default()
        })
    }
}

#[test]
fn arch_and_style_fixes_use_the_registered_scan_policy() -> Result<()> {
    let (dir, ctx) = workspace()?;
    fs::create_dir(dir.path().join("tests"))?;
    let path = dir.path().join("tests/policy.rs");
    for (namespace, command) in [
        (
            Namespace::Arch,
            LintCommand::Arch(ArchArgs {
                config_dir: ".config/arch".into(),
                check: vec!["fix_scope".into()],
                fix: true,
                apply: true,
                ..ArchArgs::default()
            }),
        ),
        (
            Namespace::Style,
            LintCommand::Style(StyleArgs {
                config_dir: ".config/style".into(),
                check: vec!["fix_scope".into()],
                fix: true,
                allow_dirty: true,
                ..StyleArgs::default()
            }),
        ),
    ] {
        fs::write(&path, "fn original() {}\n")?;
        let mut plugins = PluginRegistry::default();
        plugins.add_check(namespace, FixScope);
        run_with_plugins(
            &CoreCommand::Lint(LintArgs {
                command: Some(command),
                crates: Vec::new(),
                paths: Vec::new(),
                allow_dirty: true,
                fix: false,
            }),
            &ctx,
            &plugins,
        )?;
        assert_eq!(
            fs::read_to_string(&path)?,
            "fn fixed() {}\n",
            "{namespace:?}"
        );
    }
    Ok(())
}

#[test]
fn level_one_checks_are_registered_and_neutral() -> Result<()> {
    let (_directory, ctx) = workspace()?;
    let command = CoreCommand::Lint(LintArgs {
        command: Some(LintCommand::Arch(ArchArgs {
            config_dir: ".config/arch".into(),
            check: [
                "dep_quarantine",
                "dep_boundaries",
                "forbidden_sites",
                "build_script_hygiene",
            ]
            .map(String::from)
            .to_vec(),
            ..ArchArgs::default()
        })),
        crates: Vec::new(),
        paths: Vec::new(),
        allow_dirty: false,
        fix: false,
    });
    run_with_plugins(&command, &ctx, &PluginRegistry::default())
}

#[test]
fn level_one_checks_enforce_configured_workspace_rules() -> Result<()> {
    let (directory, _ctx) = workspace()?;
    fs::create_dir_all(directory.path().join("blocked/src"))?;
    fs::create_dir_all(directory.path().join(".config/arch"))?;
    fs::write(
        directory.path().join("Cargo.toml"),
        "[package]\nname='sdk-fixture'\nversion='0.1.0'\nedition='2024'\n[dependencies]\nrenamed={package='forbidden-dep',path='blocked'}\n[workspace]\nmembers=['blocked']\n",
    )?;
    fs::write(
        directory.path().join("blocked/Cargo.toml"),
        "[package]\nname='forbidden-dep'\nversion='0.1.0'\nedition='2024'\n",
    )?;
    fs::write(directory.path().join("blocked/src/lib.rs"), "")?;
    fs::write(
        directory.path().join("src/lib.rs"),
        "fn construct() { Restricted::new(); }\n",
    )?;
    fs::write(
        directory.path().join("build.rs"),
        "fn main() { println!(\"REVISION_ID\"); }\n",
    )?;
    fs::write(
        directory.path().join(".config/arch/thresholds.toml"),
        r#"
[dep_quarantine]
quarantined = ["forbidden-dep"]

[[dep_boundaries.rules]]
crates = ["sdk-fixture"]
forbidden = ["forbidden-dep"]

[forbidden_sites]
patterns = ["Restricted::new"]

[build_script_hygiene]
forbidden_inputs = ["REVISION_ID"]
require_rerun_directive = true
"#,
    )?;
    fs::write(
        directory.path().join(".config/xtask.toml"),
        "[lint_exclude]\npaths=['**/build.rs']\n",
    )?;
    let ctx = Ctx::load_from_manifest(&directory.path().join("Cargo.toml"))?;
    for id in [
        "dep_quarantine",
        "dep_boundaries",
        "forbidden_sites",
        "build_script_hygiene",
    ] {
        let report = format!("reports/{id}.md");
        let command = CoreCommand::Lint(LintArgs {
            command: Some(LintCommand::Arch(ArchArgs {
                report: Some(report.clone().into()),
                config_dir: ".config/arch".into(),
                check: vec![id.into()],
                ..ArchArgs::default()
            })),
            crates: Vec::new(),
            paths: Vec::new(),
            allow_dirty: false,
            fix: false,
        });
        assert!(
            run_with_plugins(&command, &ctx, &PluginRegistry::default()).is_err(),
            "{id}"
        );
        assert!(
            fs::read_to_string(directory.path().join(report))?.contains(id),
            "{id}"
        );
    }
    Ok(())
}
