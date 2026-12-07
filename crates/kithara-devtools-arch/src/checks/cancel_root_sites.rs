use anyhow::Result;
use kithara_devtools_ratchet::violation::Violation;

use super::{Check, Context, forbidden_sites::configured_pattern_sites};

pub(crate) mod consts {
    pub(crate) const ID: &str = "cancel_root_sites";

    pub(super) const EXPLANATION: &str = "\
Summary: minting a fresh cancel root — `CancelToken::root()` (owning master) or
`CancelToken::never()` (never-cancelled sentinel) — outside the allowlisted
sites roots a new cancel tree that no parent shutdown pulse reaches.

Why: every production cancel token should be either (a) a master root owned at a
consumer-crate top (`App` / FFI player) or vended by `CancelScope`, or (b) a
child derived via `.child()` from such a master. A root minted at subsystem
level is an orphan: dropping the player leaves its orphan-rooted tasks running,
and a child of an orphan never observes the real master cancel on the
produce-core.

Fix: derive a child from the cancel handed in via your config
(`CancelScope::new(config.cancel).token().child()`), or take a `CancelToken`
parameter from your caller. Genuine owner / bridge / sentinel sites are
sanctioned per-file in the `cancel_root_sites` allowlist (see
`.config/arch/thresholds.toml`); add a file there only with a clear owner
reason.

See `crates/kithara-play/README.md` \"Cancel Hierarchy\" and `AGENTS.md`.";
}

pub(crate) struct CancelRootSites;

impl Check<crate::config::ArchConfig> for CancelRootSites {
    fn id(&self) -> &'static str {
        consts::ID
    }

    fn run(&self, ctx: &Context<'_>) -> Result<Vec<Violation>> {
        let cfg = &ctx.config.thresholds.cancel_root_sites;
        configured_pattern_sites(ctx, &cfg.patterns, &cfg.allowed_files, &cfg.exempt_crates).map(
            |sites| {
                sites
                    .into_iter()
                    .map(|site| {
                        Violation::deny(
                            consts::ID,
                            site.location,
                            format!(
                                "orphan `{}()` cancel-root minting in production code",
                                site.pattern
                            ),
                        )
                        .with_explanation(consts::EXPLANATION.into())
                    })
                    .collect()
            },
        )
    }
}

#[cfg(test)]
mod tests {
    use std::{fs, path::PathBuf};

    use anyhow::Result;
    use cargo_metadata::MetadataCommand;
    use kithara_devtools_context::common::scope::Scope;
    use tempfile::tempdir;

    use crate::{
        checks::{
            Check, Context,
            cancel_root_sites::CancelRootSites,
            forbidden_sites::{is_test_or_bench_path, scan_source},
            smoothing_primitive_sites::SmoothingPrimitiveSites,
        },
        config::ArchConfig,
    };

    #[test]
    fn configured_ownership_uses_actual_cargo_names_in_root_and_custom_members() -> Result<()> {
        let workspace = tempdir()?;
        for directory in ["src", "packages/renamed-directory/src"] {
            fs::create_dir_all(workspace.path().join(directory))?;
            fs::write(
                workspace.path().join(directory).join("lib.rs"),
                "fn build() { Shutdown::forever(); MySmoother::new(); }\n",
            )?;
        }
        fs::write(
            workspace.path().join("Cargo.toml"),
            "[package]\nname='app-main'\nversion='0.1.0'\nedition='2024'\n[workspace]\nmembers=['packages/renamed-directory']\n",
        )?;
        fs::write(
            workspace
                .path()
                .join("packages/renamed-directory/Cargo.toml"),
            "[package]\nname='domain-model'\nversion='0.1.0'\nedition='2024'\n",
        )?;
        let metadata = MetadataCommand::new()
            .manifest_path(workspace.path().join("Cargo.toml"))
            .no_deps()
            .exec()?;
        let scope = Scope::new(
            Vec::new(),
            vec![
                PathBuf::from("src"),
                PathBuf::from("packages/renamed-directory/src"),
            ],
        );
        let mut config = ArchConfig::default();
        config.thresholds.cancel_root_sites.patterns = vec!["Shutdown::forever".into()];
        config.thresholds.smoothing_primitive_sites.patterns = vec!["MySmoother::new".into()];
        for exempt in ["app-main", "domain-model"] {
            config.thresholds.cancel_root_sites.exempt_crates = vec![exempt.into()];
            config.thresholds.smoothing_primitive_sites.exempt_crates = vec![exempt.into()];
            let scan = kithara_devtools_ratchet::scan::Scan::new(workspace.path());

            let indexes = kithara_devtools_ratchet::SharedIndexes::default();

            let context = Context::new(
                &config,
                &metadata,
                workspace.path(),
                &scope,
                &scan,
                &indexes,
            );
            let expected = if exempt == "app-main" {
                "packages/renamed-directory/src/lib.rs"
            } else {
                "src/lib.rs"
            };
            for findings in [
                CancelRootSites.run(&context)?,
                SmoothingPrimitiveSites.run(&context)?,
            ] {
                assert_eq!(findings.len(), 1);
                assert!(findings[0].key.starts_with(expected));
            }
        }
        Ok(())
    }

