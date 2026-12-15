use std::{fs, path::Path};

use anyhow::Result;
use kithara_devtools_ratchet::{
    violation::Violation,
    walker::{compile_globs, matches_any, relative_to},
};

use super::Context;
use crate::config::DerivableSeverity;

/// Shared file-walking runner for derivable checks that scan source text.
pub(super) struct DerivableRule {
    pub(super) id: &'static str,
    pub(super) enabled: bool,
    pub(super) severity: DerivableSeverity,
}

impl DerivableRule {
    /// Walk scoped `.rs` files, emit keyed violations, and sort by `key`.
    pub(super) fn run(
        &self,
        ctx: &Context<'_>,
        check_source: impl Fn(&str) -> Vec<(String, usize)>,
        format_message: impl Fn(&str) -> String,
    ) -> Result<Vec<Violation>> {
        if !self.enabled {
            return Ok(Vec::new());
        }
        let mut out = Vec::new();
        for path in ctx.scan.rs_files(ctx.scope)?.iter() {
            let source = fs::read_to_string(path)?;
            let relative = relative_to(ctx.workspace_root, path).to_string_lossy();
            for (name, line) in check_source(&source) {
                let key = format!("{relative}:{line}:0");
                let message = format_message(&name);
                out.push(match self.severity {
                    DerivableSeverity::Deny => Violation::deny(self.id, key, message),
                    DerivableSeverity::Warn => Violation::warn(self.id, key, message),
                });
            }
        }
        out.sort_by(|a, b| a.key.cmp(&b.key));
        Ok(out)
    }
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

#[cfg(test)]
mod tests {
    use cargo_metadata::MetadataCommand;
    use kithara_devtools_context::common::scope::Scope;
    use kithara_devtools_ratchet::scan::Scan;

    use super::*;
    use crate::config::IdiomsConfig;

    fn flagged_source(source: &str) -> Vec<(String, usize)> {
        if source.contains("FLAG") {
            vec![("Item".into(), 1)]
        } else {
            Vec::new()
        }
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
        fs::write(src_dir.join("a_first.rs"), "FLAG\n").expect("write first");
        fs::write(src_dir.join("z_second.rs"), "FLAG\n").expect("write second");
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
}
