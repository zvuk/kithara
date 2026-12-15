//! Shared CLI validation, cache opening, and baseline/report finishing for
//! ratchet namespaces.

use std::{
    collections::{BTreeMap, HashSet},
    fs,
    path::Path,
};

use anyhow::{Context as _, Result, bail};
use kithara_devtools_context::common::scope::Scope;

use crate::{
    Namespace, baseline::Baseline, report, verdict_cache::VerdictCache, violation::Report,
};

/// Output flags shared by `arch`, `idioms`, and `style` commands.
#[derive(Clone, Copy, Debug)]
pub struct OutputOptions<'a> {
    /// Write a markdown report to this path when set.
    pub report: Option<&'a Path>,
    /// Emit JSON to stdout instead of human output.
    pub json: bool,
    /// Rewrite `baseline.toml` from current observations.
    pub update_baseline: bool,
}

impl<'a> OutputOptions<'a> {
    /// Build output options from CLI flag values.
    #[must_use]
    pub const fn new(report: Option<&'a Path>, json: bool, update_baseline: bool) -> Self {
        Self {
            report,
            json,
            update_baseline,
        }
    }

    /// Persist a baseline update, or print/diff the ratchet report and fail on
    /// regressions.
    ///
    /// # Errors
    ///
    /// Returns an error when baseline I/O, report writing, or the ratchet gate
    /// fails.
    pub fn finish(&self, run: &RatchetOutput<'_>, findings: &Report) -> Result<()> {
        if self.update_baseline {
            let new_baseline = Baseline::from_report(findings);
            let path = new_baseline.save(run.config_dir)?;
            let total: usize = new_baseline.checks.values().map(BTreeMap::len).sum();
            println!(
                "{} ({} entry across {} check(s)) to {}",
                run.baseline_label(),
                total,
                new_baseline.checks.len(),
                path.display(),
            );
            return Ok(());
        }

        let baseline = Baseline::load(run.config_dir)?;
        let baseline = if run.scope.is_empty() {
            baseline
        } else {
            baseline.filter_keys(|key| run.scope.key_in_scope(key))
        };
        let diff = baseline.diff(&findings.violations);

        if let Some(path) = self.report {
            let path = run.workspace_root.join(path);
            let md = report::render_markdown(findings, run.ran, &diff);
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent)
                    .with_context(|| format!("create report dir: {}", parent.display()))?;
            }
            fs::write(&path, md).with_context(|| format!("write report: {}", path.display()))?;
            eprintln!("wrote markdown report to {}", path.display());
        } else if self.json {
            print!("{}", report::render_json(findings, run.ran, &diff));
        } else {
            report::print_report(findings, run.ran, &diff, run.report_namespace());
        }

        if diff.has_failures() {
            report::print_ratchet_failures(&diff);
            bail!(
                "{}: {} regression(s), {} new violation(s)",
                run.failure_label(),
                diff.regressions.len(),
                diff.new_violations.len(),
            );
        }
        Ok(())
    }

    /// Reject incompatible output flag combinations.
    ///
    /// # Errors
    ///
    /// Returns an error when `--update-baseline` is combined with `--report` or
    /// `--json`, or when `--json` and `--report` are both set.
    pub fn validate(&self) -> Result<()> {
        if self.update_baseline && (self.report.is_some() || self.json) {
            bail!("--update-baseline cannot be combined with --report or --json");
        }
        if self.json && self.report.is_some() {
            bail!("--json and --report are mutually exclusive");
        }
        Ok(())
    }
}

/// Per-run paths and check ids used when finishing a ratchet command.
#[derive(Clone, Copy, Debug)]
pub struct RatchetOutput<'a> {
    /// Namespace whose baseline and report labels apply.
    pub namespace: Namespace,
    /// Workspace root used for report paths and the verdict-cache salt.
    pub workspace_root: &'a Path,
    /// Directory holding `baseline.toml` and thresholds.
    pub config_dir: &'a Path,
    /// Active scan scope for baseline key filtering.
    pub scope: &'a Scope,
    /// Check ids that ran, in registry order.
    pub ran: &'a [&'static str],
}

impl<'a> RatchetOutput<'a> {
    /// Build a [`RatchetOutput`] for `namespace`.
    ///
    /// Set [`RatchetOutput::ran`] with struct update syntax after the selected
    /// checks are known.
    #[must_use]
    pub const fn new(
        namespace: Namespace,
        workspace_root: &'a Path,
        config_dir: &'a Path,
        scope: &'a Scope,
    ) -> Self {
        Self {
            namespace,
            workspace_root,
            config_dir,
            scope,
            ran: &[],
        }
    }

