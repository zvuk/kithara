use anyhow::{Context as _, Result};
use kithara_devtools_ratchet::{
    exclude::non_test_line_count,
    violation::Violation,
    walker::{compile_globs, matches_any, relative_to},
};

use super::{Check, Context};

pub(crate) mod consts {
    pub(crate) const ID: &str = "file_size";
}

pub(crate) struct FileSize;

impl Check<crate::config::ArchConfig> for FileSize {
    fn caches_by_file(&self) -> bool {
        true
    }

    fn id(&self) -> &'static str {
        consts::ID
    }

    fn run(&self, ctx: &Context<'_>) -> Result<Vec<Violation>> {
        let cfg = &ctx.config.thresholds.file_size;
        let exclude = compile_globs(&cfg.exclude_globs);
        let mut violations = Vec::new();

        for path in ctx.scan.rs_files(ctx.scope)?.iter() {
            let rel = relative_to(ctx.workspace_root, path);
            if matches_any(&exclude, rel) {
                continue;
            }
            let content = ctx
                .scan
                .source(path)
                .with_context(|| format!("read {}", path.display()))?;
            let lines = non_test_line_count(&content);
            let key = rel.to_string_lossy().replace('\\', "/");
            if lines >= cfg.deny {
                violations.push(Violation::deny(
                    consts::ID,
                    key,
                    format!("{lines} lines (deny threshold {})", cfg.deny),
                ));
            } else if lines >= cfg.warn {
                violations.push(Violation::warn(
                    consts::ID,
                    key,
                    format!("{lines} lines (warn threshold {})", cfg.warn),
                ));
            }
        }
        Ok(violations)
    }
}
