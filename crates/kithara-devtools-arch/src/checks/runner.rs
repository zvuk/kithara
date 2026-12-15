use std::path::Path;

use anyhow::Result;
use kithara_devtools_ratchet::{
    suppress::Suppressions,
    violation::Violation,
    walker::{compile_globs, matches_any, relative_to},
};

use super::{
    Context,
    struct_index::{
        LiteralSite, StructInfo, WorkspaceStructIndex, build_index, full_literal_sites,
    },
};

/// Workspace-relative path using forward slashes.
pub(crate) fn relative_path(root: &Path, path: &Path) -> String {
    relative_to(root, path).to_string_lossy().replace('\\', "/")
}

/// Return no findings when a check is disabled.
pub(crate) fn gated(
    enabled: bool,
    collect: impl FnOnce() -> Result<Vec<Violation>>,
) -> Result<Vec<Violation>> {
    if !enabled {
        return Ok(Vec::new());
    }
    collect()
}

/// Stable report order shared by check entrypoints.
pub(crate) fn sort_by_key(mut violations: Vec<Violation>) -> Vec<Violation> {
    violations.sort_by(|a, b| a.key.cmp(&b.key));
    violations
}

/// Walk scoped `.rs` files with a parsed AST.
pub(crate) fn for_each_parsed_file(
    ctx: &Context<'_>,
    mut visit: impl FnMut(&Path, &str, &syn::File),
) -> Result<()> {
    for path in ctx.scan.rs_files(ctx.scope)?.iter() {
        let Some(parsed) = ctx.parsed_file(path) else {
            continue;
        };
        let rel = relative_path(ctx.workspace_root, path);
        visit(path, &rel, &parsed);
    }
    Ok(())
}

/// Walk scoped `.rs` files, parse each AST, and visit without sorting.
pub(crate) fn run_parsed_files(
    ctx: &Context<'_>,
    mut visit: impl FnMut(&Path, &str, &syn::File, &mut Vec<Violation>) -> Result<()>,
) -> Result<Vec<Violation>> {
    let mut violations = Vec::new();
    for path in ctx.scan.rs_files(ctx.scope)?.iter() {
        let Some(parsed) = ctx.parsed_file(path) else {
            continue;
        };
        let rel = relative_path(ctx.workspace_root, path);
        visit(path, &rel, &parsed, &mut violations)?;
    }
    Ok(violations)
}

/// Walk scoped `.rs` files, skip `exempt_files` globs, parse source+AST, visit, sort.
pub(crate) fn run_exempt_parsed_sources(
    ctx: &Context<'_>,
    exempt_files: &[String],
    mut visit: impl FnMut(&Path, &str, &str, &syn::File, &mut Vec<Violation>) -> Result<()>,
) -> Result<Vec<Violation>> {
    let exempt = compile_globs(exempt_files);
    let mut violations = Vec::new();
    for path in ctx.scan.rs_files(ctx.scope)?.iter() {
        let rel = relative_to(ctx.workspace_root, path);
        if matches_any(&exempt, rel) {
            continue;
        }
        let Some((src, file)) = ctx.parsed_source(path) else {
            continue;
        };
        let rel_str = rel.to_string_lossy().replace('\\', "/");
        visit(path, &rel_str, src.as_str(), &file, &mut violations)?;
    }
    Ok(sort_by_key(violations))
}

/// Build a [`WorkspaceStructIndex`], emit findings, then sort by key.
pub(crate) fn run_struct_index(
    ctx: &Context<'_>,
    exempt_files: &[String],
    emit: impl FnOnce(&WorkspaceStructIndex, &mut Vec<Violation>),
) -> Result<Vec<Violation>> {
    let exempt = compile_globs(exempt_files);
    let idx = build_index(ctx, &exempt)?;
    let mut out = Vec::new();
    emit(&idx, &mut out);
    Ok(sort_by_key(out))
}

/// Visit every non-`pub` struct that has enough full literal sites.
pub(crate) fn for_each_private_literal_struct<'a>(
    idx: &'a WorkspaceStructIndex,
    min_call_sites: usize,
    mut visit: impl FnMut(&'a StructInfo, &[&'a LiteralSite], &Suppressions),
) {
    let empty = Suppressions::default();
    for (identity, info) in &idx.structs {
        if info.is_pub {
            continue;
        }
        let Some(sites) = idx.literals.get(identity) else {
            continue;
        };
        let full = full_literal_sites(sites);
        if full.len() < min_call_sites {
            continue;
        }
        let suppressions = idx.suppressions.get(&info.rel).unwrap_or(&empty);
        visit(info, &full, suppressions);
    }
}