    fn patterns() -> Vec<String> {
        ["CancelToken::root", "CancelToken::never"]
            .map(String::from)
            .to_vec()
    }

    #[test]
    fn flags_root_and_never_in_production() {
        let src = "fn build() {\n    let a = CancelToken::root();\n    let b = CancelToken::never();\n}\n";
        let hits = scan_source(src, &patterns());
        assert_eq!(
            hits,
            vec![
                (2, "CancelToken::root".to_owned()),
                (3, "CancelToken::never".to_owned())
            ]
        );
    }

    #[test]
    fn ignores_child_and_other_methods() {
        let src = "fn run(parent: CancelToken) {\n    let _ = parent.child();\n    let _ = parent.is_cancelled();\n}\n";
        let hits = scan_source(src, &patterns());
        assert!(hits.is_empty(), "got: {hits:?}");
    }

    #[test]
    fn skips_cfg_test_modules() {
        let src = "fn prod() {\n    let _ = parent.child();\n}\n\n#[cfg(test)]\nmod tests {\n    fn t() {\n        let _ = CancelToken::root();\n    }\n}\n";
        let hits = scan_source(src, &patterns());
        assert!(hits.is_empty(), "got: {hits:?}");
    }

    #[test]
    fn ignores_matches_in_comments() {
        let src =
            "fn f() {\n    // CancelToken::root() in a comment is not a mint\n    let _ = 1;\n}\n";
        let hits = scan_source(src, &patterns());
        assert!(hits.is_empty(), "got: {hits:?}");
    }

    #[test]
    fn test_and_bench_paths_are_excluded() {
        assert!(is_test_or_bench_path(
            "crates/kithara-platform/benches/cancel.rs"
        ));
        assert!(is_test_or_bench_path("crates/kithara-hls/src/tests/foo.rs"));
        assert!(!is_test_or_bench_path("crates/kithara-app/src/main.rs"));
    }

    /// A project that names a different root-minting call gets that call
    /// flagged, and stops getting the default one flagged.
    #[test]
    fn a_configured_pattern_replaces_the_default() {
        let hits = scan_source(
            "fn f() { Shutdown::forever(); CancelToken::root(); }\n",
            &["Shutdown::forever".to_owned()],
        );

        assert_eq!(hits, vec![(1, "Shutdown::forever".to_owned())]);
    }

    #[test]
    fn flags_cfg_not_test_and_any_test_in_production() {
        let src = concat!(
            "#[cfg(not(test))]\n",
            "fn prod_only() { let _ = CancelToken::root(); }\n",
            "#[cfg(any(test, feature = \"x\"))]\n",
            "fn feature_or_test() { let _ = CancelToken::never(); }\n",
            "#[cfg(all(test, unix))]\n",
            "fn test_only() { let _ = CancelToken::root(); }\n",
        );
        let hits = scan_source(src, &patterns());
        assert_eq!(
            hits,
            vec![
                (2, "CancelToken::root".to_owned()),
                (4, "CancelToken::never".to_owned()),
            ]
        );
    }
}
