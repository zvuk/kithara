//! Explicit checker contracts shared by built-ins and workspace plugins.

use std::{collections::BTreeSet, path::Path, sync::Arc};

use anyhow::{Context as _, Result};
use cargo_metadata::Metadata;
use kithara_devtools_context::common::scope::Scope;

use crate::{
    fix::FixOutcome, indexes::SharedIndexes, report, scan::Scan, thresholds::Thresholds,
    verdict_cache::VerdictCache, violation::Violation,
};

/// The baseline and configuration namespace of a check.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Namespace {
    Arch,
    Idioms,
    Style,
}

impl Namespace {
    /// Directory name beneath `.config`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Arch => "arch",
            Self::Idioms => "idioms",
            Self::Style => "style",
        }
    }
}

/// Whether a check retains test and tooling findings.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ScanPolicy {
    #[default]
    Default,
    WorkspaceSources,
    Unfiltered,
}

impl ScanPolicy {
    #[must_use]
    pub const fn keeps_source_findings(self) -> bool {
        !matches!(self, Self::Default)
    }

    #[must_use]
    pub fn scope(self, scope: &Scope) -> Scope {
        match self {
            Self::Default | Self::Unfiltered => scope.clone(),
            Self::WorkspaceSources => scope.clone().with_workspace_sources(),
        }
    }
}

/// Existing cross-check deduplication supplied by the architecture owner.
pub type RedundantAccessorsLookup = fn(&Metadata, &Path, &Scope) -> Result<BTreeSet<String>>;

/// Inputs to a check, sharing source snapshots and lazy workspace indexes.
pub struct CheckContext<'a, C = Thresholds> {
    pub config: &'a C,
    pub metadata: &'a Metadata,
    pub workspace_root: &'a Path,
    pub scope: &'a Scope,
    pub scan: &'a Scan,
    pub indexes: &'a SharedIndexes,
    pub redundant_accessors: Option<RedundantAccessorsLookup>,
}

impl<'a, C> CheckContext<'a, C> {
    #[must_use]
    pub fn new(
        config: &'a C,
        metadata: &'a Metadata,
        workspace_root: &'a Path,
        scope: &'a Scope,
        scan: &'a Scan,
        indexes: &'a SharedIndexes,
    ) -> Self {
        Self {
            config,
            metadata,
            workspace_root,
            scope,
            scan,
            indexes,
            redundant_accessors: None,
        }
    }

    /// # Errors
    /// Returns a declaration graph error.
    pub fn declaration_index(&self) -> Result<&crate::declaration_index::DeclarationIndex> {
        self.indexes.declarations(self)
    }

    /// Parsed syntax from the shared snapshot, absent for unreadable or invalid Rust.
    #[must_use]
    pub fn parsed_file(&self, path: &Path) -> Option<syn::File> {
        self.scan
            .source(path)
            .and_then(|source| syn::parse_file(&source).ok())
    }

    /// Source and syntax belonging to the same captured generation.
    #[must_use]
    pub fn parsed_source(&self, path: &Path) -> Option<(Arc<String>, syn::File)> {
        self.scan
            .source(path)
            .and_then(|source| syn::parse_file(&source).ok().map(|file| (source, file)))
    }

    /// # Errors
    /// Returns an error when the source cannot be read.
    pub fn source_file(&self, path: &Path) -> Result<(Arc<String>, Option<syn::File>)> {
        let source = self
            .scan
            .source(path)
            .with_context(|| format!("read {}", path.display()))?;
        let file = syn::parse_file(&source).ok();
        Ok((source, file))
    }

