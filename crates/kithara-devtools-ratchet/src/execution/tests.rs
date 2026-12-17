use std::{fs, path::Path};

use anyhow::{Result, bail};
use cargo_metadata::{Metadata, MetadataCommand};
use kithara_devtools_context::common::{project::ProjectConfig, scope::Scope};

use super::{baseline, fix_checks, run_checks, select_checks};
use crate::{
    Check, CheckContext, Namespace, ScanPolicy, SharedIndexes,
    fix::FixOutcome,
    scan::Scan,
    thresholds::Thresholds,
    verdict_cache::VerdictCache,
    violation::{Report, Violation},
};

struct Findings {
    id: &'static str,
    policy: ScanPolicy,
}

impl Check for Findings {
    fn id(&self) -> &'static str {
        self.id
    }

    fn policy(&self) -> ScanPolicy {
        self.policy
    }

    fn run(&self, _ctx: &CheckContext<'_>) -> Result<Vec<Violation>> {
        Ok([
            "src/z.rs:1:0",
            "src/a.rs:1:0",
            "xtask/src/lib.rs:1:0",
            "src/test.rs:1:0",
        ]
        .into_iter()
        .map(|key| Violation::deny(self.id, key, "finding"))
        .collect())
    }
}

fn metadata(root: &Path) -> Result<Metadata> {
    fs::create_dir_all(root.join("src"))?;
    fs::write(root.join("src/lib.rs"), "")?;
    fs::write(
        root.join("src/test.rs"),
        "#[cfg(test)] mod tests { fn helper() {} }",
    )?;
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname='execution-fixture'\nversion='0.0.0'\nedition='2024'\n[workspace]\n",
    )?;
    MetadataCommand::new()
        .manifest_path(root.join("Cargo.toml"))
        .no_deps()
        .exec()
        .map_err(Into::into)
}

#[test]
fn selection_validates_before_running_and_preserves_registry_order() -> Result<()> {
    let registry: Vec<Box<dyn Check>> = vec![
        Box::new(Findings {
            id: "second",
            policy: ScanPolicy::Default,
        }),
        Box::new(Findings {
            id: "first",
            policy: ScanPolicy::Default,
        }),
    ];
    for (namespace, label) in [
        (Namespace::Arch, ""),
        (Namespace::Idioms, "idioms "),
        (Namespace::Style, "style "),
    ] {
        for requested in [
            vec![],
            vec!["first".into(), "second".into(), "first".into()],
        ] {
            let selected = select_checks(&registry, &requested, namespace)?;
            assert_eq!(
                selected.iter().map(|check| check.id()).collect::<Vec<_>>(),
                ["second", "first"]
            );
        }
        let error = select_checks(&registry, &["missing".into()], namespace)
            .err()
            .ok_or_else(|| anyhow::anyhow!("unknown check accepted"))?;
        assert_eq!(
            error.to_string(),
            format!("unknown {label}check id: 'missing'")
        );
    }
    Ok(())
}

#[test]
fn namespace_exclusions_order_and_source_policies_are_preserved() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let metadata = metadata(dir.path())?;
    let config = Thresholds::default();
    let scan = Scan::new(dir.path());
    let indexes = SharedIndexes::default();
    let scope = Scope::default();
    let ctx = CheckContext::new(&config, &metadata, dir.path(), &scope, &scan, &indexes);
    let mut project = ProjectConfig::default();
    project.lint_exclude.tooling_paths = vec!["xtask/**".into()];
    for namespace in [Namespace::Arch, Namespace::Idioms, Namespace::Style] {
        let cache = VerdictCache::open(
            &dir.path().join("target"),
            namespace.as_str(),
            &std::env::current_exe()?,
            dir.path(),
            "",
        )?;
        for policy in [
            ScanPolicy::Default,
            ScanPolicy::WorkspaceSources,
            ScanPolicy::Unfiltered,
        ] {
            let check = Findings {
                id: "fixture",
                policy,
            };
            let outcomes = run_checks(&[&check], &ctx, &project, namespace, &cache)?;
            let keys: Vec<_> = outcomes[0]
                .1
                .iter()
                .map(|finding| finding.key.as_str())
                .collect();
            let expected = match (namespace, policy.keeps_source_findings()) {
                (Namespace::Arch, false) => vec!["src/z.rs:1:0", "src/a.rs:1:0"],
                (Namespace::Arch, true) => vec![
                    "src/z.rs:1:0",
                    "src/a.rs:1:0",
                    "xtask/src/lib.rs:1:0",
                    "src/test.rs:1:0",
                ],
                (Namespace::Idioms, false) => vec!["src/a.rs:1:0", "src/z.rs:1:0"],
                (Namespace::Style, false) => {
                    vec!["src/a.rs:1:0", "src/z.rs:1:0", "xtask/src/lib.rs:1:0"]
                }
                (_, true) => vec![
                    "src/a.rs:1:0",
                    "src/test.rs:1:0",
                    "src/z.rs:1:0",
                    "xtask/src/lib.rs:1:0",
                ],
            };
            assert_eq!(keys, expected, "{namespace:?}, {policy:?}");
        }
    }
    Ok(())
}