/// Expression shared by every site after `project`, or `None` on disagreement / miss.
pub(crate) fn unanimous_site_expr<'a>(
    sites: &[&'a LiteralSite],
    mut project: impl FnMut(&'a LiteralSite) -> Option<&'a str>,
) -> Option<&'a str> {
    let mut shared: Option<&str> = None;
    for site in sites {
        let value = project(site)?;
        match shared {
            None => shared = Some(value),
            Some(prev) if prev == value => {}
            Some(_) => return None,
        }
    }
    shared
}

#[cfg(test)]
mod tests {
    use std::fs;

    use cargo_metadata::MetadataCommand;
    use kithara_devtools_context::common::scope::Scope;
    use kithara_devtools_ratchet::{SharedIndexes, scan::Scan};

    use super::*;
    use crate::config::ArchConfig;

    fn fixture_ctx(
        dir: &tempfile::TempDir,
    ) -> (
        ArchConfig,
        cargo_metadata::Metadata,
        Scope,
        Scan,
        SharedIndexes,
    ) {
        let src_dir = dir.path().join("crates/demo/src");
        fs::create_dir_all(&src_dir).expect("mkdir");
        fs::write(
            dir.path().join("Cargo.toml"),
            "[workspace]\nmembers = [\"crates/demo\"]\nresolver = \"2\"\n",
        )
        .expect("workspace manifest");
        fs::write(
            dir.path().join("crates/demo/Cargo.toml"),
            "[package]\nname = \"demo\"\nversion = \"0.0.0\"\nedition = \"2024\"\n\n\
             [lib]\npath = \"src/a_first.rs\"\n",
        )
        .expect("package manifest");
        fs::write(src_dir.join("a_first.rs"), "fn a() {}\n").expect("write first");
        fs::write(src_dir.join("z_second.rs"), "fn z() {}\n").expect("write second");
        fs::write(src_dir.join("skip_me.rs"), "fn skip() {}\n").expect("write exempt");
        let scan = Scan::new(dir.path());
        let metadata = MetadataCommand::new()
            .manifest_path(dir.path().join("Cargo.toml"))
            .no_deps()
            .exec()
            .expect("fixture metadata");
        let config = ArchConfig::default();
        let scope = Scope::default();
        let indexes = SharedIndexes::default();
        (config, metadata, scope, scan, indexes)
    }

    #[test]
    fn gated_disabled_returns_empty() {
        let out = gated(false, || {
            Ok(vec![Violation::deny(
                "test_rule",
                "z.rs",
                "should not appear",
            )])
        })
        .expect("gated");
        assert!(out.is_empty());
    }

    #[test]
    fn gated_enabled_preserves_findings() {
        let out = gated(true, || {
            Ok(vec![Violation::deny("test_rule", "a.rs", "hit")])
        })
        .expect("gated");
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].key, "a.rs");
        assert_eq!(out[0].check, "test_rule");
    }

    #[test]
    fn sort_by_key_orders_violations() {
        let out = sort_by_key(vec![
            Violation::deny("test_rule", "z.rs", "z"),
            Violation::deny("test_rule", "a.rs", "a"),
            Violation::warn("test_rule", "m.rs", "m"),
        ]);
        let keys: Vec<&str> = out.iter().map(|v| v.key.as_str()).collect();
        assert_eq!(keys, ["a.rs", "m.rs", "z.rs"]);
    }

    #[test]
    fn run_parsed_files_visits_all_files() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (config, metadata, scope, scan, indexes) = fixture_ctx(&dir);
        let ctx = Context::new(&config, &metadata, dir.path(), &scope, &scan, &indexes);
        let out = run_parsed_files(&ctx, |_path, rel, _file, violations| {
            violations.push(Violation::warn("test_rule", rel.to_owned(), "hit"));
            Ok(())
        })
        .expect("run");
        let mut keys: Vec<&str> = out.iter().map(|v| v.key.as_str()).collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            [
                "crates/demo/src/a_first.rs",
                "crates/demo/src/skip_me.rs",
                "crates/demo/src/z_second.rs",
            ]
        );
    }

    #[test]
    fn run_exempt_parsed_sources_skips_globs() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (config, metadata, scope, scan, indexes) = fixture_ctx(&dir);
        let ctx = Context::new(&config, &metadata, dir.path(), &scope, &scan, &indexes);
        let out = run_exempt_parsed_sources(
            &ctx,
            &["**/skip_me.rs".into()],
            |_path, rel, _src, _file, violations| {
                violations.push(Violation::warn("test_rule", rel.to_owned(), "hit"));
                Ok(())
            },
        )
        .expect("run");
        let keys: Vec<&str> = out.iter().map(|v| v.key.as_str()).collect();
        assert_eq!(
            keys,
            ["crates/demo/src/a_first.rs", "crates/demo/src/z_second.rs"]
        );
    }
}
