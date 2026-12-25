use anyhow::Result;
use kithara_devtools_ratchet::{ScanPolicy, fix::FixOutcome, violation::Violation};

use super::{
    super::{Check, Context, Fixer},
    source,
};

pub(crate) struct TestCfg;

impl TestCfg {
    fn apply_fix(ctx: &Context<'_>, apply: bool) -> Result<FixOutcome> {
        let mut outcome = FixOutcome::default();
        for path in ctx.scan.rs_files(ctx.scope)?.iter() {
            let Some(source) = ctx.scan.source(path) else {
                continue;
            };
            let findings = source::inspect(&source);
            let fixed = source::rewrite(&source, &findings);
            if fixed != *source {
                outcome
                    .changes
                    .push(format!("move test cfg gates in {}", path.display()));
                if apply {
                    ctx.scan.write(path, fixed)?;
                    outcome.writes += 1;
                }
            }
        }
        Ok(outcome)
    }
}

impl Check<crate::config::StyleConfig> for TestCfg {
    fn id(&self) -> &'static str {
        "test_cfg"
    }

    fn policy(&self) -> ScanPolicy {
        ScanPolicy::WorkspaceSources
    }

    fn fixer(&self) -> Option<Fixer> {
        Some(Self::apply_fix)
    }

    fn run(&self, ctx: &Context<'_>) -> Result<Vec<Violation>> {
        ctx.scan.check_rust_sources(ctx.scope, |rel, source, out| {
            for finding in source::inspect(source) {
                out.push(Violation::deny(
                    self.id(),
                    format!("{rel}:{}", finding.line),
                    "move bare `#[cfg(...)]` into `#[kithara::test(...)]` arguments; use `cfg(...)` for predicates and `feature = \"...\"` for a feature",
                ));
            }
            Ok(())
        })
    }
}