#[test]
fn scoped_baselines_do_not_report_unselected_improvements() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut report = Report::default();
    report.extend([
        Violation::deny("fixture", "src/a.rs:1:0", "a"),
        Violation::deny("fixture", "src/b.rs:1:0", "b"),
    ]);
    for namespace in [Namespace::Arch, Namespace::Idioms, Namespace::Style] {
        let config_dir = dir.path().join(namespace.as_str());
        assert!(baseline(&report, &config_dir, &Scope::default(), namespace, true)?.is_none());
        let scoped = Scope::new(Vec::new(), vec!["src/a.rs".into()]);
        let mut selected = Report::default();
        selected.extend([report.violations[0].clone()]);
        let diff = baseline(&selected, &config_dir, &scoped, namespace, false)?
            .ok_or_else(|| anyhow::anyhow!("comparison updated baseline"))?;
        assert!(!diff.has_failures());
        assert!(diff.improvements.is_empty());
    }
    Ok(())
}

#[test]
fn every_namespace_keeps_fresh_denies_in_the_ratchet_diff() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut report = Report::default();
    report.extend([
        Violation::deny("fixture", "src/lib.rs:1:0", "deny"),
        Violation::warn("fixture", "src/lib.rs:2:0", "warn"),
    ]);
    for namespace in [Namespace::Arch, Namespace::Idioms, Namespace::Style] {
        let diff = baseline(
            &report,
            &dir.path().join(namespace.as_str()),
            &Scope::default(),
            namespace,
            false,
        )?
        .ok_or_else(|| anyhow::anyhow!("comparison updated baseline"))?;
        assert!(diff.has_failures());
        assert_eq!(diff.new_violations.len(), 1);
        assert_eq!(diff.new_violations[0].message, "deny");
    }
    Ok(())
}

struct Rewrite(&'static str);

impl Check for Rewrite {
    fn id(&self) -> &'static str {
        self.0
    }

    fn is_fixable(&self) -> bool {
        self.0 != "no_fix"
    }

    fn policy(&self) -> ScanPolicy {
        ScanPolicy::WorkspaceSources
    }

    fn fix(&self, ctx: &CheckContext<'_>, apply: bool) -> Result<FixOutcome> {
        if self.0 == "failure" {
            bail!("fix failed");
        }
        let path = ctx.workspace_root.join("tests/policy.rs");
        anyhow::ensure!(
            ctx.scan.rs_files(ctx.scope)?.contains(&path),
            "fix scope lost workspace sources"
        );
        if apply {
            ctx.scan.write(&path, "fn fixed() {}".into())?;
        }
        Ok(FixOutcome {
            writes: 1,
            ..FixOutcome::default()
        })
    }

    fn run(&self, _ctx: &CheckContext<'_>) -> Result<Vec<Violation>> {
        Ok(Vec::new())
    }
}

#[test]
fn fixing_retains_scope_preview_and_outcomes_before_an_error() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let metadata = metadata(dir.path())?;
    fs::create_dir(dir.path().join("tests"))?;
    let path = dir.path().join("tests/policy.rs");
    fs::write(&path, "fn original() {}")?;
    let config = Thresholds::default();
    let scan = Scan::new(dir.path());
    let indexes = SharedIndexes::default();
    let scope = Scope::default();
    let ctx = CheckContext::new(&config, &metadata, dir.path(), &scope, &scan, &indexes);
    let selected: &[&dyn Check] = &[&Rewrite("rewrite"), &Rewrite("no_fix"), &Rewrite("failure")];
    for apply in [false, true] {
        let mut outcomes = Vec::new();
        let error = fix_checks(selected, &ctx, apply, |check, outcome| {
            outcomes.push((check.id(), outcome.map(|outcome| outcome.writes)));
        })
        .err()
        .ok_or_else(|| anyhow::anyhow!("fix failure was swallowed"))?;
        assert_eq!(error.to_string(), "fix failed");
        assert_eq!(outcomes, [("rewrite", Some(1)), ("no_fix", None)]);
        assert_eq!(
            fs::read_to_string(&path)?,
            if apply {
                "fn fixed() {}"
            } else {
                "fn original() {}"
            }
        );
    }
    Ok(())
}

#[test]
fn exclusions_keep_production_findings_when_disk_adds_cfg_test_after_capture() -> Result<()> {
    struct LibFinding;

    impl Check for LibFinding {
        fn id(&self) -> &'static str {
            "lib_finding"
        }

        fn run(&self, _ctx: &CheckContext<'_>) -> Result<Vec<Violation>> {
            Ok(vec![Violation::deny(
                "lib_finding",
                "src/lib.rs:2:0",
                "prod",
            )])
        }
    }

    let dir = tempfile::tempdir()?;
    let metadata = metadata(dir.path())?;
    let lib = dir.path().join("src/lib.rs");
    fs::write(&lib, "fn prod() {\n    let value = 1;\n}\n")?;
    let config = Thresholds::default();
    let scan = Scan::new(dir.path());
    assert!(scan.source(&lib).is_some());

    fs::write(&lib, "#[cfg(test)]\nmod tests {\n    fn prod() {}\n}\n")?;

    let indexes = SharedIndexes::default();
    let scope = Scope::default();
    let ctx = CheckContext::new(&config, &metadata, dir.path(), &scope, &scan, &indexes);
    let cache = VerdictCache::open(
        &dir.path().join("target"),
        "idioms",
        &std::env::current_exe()?,
        dir.path(),
        "",
    )?;
    let outcomes = run_checks(
        &[&LibFinding],
        &ctx,
        &ProjectConfig::default(),
        Namespace::Idioms,
        &cache,
    )?;
    assert_eq!(outcomes[0].1.len(), 1);
    assert_eq!(outcomes[0].1[0].key, "src/lib.rs:2:0");
    Ok(())
}