    /// Isolate the fix pass and rescan its writes before reporting.
    ///
    /// # Errors
    /// Stops on a failed fix or check.
    pub fn with_fixes<F, K>(&self, enabled: bool, fix: F, check: K) -> Result<()>
    where
        F: FnOnce(&CheckContext<'_, C>) -> Result<()>,
        K: FnOnce(&CheckContext<'_, C>) -> Result<()>,
    {
        if !enabled {
            return check(self);
        }
        self.with_fresh_sources(fix)?;
        self.with_fresh_sources(check)
    }

    fn with_fresh_sources(
        &self,
        visit: impl FnOnce(&CheckContext<'_, C>) -> Result<()>,
    ) -> Result<()> {
        visit(&CheckContext {
            scan: &Scan::new(self.workspace_root),
            indexes: &SharedIndexes::default(),
            ..*self
        })
    }

    /// Use the same workspace snapshot with another configuration owner.
    #[must_use]
    pub fn with_config<'b, D>(&'b self, config: &'b D) -> CheckContext<'b, D> {
        CheckContext {
            config,
            metadata: self.metadata,
            workspace_root: self.workspace_root,
            scope: self.scope,
            scan: self.scan,
            indexes: self.indexes,
            redundant_accessors: self.redundant_accessors,
        }
    }
}

/// An executable rewrite; `apply` distinguishes preview from writing.
pub type Fixer<C = Thresholds> = fn(&CheckContext<'_, C>, bool) -> Result<FixOutcome>;

/// Family defaults retained by typed built-in configurations.
pub trait CheckConfig: Sync {
    const CACHES_BY_FILE: bool = false;

    #[must_use]
    fn policy(_id: &str) -> ScanPolicy {
        ScanPolicy::Default
    }
}

impl CheckConfig for Thresholds {}

/// One explicitly registered check. Cross-file checks must keep the default
/// `caches_by_file` answer because neighbours are absent from per-file keys.
pub trait Check<C: CheckConfig = Thresholds>: Sync {
    #[must_use]
    fn autofix_hint(&self, namespace: Namespace) -> Option<String> {
        let flags: &[&str] = if namespace == Namespace::Arch {
            &["--fix", "--apply"]
        } else {
            &["--fix"]
        };
        self.is_fixable()
            .then(|| report::autofix_command(namespace.as_str(), self.id(), flags))
    }

    #[must_use]
    fn caches_by_file(&self) -> bool {
        C::CACHES_BY_FILE
    }

    /// # Errors
    /// Returns an unsupported-fix or rewrite error.
    fn fix(&self, ctx: &CheckContext<'_, C>, apply: bool) -> Result<FixOutcome> {
        self.fixer().context("check has no autofix")?(ctx, apply)
    }

    #[must_use]
    fn fixer(&self) -> Option<Fixer<C>> {
        None
    }

    #[must_use]
    fn id(&self) -> &'static str;

    #[must_use]
    fn is_fixable(&self) -> bool {
        self.fixer().is_some()
    }

    #[must_use]
    fn policy(&self) -> ScanPolicy {
        C::policy(self.id())
    }

    /// # Errors
    /// Returns a checker or input error.
    fn run(&self, ctx: &CheckContext<'_, C>) -> Result<Vec<Violation>>;

    /// Reject configuration fields unsupported by this plugin before execution.
    ///
    /// # Errors
    /// Returns a plugin schema error.
    fn validate_config(&self, thresholds: &Thresholds) -> Result<()> {
        #[derive(Default, serde::Deserialize)]
        #[serde(default, deny_unknown_fields)]
        struct Empty {}
        thresholds.parse::<Empty>(self.id()).map(|_| ())
    }
}

/// Run a check using the shared verdict algorithm.
///
/// # Errors
/// Returns a check, scan or cache publication error.
pub fn run_check<C: CheckConfig>(
    check: &dyn Check<C>,
    ctx: &CheckContext<'_, C>,
    cache: &VerdictCache,
) -> Result<Vec<Violation>> {
    if !check.caches_by_file() {
        return check.run(ctx);
    }
    let files = ctx.scan.rs_files(ctx.scope)?;
    cache.verdicts(check.id(), ctx.scan, &files, |scan| {
        check.run(&CheckContext { scan, ..*ctx })
    })
}
