#![cfg(feature = "lint")]

use std::{
    fs,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

use anyhow::Result;
use kithara_devtools::{
    CoreCommand, Ctx, PluginRegistry,
    lint::{LintArgs, LintCommand},
    run_with_plugins,
    style::StyleArgs,
};
use kithara_devtools_ratchet::{
    Check, CheckContext, Namespace, ScanPolicy, thresholds::Thresholds, violation::Violation,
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

#[test]
fn plugins_share_baselines_and_warm_verdicts_and_validate_before_execution() -> Result<()> {
    let dir = tempfile::tempdir()?;
    fs::create_dir(dir.path().join("src"))?;
    fs::create_dir_all(dir.path().join(".config/style"))?;
    fs::write(
        dir.path().join("Cargo.toml"),
        "[package]\nname = 'sdk-fixture'\nversion = '0.0.0'\nedition = '2024'\n[workspace]\n",
    )?;
    fs::write(dir.path().join("src/lib.rs"), "pub struct Fixture;\n")?;
    let config = dir.path().join(".config/style/thresholds.toml");
    fs::write(&config, "[workspace_policy]\nenabled = true\n")?;
    let ctx = Ctx::load_from_manifest(&dir.path().join("Cargo.toml"))?;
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