    /// Leading phrase for the `--update-baseline` success line.
    #[must_use]
    pub const fn baseline_label(&self) -> &'static str {
        match self.namespace {
            Namespace::Arch => "wrote baseline",
            Namespace::Idioms => "wrote idioms baseline",
            Namespace::Style => "wrote style baseline",
        }
    }

    /// Leading phrase for the ratchet failure `bail!`.
    #[must_use]
    pub const fn failure_label(&self) -> &'static str {
        match self.namespace {
            Namespace::Arch => "architectural ratchet failed",
            Namespace::Idioms => "idioms ratchet failed",
            Namespace::Style => "style ratchet failed",
        }
    }

    /// Open this namespace's [`VerdictCache`] under Cargo's `target_dir`.
    ///
    /// # Errors
    ///
    /// Returns an error when the running executable cannot be located or the
    /// cache salt cannot be built.
    pub fn open_cache(&self, target_dir: &Path, config_key: &str) -> Result<VerdictCache> {
        VerdictCache::open(
            target_dir,
            self.namespace.as_str(),
            &std::env::current_exe().context("locate the running linter")?,
            self.workspace_root,
            config_key,
        )
    }

    /// Namespace label passed to [`report::print_report`], if any.
    #[must_use]
    pub const fn report_namespace(&self) -> Option<&'static str> {
        match self.namespace {
            Namespace::Arch => None,
            Namespace::Idioms => Some("idioms"),
            Namespace::Style => Some("style"),
        }
    }
}

/// Resolve a `--check` filter against `known_ids`.
///
/// `unknown_label` is the noun in the error, such as `"check id"`,
/// `"idioms check id"`, or `"style check id"`.
///
/// # Errors
///
/// Returns an error when a requested id is not in `known_ids`.
pub fn resolve_check_filter<'a>(
    known_ids: &HashSet<&str>,
    requested: &'a [String],
    unknown_label: &str,
) -> Result<Option<HashSet<&'a str>>> {
    if requested.is_empty() {
        return Ok(None);
    }
    for id in requested {
        if !known_ids.contains(id.as_str()) {
            bail!("unknown {unknown_label}: '{id}'");
        }
    }
    Ok(Some(requested.iter().map(String::as_str).collect()))
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;

    #[test]
    fn validate_rejects_update_baseline_with_report() {
        let opts = OutputOptions::new(Some(Path::new("out.md")), false, true);
        let err = opts.validate().unwrap_err().to_string();
        assert!(err.contains("--update-baseline cannot be combined with --report or --json"));
    }

    #[test]
    fn validate_rejects_update_baseline_with_json() {
        let opts = OutputOptions::new(None, true, true);
        let err = opts.validate().unwrap_err().to_string();
        assert!(err.contains("--update-baseline cannot be combined with --report or --json"));
    }

    #[test]
    fn validate_rejects_json_with_report() {
        let opts = OutputOptions::new(Some(Path::new("out.md")), true, false);
        let err = opts.validate().unwrap_err().to_string();
        assert!(err.contains("--json and --report are mutually exclusive"));
    }

    #[test]
    fn validate_accepts_compatible_flags() {
        OutputOptions::new(None, false, false).validate().unwrap();
        OutputOptions::new(Some(Path::new("out.md")), false, false)
            .validate()
            .unwrap();
        OutputOptions::new(None, true, false).validate().unwrap();
        OutputOptions::new(None, false, true).validate().unwrap();
    }

    #[test]
    fn resolve_check_filter_returns_none_when_empty() {
        let known = HashSet::from(["direction"]);
        let filter = resolve_check_filter(&known, &[], "check id").unwrap();
        assert!(filter.is_none());
    }

    #[test]
    fn resolve_check_filter_returns_requested_ids() {
        let known = HashSet::from(["direction", "layers"]);
        let requested = vec!["direction".into()];
        let filter = resolve_check_filter(&known, &requested, "check id")
            .unwrap()
            .unwrap();
        assert_eq!(filter, HashSet::from(["direction"]));
    }

    #[test]
    fn resolve_check_filter_rejects_unknown_with_label() {
        let known = HashSet::from(["direction"]);
        let requested = vec!["missing".into()];
        let err = resolve_check_filter(&known, &requested, "idioms check id")
            .unwrap_err()
            .to_string();
        assert_eq!(err, "unknown idioms check id: 'missing'");
    }
}
