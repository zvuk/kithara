use anyhow::Result;
use kithara_devtools_ratchet::{exclude::non_test_line_count, violation::Violation};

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
        let metric = super::runner::FileMetric {
            id: consts::ID,
            unit: "lines",
            warn: cfg.warn,
            deny: cfg.deny,
        };
        super::runner::run_file_metric_threshold(
            ctx,
            &cfg.exclude_globs,
            |_| false,
            |_, content, key| Ok(metric.finding(key, non_test_line_count(content))),
        )
    }
}
