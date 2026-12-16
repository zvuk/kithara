use std::{fs, path::Path};

use anyhow::Result;
use kithara_devtools_ratchet::{
    fix::FixOutcome,
    suppress::Suppressions,
    violation::Violation,
    walker::{compile_globs, matches_any, relative_to},
};
use syn::{ExprForLoop, ExprPath, Pat, PatIdent, spanned::Spanned, visit, visit::Visit};

use super::Context;
use crate::config::DerivableSeverity;

/// Shared file-walking runner for derivable checks that scan a captured AST.
pub(super) struct DerivableRule {
    pub(super) id: &'static str,
    pub(super) enabled: bool,
    pub(super) severity: DerivableSeverity,
}

impl DerivableRule {
    /// Walk scoped `.rs` files from the held scan generation and sort by `key`.
    ///
    /// A read failure from that generation is returned. A file that does not
    /// parse contributes no findings.
    pub(super) fn run(
        &self,
        ctx: &Context<'_>,
        check_file: impl Fn(&syn::File) -> Vec<(String, usize)>,
        format_message: impl Fn(&str) -> String,
    ) -> Result<Vec<Violation>> {
        if !self.enabled {
            return Ok(Vec::new());
        }
        let mut out = Vec::new();
        for path in ctx.scan.rs_files(ctx.scope)?.iter() {
            let (_source, parsed) = ctx.source_file(path)?;
            let Some(file) = parsed else {
                continue;
            };
            let relative = relative_to(ctx.workspace_root, path).to_string_lossy();
            for (name, line) in check_file(&file) {
                let key = format!("{relative}:{line}:0");
                let message = format_message(&name);
                out.push(violation_with_severity(
                    self.id,
                    self.severity,
                    key,
                    message,
                ));
            }
        }
        out.sort_by(|a, b| a.key.cmp(&b.key));
        Ok(out)
    }
}

/// Implement `Check<IdiomsConfig>` for a check that runs [`DerivableRule`].
macro_rules! define_derivable_check {
    ($check:ident, $id:ident, $scan:expr, $message:expr) => {
        impl $crate::checks::Check<$crate::config::IdiomsConfig> for $check {
            fn id(&self) -> &'static str {
                stringify!($id)
            }

            fn run(
                &self,
                ctx: &$crate::checks::Context<'_>,
            ) -> anyhow::Result<Vec<kithara_devtools_ratchet::violation::Violation>> {
                let config = &ctx.config.thresholds.$id;
                $crate::checks::runner::DerivableRule {
                    id: stringify!($id),
                    enabled: config.enabled,
                    severity: config.severity,
                }
                .run(ctx, $scan, $message)
            }
        }
    };
}

pub(super) use define_derivable_check;

/// Where suppression comments are read from for an exempt-file walk.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum SuppressSource {
    /// `fs::read_to_string(path)` -- missing/unreadable files are skipped.
    DiskOptional,
    /// `fs::read_to_string(path)?` -- IO errors abort the check.
    DiskRequired,
    /// Prefer the scan capture (`ctx.scan.source`); skip if absent.
    Scan,
}

/// Options for [`run_exempt_suppress`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct ExemptSuppressOpts {
    /// Match `exempt_files` against the `\`-normalized relative path.
    pub(super) normalize_match: bool,
    /// Sort findings by `key` before returning.
    pub(super) sort: bool,
    pub(super) suppress: SuppressSource,
}

/// Walk scoped `.rs` files, skip `exempt_files` globs, parse, visit, and sort.
pub(super) fn run_exempt_rs_files(
    ctx: &Context<'_>,
    exempt_files: &[String],
    mut visit: impl FnMut(&Path, &str, &syn::File, &mut Vec<Violation>) -> Result<()>,
) -> Result<Vec<Violation>> {
    let exempt = compile_globs(exempt_files);
    let mut violations = Vec::new();
    for path in ctx.scan.rs_files(ctx.scope)?.iter() {
        let rel = relative_to(ctx.workspace_root, path)
            .to_string_lossy()
            .replace('\\', "/");
        if matches_any(&exempt, Path::new(&rel)) {
            continue;
        }
        let Ok(file) = ctx.scan.parse_file(path) else {
            continue;
        };
        visit(path, &rel, &file, &mut violations)?;
    }
    violations.sort_by(|a, b| a.key.cmp(&b.key));
    Ok(violations)
}

