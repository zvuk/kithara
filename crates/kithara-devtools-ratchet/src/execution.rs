//! Independent namespace execution over shared checker contracts.

use std::{
    collections::{BTreeMap, HashSet},
    path::Path,
    time::{Duration, Instant},
};

use anyhow::{Result, bail};
use kithara_devtools_context::common::{project::ProjectConfig, scope::Scope};
use rayon::prelude::*;

use crate::{
    Check, CheckConfig, CheckContext, Namespace,
    baseline::{Baseline, RatchetDiff},
    exclude::{apply_lint_excludes, cfg_test_module_globs},
    fix::FixOutcome,
    run_check,
    verdict_cache::VerdictCache,
    violation::{Report, Violation},
};

/// Validate requested IDs and retain registry order, including for repeated IDs.
///
/// # Errors
/// Returns the namespace's unknown-check diagnostic.
pub fn select_checks<'a, C: CheckConfig>(
    registry: &'a [Box<dyn Check<C> + '_>],
    requested: &[String],
    namespace: Namespace,
) -> Result<Vec<&'a dyn Check<C>>> {
    let known: HashSet<_> = registry.iter().map(|check| check.id()).collect();
    for id in requested {
        if !known.contains(id.as_str()) {
            let label = match namespace {
                Namespace::Arch => "",
                Namespace::Idioms => "idioms ",
                Namespace::Style => "style ",
            };
            bail!("unknown {label}check id: '{id}'");
        }
    }
    Ok(registry
        .iter()
        .map(Box::as_ref)
        .filter(|check| requested.is_empty() || requested.iter().any(|id| id == check.id()))
        .collect())
}

/// Run independent checks in parallel, collecting in registry order.
/// Namespace exclusion sets and finding order retain their existing policies.
/// Each check owns its AST and read-error policy.
///
/// # Errors
/// Returns the first checker, scan or cache publication error.
pub fn run_checks<C: CheckConfig>(
    selected: &[&dyn Check<C>],
    ctx: &CheckContext<'_, C>,
    project: &ProjectConfig,
    namespace: Namespace,
    cache: &VerdictCache,
) -> Result<Vec<(Duration, Vec<Violation>)>> {
    let test_modules = cfg_test_module_globs(ctx.workspace_root);
    let paths = match namespace {
        Namespace::Arch | Namespace::Idioms => project.lint_exclude.runtime_paths(),
        Namespace::Style => project.lint_exclude.paths.clone(),
    };
    selected
        .par_iter()
        .map(|check| {
            let started = Instant::now();
            let scope = check.policy().scope(ctx.scope);
            let check_ctx = CheckContext {
                scope: &scope,
                ..*ctx
            };
            let mut report = Report::default();
            report.extend(run_check(*check, &check_ctx, cache)?);
            if !check.policy().keeps_source_findings() {
                apply_lint_excludes(
                    &mut report,
                    &paths,
                    &project.lint_exclude.modules,
                    &test_modules,
                    ctx.workspace_root,
                );
            }
            if namespace != Namespace::Arch {
                report.violations.sort_by(|a, b| a.key.cmp(&b.key));
            }
            Ok((started.elapsed(), report.violations))
        })
        .collect()
}

/// Execute fixers sequentially against each check's effective scope.
/// The caller owns write admission, repeat passes and output. It sees every
/// selected check in registry order; `None` denotes a check without an autofix.
///
/// # Errors
/// Returns the first fix error, after delivering prior outcomes to the caller.
pub fn fix_checks<C: CheckConfig, F>(
    selected: &[&dyn Check<C>],
    ctx: &CheckContext<'_, C>,
    apply: bool,
    mut outcome: F,
) -> Result<()>
where
    F: FnMut(&dyn Check<C>, Option<FixOutcome>),
{
    for &check in selected {
        let result = if check.is_fixable() {
            let scope = check.policy().scope(ctx.scope);
            Some(check.fix(
                &CheckContext {
                    scope: &scope,
                    ..*ctx
                },
                apply,
            )?)
        } else {
            None
        };
        outcome(check, result);
    }
    Ok(())
}

/// Update the baseline or compare it within the invocation's scope.
/// `None` means the update was written and the command is complete.
///
/// # Errors
/// Returns baseline read, parse or write errors.
pub fn baseline<'a>(
    report: &'a Report,
    config_dir: &Path,
    scope: &Scope,
    namespace: Namespace,
    update: bool,
) -> Result<Option<RatchetDiff<'a>>> {
    if update {
        let baseline = Baseline::from_report(report);
        let path = baseline.save(config_dir)?;
        let total: usize = baseline.checks.values().map(BTreeMap::len).sum();
        let label = match namespace {
            Namespace::Arch => "",
            Namespace::Idioms => "idioms ",
            Namespace::Style => "style ",
        };
        println!(
            "wrote {label}baseline ({} entry across {} check(s)) to {}",
            total,
            baseline.checks.len(),
            path.display()
        );
        return Ok(None);
    }
    let baseline = Baseline::load(config_dir)?;
    let baseline = if scope.is_empty() {
        baseline
    } else {
        baseline.filter_keys(|key| scope.key_in_scope(key))
    };
    Ok(Some(baseline.diff(&report.violations)))
}

#[cfg(test)]
mod tests;
