use std::{collections::BTreeMap, path::Path};

use anyhow::{Context as _, Result};
pub(crate) use kithara_devtools_context::io::relative_display_path as relative_path;
pub(crate) use kithara_devtools_ratchet::{check::gated, violation::sort_by_key};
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

pub(crate) fn visit_items(items: &[syn::Item], visit: &mut impl FnMut(&syn::Item)) {
    for item in items {
        if let syn::Item::Mod(module) = item
            && let Some((_, nested)) = &module.content
        {
            visit_items(nested, visit);
        } else {
            visit(item);
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) struct CountThreshold {
    pub(crate) id: &'static str,
    pub(crate) warn: usize,
}

pub(crate) fn run_file_count_threshold(
    ctx: &Context<'_>,
    threshold: CountThreshold,
    collect: impl Fn(&[syn::Item], &mut BTreeMap<String, usize>),
    message: impl Fn(&str, usize) -> String,
) -> Result<Vec<Violation>> {
    run_parsed_files(ctx, |_, rel, file, out| {
        let mut counts = BTreeMap::new();
        collect(&file.items, &mut counts);
        for (name, count) in counts {
            if count >= threshold.warn {
                out.push(Violation::warn(
                    threshold.id,
                    format!("{rel}::{name}"),
                    message(&name, count),
                ));
            }
        }
        Ok(())
    })
}

pub(crate) struct FileMetric {
    pub(crate) id: &'static str,
    pub(crate) unit: &'static str,
    pub(crate) warn: usize,
    pub(crate) deny: usize,
}

impl FileMetric {
    pub(crate) fn finding(&self, key: String, value: usize) -> Option<Violation> {
        let (level, limit) = if value >= self.deny {
            ("deny", self.deny)
        } else if value >= self.warn {
            ("warn", self.warn)
        } else {
            return None;
        };
        let msg = format!("{value} {} ({level} threshold {limit})", self.unit);
        Some(threshold_violation(self.id, key, msg, value >= self.deny))
    }
}

pub(crate) fn threshold_violation(
    id: &'static str,
    key: String,
    message: String,
    deny: bool,
) -> Violation {
    if deny {
        Violation::deny(id, key, message)
    } else {
        Violation::warn(id, key, message)
    }
}

pub(crate) fn run_file_metric_threshold(
    ctx: &Context<'_>,
    exclude: &[String],
    exempt: impl Fn(&Path) -> bool,
    measure: impl Fn(&Path, &str, String) -> Result<Option<Violation>>,
) -> Result<Vec<Violation>> {
    let globs = compile_globs(exclude);
    let mut violations: Vec<Violation> = Vec::new();
    for path in ctx.scan.rs_files(ctx.scope)?.iter() {
        let rel = relative_to(ctx.workspace_root, path);
        if matches_any(&globs, rel) || exempt(rel) {
            continue;
        }
        let src = ctx
            .scan
            .source(path)
            .with_context(|| format!("read {}", path.display()))?;
        if let Some(hit) = measure(path, &src, relative_path(ctx.workspace_root, path))? {
            violations.push(hit);
        }
    }
    Ok(violations)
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

pub(crate) fn explicit_field<'a>(site: &'a LiteralSite, field: &str) -> Option<&'a str> {
    let value = site.field_exprs.get(field)?;
    (value != field).then_some(value.as_str())
}

pub(crate) fn constant_field(field: &str, sites: &[&LiteralSite]) -> Option<String> {
    unanimous_site_expr(sites, |site| {
        let value = explicit_field(site, field)?;
        let trimmed = value.replace(' ', "");
        (trimmed != "PhantomData"
            && !trimmed.ends_with("::default()")
            && !trimmed.ends_with("::new()"))
        .then_some(value)
    })
    .map(str::to_owned)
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
    fn inline_items_keep_declaration_order_including_tests() {
        let file = syn::parse_file("struct A; #[cfg(test)] mod m { struct B; } struct C;")
            .expect("fixture");
        let mut names: Vec<String> = Vec::new();
        visit_items(&file.items, &mut |item| {
            if let syn::Item::Struct(item) = item {
                names.push(item.ident.to_string());
            }
        });
        assert_eq!(names, ["A", "B", "C"]);
    }

    #[test]
    fn file_metric_includes_both_thresholds() {
        let metric = FileMetric {
            id: "size",
            unit: "lines",
            warn: 3,
            deny: 5,
        };
        let finding = |n| metric.finding("a.rs".into(), n);
        assert!(finding(2).is_none());
        assert_eq!(
            finding(3).expect("warn").message,
            "3 lines (warn threshold 3)"
        );
        assert_eq!(
            finding(5).expect("deny").message,
            "5 lines (deny threshold 5)"
        );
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