/// Walk scoped `.rs` files with suppressions, honoring source and match policy.
pub(super) fn run_exempt_suppress(
    ctx: &Context<'_>,
    exempt_files: &[String],
    opts: ExemptSuppressOpts,
    mut visit: impl FnMut(&str, &syn::File, &Suppressions, &mut Vec<Violation>) -> Result<()>,
) -> Result<Vec<Violation>> {
    let exempt = compile_globs(exempt_files);
    let mut violations = Vec::new();
    for path in ctx.scan.rs_files(ctx.scope)?.iter() {
        let rel_path = relative_to(ctx.workspace_root, path);
        let rel = rel_path.to_string_lossy().replace('\\', "/");
        let match_path = if opts.normalize_match {
            Path::new(rel.as_str())
        } else {
            rel_path
        };
        if matches_any(&exempt, match_path) {
            continue;
        }
        match opts.suppress {
            SuppressSource::DiskOptional | SuppressSource::DiskRequired => {
                let Ok(file) = ctx.scan.parse_file(path) else {
                    continue;
                };
                let source = match opts.suppress {
                    SuppressSource::DiskOptional => {
                        let Ok(source) = fs::read_to_string(path) else {
                            continue;
                        };
                        source
                    }
                    SuppressSource::DiskRequired => fs::read_to_string(path)?,
                    SuppressSource::Scan => unreachable!(),
                };
                let suppress = Suppressions::parse(&source);
                visit(&rel, &file, &suppress, &mut violations)?;
            }
            SuppressSource::Scan => {
                let Some(source) = ctx.scan.source(path) else {
                    continue;
                };
                let Ok(file) = syn::parse_file(&source) else {
                    continue;
                };
                let suppress = Suppressions::parse(&source);
                visit(&rel, &file, &suppress, &mut violations)?;
            }
        }
    }
    if opts.sort {
        violations.sort_by(|a, b| a.key.cmp(&b.key));
    }
    Ok(violations)
}

/// Walk scoped `.rs` files from the scan capture (normalized relative paths).
pub(super) fn walk_scanned_rs(
    ctx: &Context<'_>,
    mut visit: impl FnMut(&Path, &str, &str, &syn::File) -> Result<()>,
) -> Result<()> {
    for path in ctx.scan.rs_files(ctx.scope)?.iter() {
        let Some(src) = ctx.scan.source(path) else {
            continue;
        };
        let Ok(file) = syn::parse_file(&src) else {
            continue;
        };
        let rel = relative_to(ctx.workspace_root, path)
            .to_string_lossy()
            .replace('\\', "/");
        visit(path, &src, &rel, &file)?;
    }
    Ok(())
}

/// Default suppress walk for loop-shaped checks that read suppression comments from disk.
pub(super) const LOOP_DISK_SUPPRESS_OPTS: ExemptSuppressOpts = ExemptSuppressOpts {
    normalize_match: false,
    sort: true,
    suppress: SuppressSource::DiskRequired,
};

/// File-specific suppression and reporting state.
pub(super) struct SuppressedFile<'a> {
    pub(super) rel: &'a str,
    pub(super) sup: &'a Suppressions,
    pub(super) out: &'a mut Vec<Violation>,
}

