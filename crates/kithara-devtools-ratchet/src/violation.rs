use std::borrow::Cow;

use serde::{Deserialize, Serialize};

#[derive(
    Clone, Copy, Debug, Deserialize, derive_more::Display, Eq, PartialEq, Ord, PartialOrd, Serialize,
)]
pub enum Severity {
    #[serde(alias = "warn")]
    #[display("WARN")]
    Warn,
    #[serde(alias = "deny")]
    #[display("DENY")]
    Deny,
}

#[derive(Clone, Debug, Deserialize, fieldwork::Fieldwork, Serialize)]
#[fieldwork(opt_in, with)]
pub struct Violation {
    /// Optional repair command attached after source analysis and cache lookup.
    #[serde(default, skip_serializing)]
    pub autofix: Option<String>,
    /// The check that found this. A kept verdict is read back by the check
    /// that reached it, which names itself again, so it is not stored.
    #[serde(skip)]
    pub check: &'static str,
    pub severity: Severity,
    pub key: String,
    pub message: String,
    /// Optional long-form explanation (Summary / Why / Bad / Good /
    /// Suppress block) shown in `--verbose` output and markdown reports.
    /// `None` keeps the compact one-line render.
    #[field(with, option_set_some, vis = "pub")]
    pub explanation: Option<Cow<'static, str>>,
}

impl Violation {
    #[must_use]
    pub fn deny<K, M>(check: &'static str, key: K, message: M) -> Self
    where
        K: Into<String>,
        M: Into<String>,
    {
        Severity::Deny.violation(check, key, message)
    }

    #[must_use]
    pub fn warn<K, M>(check: &'static str, key: K, message: M) -> Self
    where
        K: Into<String>,
        M: Into<String>,
    {
        Severity::Warn.violation(check, key, message)
    }
}

impl Severity {
    /// Construct a finding with an explicitly configured severity.
    #[must_use]
    pub fn violation<K, M>(self, check: &'static str, key: K, message: M) -> Violation
    where
        K: Into<String>,
        M: Into<String>,
    {
        Violation {
            autofix: None,
            check,
            severity: self,
            key: key.into(),
            message: message.into(),
            explanation: None,
        }
    }
}

/// Stable report order shared by check entrypoints.
#[must_use]
pub fn sort_by_key(mut violations: Vec<Violation>) -> Vec<Violation> {
    violations.sort_by(|a, b| a.key.cmp(&b.key));
    violations
}

#[derive(Default)]
pub struct Report {
    pub violations: Vec<Violation>,
}

impl Report {
    #[must_use]
    pub fn deny_count(&self) -> usize {
        self.violations
            .iter()
            .filter(|v| v.severity == Severity::Deny)
            .count()
    }

    pub fn extend<I>(&mut self, vs: I)
    where
        I: IntoIterator<Item = Violation>,
    {
        self.violations.extend(vs);
    }

    /// Attach repair guidance after analysis, without storing it in verdict caches.
    pub fn extend_with_autofix<I>(&mut self, vs: I, command: Option<&str>)
    where
        I: IntoIterator<Item = Violation>,
    {
        self.extend(vs.into_iter().map(|mut violation| {
            violation.autofix = command.map(str::to_owned);
            violation
        }));
    }

    #[must_use]
    pub fn warn_count(&self) -> usize {
        self.violations
            .iter()
            .filter(|v| v.severity == Severity::Warn)
            .count()
    }
}