pub(super) fn run_suppressed_files(
    ctx: &Context<'_>,
    exempt_files: &[String],
    mut analyze: impl FnMut(SuppressedFile<'_>, &syn::File),
) -> Result<Vec<Violation>> {
    run_exempt_suppress(
        ctx,
        exempt_files,
        LOOP_DISK_SUPPRESS_OPTS,
        |rel, file, sup, out| {
            analyze(SuppressedFile { rel, sup, out }, file);
            Ok(())
        },
    )
}

pub(super) fn visit_for_loops(file: &syn::File, visit_loop: impl FnMut(&ExprForLoop)) {
    struct Loops<F>(F);

    impl<'ast, F: FnMut(&ExprForLoop)> Visit<'ast> for Loops<F> {
        fn visit_expr_for_loop(&mut self, expr: &'ast ExprForLoop) {
            (self.0)(expr);
            visit::visit_expr_for_loop(self, expr);
        }
    }

    Loops(visit_loop).visit_file(file);
}

pub(super) fn run_accumulator_loops(
    ctx: &Context<'_>,
    exempt_files: &[String],
    id: &'static str,
    classify: impl Fn(&ExprForLoop) -> Option<String>,
) -> Result<Vec<Violation>> {
    run_exempt_rs_files(ctx, exempt_files, |_, rel, file, out| {
        visit_for_loops(file, |expr| {
            if let Some(message) = classify(expr) {
                let pos = expr.for_token.span().start();
                let key = format!("{rel}:{}:{}", pos.line, pos.column);
                out.push(Violation::warn(id, key, message));
            }
        });
        Ok(())
    })
}

/// Collect violations from scanned sources and sort by `key`.
pub(super) fn walk_sorted_violations(
    ctx: &Context<'_>,
    mut visit: impl FnMut(&str, &str, &syn::File, &mut Vec<Violation>) -> Result<()>,
) -> Result<Vec<Violation>> {
    let mut violations = Vec::new();
    walk_scanned_rs(ctx, |_path, src, rel, file| {
        visit(src, rel, file, &mut violations)
    })?;
    violations.sort_by(|a, b| a.key.cmp(&b.key));
    Ok(violations)
}

/// Apply per-file rewrite edits gathered from the scan capture.
pub(super) fn walk_rewrite_outcome(
    ctx: &Context<'_>,
    mut visit: impl FnMut(&Path, &str, &str, &syn::File, &mut FixOutcome) -> Result<()>,
) -> Result<FixOutcome> {
    let mut outcome = FixOutcome::default();
    walk_scanned_rs(ctx, |path, src, rel, file| {
        visit(path, src, rel, file, &mut outcome)
    })?;
    Ok(outcome)
}

/// Build a deny/warn violation from a derivable severity.
pub(super) fn violation_with_severity(
    id: &'static str,
    severity: DerivableSeverity,
    key: String,
    message: String,
) -> Violation {
    match severity {
        DerivableSeverity::Deny => Violation::deny(id, key, message),
        DerivableSeverity::Warn => Violation::warn(id, key, message),
    }
}

pub(super) fn pat_ident_string(pat: &Pat, plain_only: bool) -> Option<String> {
    let Pat::Ident(PatIdent { ident, subpat, .. }) = pat else {
        return None;
    };
    if plain_only && subpat.is_some() {
        return None;
    }
    Some(ident.to_string())
}

pub(super) fn path_ends_with(path: &syn::Path, name: &str) -> bool {
    path.segments
        .last()
        .is_some_and(|segment| segment.ident == name && segment.arguments.is_none())
}

pub(super) fn single_ident_path(path: &ExprPath) -> Option<String> {
    if path.qself.is_some() || path.path.segments.len() != 1 {
        return None;
    }
    Some(path.path.segments[0].ident.to_string())
}

/// Run an AST detector on a string fixture. Unparseable fixtures yield no findings.
#[cfg(test)]
pub(super) fn parsed_findings(
    source: &str,
    scan: impl FnOnce(&syn::File) -> Vec<(String, usize)>,
) -> Vec<(String, usize)> {
    let Ok(file) = syn::parse_file(source) else {
        return Vec::new();
    };
    scan(&file)
}

#[cfg(test)]
pub(super) fn suppress_fixture_count(
    src: &str,
    analyze: impl FnOnce(SuppressedFile<'_>, &syn::File),
) -> usize {
    let suppress = Suppressions::parse(src);
    let file: syn::File = syn::parse_str(src).expect("valid Rust source");
    let mut out: Vec<Violation> = Vec::new();
    let source = SuppressedFile {
        rel: "fixture.rs",
        sup: &suppress,
        out: &mut out,
    };
    analyze(source, &file);
    out.len()
}

#[cfg(test)]
mod tests {
    use cargo_metadata::MetadataCommand;
    use kithara_devtools_context::common::scope::Scope;
    use kithara_devtools_ratchet::scan::Scan;

    use super::*;
    use crate::config::IdiomsConfig;

    fn flagged_source(file: &syn::File) -> Vec<(String, usize)> {
        let flagged = file
            .items
            .iter()
            .any(|item| matches!(item, syn::Item::Const(constant) if constant.ident == "FLAG"));
        if flagged {
            vec![("Item".into(), 1)]
        } else {
            Vec::new()
        }
    }

    #[test]
    fn for_loops_are_visited_once_in_source_order() {
        let file = syn::parse_file("fn f() { for x in xs {\n for y in ys {} } }").expect("fixture");
        let mut lines: Vec<usize> = Vec::new();
        visit_for_loops(&file, |expr| lines.push(expr.for_token.span.start().line));
        assert_eq!(lines, [1, 2]);
    }

    fn fixture_ctx(
        dir: &tempfile::TempDir,
    ) -> (
        IdiomsConfig,
        cargo_metadata::Metadata,
        Scope,
        Scan,
        kithara_devtools_ratchet::SharedIndexes,
    ) {
        let src_dir = dir.path().join("crates/demo/src");
        fs::create_dir_all(&src_dir).expect("mkdir");
        fs::write(src_dir.join("a_first.rs"), "const FLAG: u8 = 1;\n").expect("write first");
        fs::write(src_dir.join("z_second.rs"), "const FLAG: u8 = 1;\n").expect("write second");
        let scan = Scan::new(dir.path());
        let metadata = MetadataCommand::new()
            .no_deps()
            .exec()
            .expect("workspace metadata");
        let config = IdiomsConfig::default();
        let scope = Scope::default();
        let indexes = kithara_devtools_ratchet::SharedIndexes::default();
        (config, metadata, scope, scan, indexes)
    }

    fn suppress_fixture(
        dir: &tempfile::TempDir,
    ) -> (
        IdiomsConfig,
        cargo_metadata::Metadata,
        Scope,
        Scan,
        kithara_devtools_ratchet::SharedIndexes,
    ) {
        let src_dir = dir.path().join("crates/demo/src");
        fs::create_dir_all(&src_dir).expect("mkdir");
        fs::write(
            src_dir.join("a_flag.rs"),
            "fn f() {\n    // xtask-lint-ignore: test_rule\n    let _ = 1;\n}\n",
        )
        .expect("write suppressed");
        fs::write(
            src_dir.join("z_hit.rs"),
            "fn f() {\n    let _ = 0;\n    let _ = 1;\n}\n",
        )
        .expect("write hit");
        let scan = Scan::new(dir.path());
        let metadata = MetadataCommand::new()
            .no_deps()
            .exec()
            .expect("workspace metadata");
        let config = IdiomsConfig::default();
        let scope = Scope::default();
        let indexes = kithara_devtools_ratchet::SharedIndexes::default();
        (config, metadata, scope, scan, indexes)
    }

    #[test]
    fn disabled_returns_empty() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (config, metadata, scope, scan, indexes) = fixture_ctx(&dir);
        let ctx = Context {
            config: &config,
            metadata: &metadata,
            workspace_root: dir.path(),
            scope: &scope,
            scan: &scan,
            indexes: &indexes,
            redundant_accessors: None,
        };
        let rule = DerivableRule {
            id: "test_rule",
            enabled: false,
            severity: DerivableSeverity::Warn,
        };
        let out = rule
            .run(&ctx, flagged_source, |name| format!("hit {name}"))
            .expect("run");
        assert!(out.is_empty());
    }

    #[test]
    fn enabled_emits_sorted_keys() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (config, metadata, scope, scan, indexes) = fixture_ctx(&dir);
        let ctx = Context {
            config: &config,
            metadata: &metadata,
            workspace_root: dir.path(),
            scope: &scope,
            scan: &scan,
            indexes: &indexes,
            redundant_accessors: None,
        };
        let rule = DerivableRule {
            id: "test_rule",
            enabled: true,
            severity: DerivableSeverity::Deny,
        };
        let out = rule
            .run(&ctx, flagged_source, |name| format!("hit {name}"))
            .expect("run");
        let keys: Vec<&str> = out.iter().map(|v| v.key.as_str()).collect();
        assert_eq!(
            keys,
            vec![
                "crates/demo/src/a_first.rs:1:0",
                "crates/demo/src/z_second.rs:1:0",
            ]
        );
        assert_eq!(out[0].message, "hit Item");
        assert_eq!(out[0].check, "test_rule");
    }

    #[test]
    fn derivable_rule_analyzes_scan_for_file_held_source_not_disk_replacement() {
        let dir = tempfile::tempdir().expect("tempdir");
        let src_dir = dir.path().join("crates/demo/src");
        fs::create_dir_all(&src_dir).expect("mkdir");
        let path = src_dir.join("held.rs");
        let old = "const FLAG: u8 = 1;\n";
        let new = "const CLEAN: u8 = 1;\n";
        fs::write(&path, old).expect("write captured source");

        let parent = Scan::new(dir.path());
        let view = parent.for_file(&path);
        assert_eq!(
            view.source(&path).expect("held generation").as_str(),
            old,
            "precondition: for_file captured the old bytes"
        );
        fs::write(&path, new).expect("overwrite physical file");
        assert_eq!(
            fs::read_to_string(&path).expect("disk after overwrite"),
            new,
            "precondition: disk now holds the replacement"
        );

        let metadata = MetadataCommand::new()
            .no_deps()
            .exec()
            .expect("workspace metadata");
        let config = IdiomsConfig::default();
        let scope = Scope::default();
        let indexes = kithara_devtools_ratchet::SharedIndexes::default();
        let ctx = Context {
            config: &config,
            metadata: &metadata,
            workspace_root: dir.path(),
            scope: &scope,
            scan: &view,
            indexes: &indexes,
            redundant_accessors: None,
        };
        let (held, _) = ctx.source_file(&path).expect("source_file");
        assert_eq!(
            held.as_str(),
            old,
            "Context still exposes the held generation"
        );

        let rule = DerivableRule {
            id: "test_rule",
            enabled: true,
            severity: DerivableSeverity::Warn,
        };
        let out = rule
            .run(&ctx, flagged_source, |name| format!("hit {name}"))
            .expect("run");
        let keys: Vec<&str> = out.iter().map(|v| v.key.as_str()).collect();
        assert_eq!(keys, vec!["crates/demo/src/held.rs:1:0"]);
        assert_eq!(out[0].message, "hit Item");
        assert_eq!(out[0].check, "test_rule");
    }

    #[test]
    fn derivable_rule_read_failure_stays_an_error_without_disk_fallback() {
        let dir = tempfile::tempdir().expect("tempdir");
        let src_dir = dir.path().join("crates/demo/src");
        fs::create_dir_all(&src_dir).expect("mkdir");
        let path = src_dir.join("missing.rs");
        let parent = Scan::new(dir.path());
        let view = parent.for_file(&path);
        fs::write(&path, "const FLAG: u8 = 1;\n").expect("write after capture");

        let metadata = MetadataCommand::new()
            .no_deps()
            .exec()
            .expect("workspace metadata");
        let config = IdiomsConfig::default();
        let scope = Scope::default();
        let indexes = kithara_devtools_ratchet::SharedIndexes::default();
        let ctx = Context {
            config: &config,
            metadata: &metadata,
            workspace_root: dir.path(),
            scope: &scope,
            scan: &view,
            indexes: &indexes,
            redundant_accessors: None,
        };
        let rule = DerivableRule {
            id: "test_rule",
            enabled: true,
            severity: DerivableSeverity::Warn,
        };
        let err = rule
            .run(&ctx, flagged_source, |name| format!("hit {name}"))
            .expect_err("unreadable generation");
        assert_eq!(err.to_string(), format!("read {}", path.display()));
    }

    #[test]
    fn derivable_rule_malformed_source_yields_no_findings() {
        let dir = tempfile::tempdir().expect("tempdir");
        let src_dir = dir.path().join("crates/demo/src");
        fs::create_dir_all(&src_dir).expect("mkdir");
        fs::write(src_dir.join("bad.rs"), "const FLAG: u8 = 1;\n impl {").expect("write malformed");
        fs::write(src_dir.join("flag.rs"), "const FLAG: u8 = 1;\n").expect("write flag");
        let scan = Scan::new(dir.path());
        let metadata = MetadataCommand::new()
            .no_deps()
            .exec()
            .expect("workspace metadata");
        let config = IdiomsConfig::default();
        let scope = Scope::default();
        let indexes = kithara_devtools_ratchet::SharedIndexes::default();
        let ctx = Context {
            config: &config,
            metadata: &metadata,
            workspace_root: dir.path(),
            scope: &scope,
            scan: &scan,
            indexes: &indexes,
            redundant_accessors: None,
        };
        let rule = DerivableRule {
            id: "test_rule",
            enabled: true,
            severity: DerivableSeverity::Warn,
        };
        let out = rule
            .run(&ctx, flagged_source, |name| format!("hit {name}"))
            .expect("run");
        let keys: Vec<&str> = out.iter().map(|v| v.key.as_str()).collect();
        assert_eq!(keys, vec!["crates/demo/src/flag.rs:1:0"]);
        assert_eq!(out[0].message, "hit Item");
        assert_eq!(out[0].check, "test_rule");
    }

    #[test]
    fn run_exempt_suppress_honors_disk_comments_and_sort() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (config, metadata, scope, scan, indexes) = suppress_fixture(&dir);
        let ctx = Context {
            config: &config,
            metadata: &metadata,
            workspace_root: dir.path(),
            scope: &scope,
            scan: &scan,
            indexes: &indexes,
            redundant_accessors: None,
        };
        let out = run_exempt_suppress(
            &ctx,
            &[],
            ExemptSuppressOpts {
                normalize_match: false,
                sort: true,
                suppress: SuppressSource::DiskRequired,
            },
            |rel, _file, suppress, violations| {
                let line = 3;
                if !suppress.is_suppressed(line, "test_rule") {
                    violations.push(Violation::warn(
                        "test_rule",
                        format!("{rel}:{line}:hit"),
                        "hit",
                    ));
                }
                Ok(())
            },
        )
        .expect("run");
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].key, "crates/demo/src/z_hit.rs:3:hit");
    }

    #[test]
    fn violation_with_severity_maps_deny_and_warn() {
        use kithara_devtools_ratchet::violation::Severity;

        let deny =
            violation_with_severity("test_rule", DerivableSeverity::Deny, "k".into(), "m".into());
        let warn =
            violation_with_severity("test_rule", DerivableSeverity::Warn, "k".into(), "m".into());
        assert_eq!(deny.severity, Severity::Deny);
        assert_eq!(warn.severity, Severity::Warn);
    }

    #[test]
    fn dependency_rewrite_only_writes_changed_sources_once() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (config, metadata, scope, scan, indexes) = fixture_ctx(&dir);
        let ctx = Context::new(&config, &metadata, dir.path(), &scope, &scan, &indexes);
        let rewrite = || {
            super::super::derivable_support::apply_dep_rewrite(
                &ctx,
                "delegate",
                |src, rel, _, _| {
                    Ok((rel.ends_with("a_first.rs") && src.contains("FLAG"))
                        .then(|| src.replace("FLAG", "FIRST")))
                },
            )
            .expect("rewrite")
        };
        assert_eq!(rewrite().writes, 1);
        assert_eq!(rewrite().writes, 0);
    }

    #[test]
    fn walk_scanned_rs_visits_captured_files() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (config, metadata, scope, scan, indexes) = fixture_ctx(&dir);
        let ctx = Context {
            config: &config,
            metadata: &metadata,
            workspace_root: dir.path(),
            scope: &scope,
            scan: &scan,
            indexes: &indexes,
            redundant_accessors: None,
        };
        let mut rels = Vec::new();
        walk_scanned_rs(&ctx, |_path, src, rel, _file| {
            assert!(src.contains("FLAG"));
            rels.push(rel.to_owned());
            Ok(())
        })
        .expect("walk");
        rels.sort();
        assert_eq!(
            rels,
            vec![
                "crates/demo/src/a_first.rs".to_owned(),
                "crates/demo/src/z_second.rs".to_owned(),
            ]
        );
    }
}
