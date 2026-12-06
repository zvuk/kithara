//! Strict namespace configuration validated against the active registry.

use std::{collections::BTreeSet, fs, path::Path};

use anyhow::{Context as _, Result, ensure};
use serde::de::DeserializeOwned;

use crate::{Check, CheckConfig, CheckContext, Namespace, ScanPolicy, violation::Violation};

/// Raw per-check configuration, owned once by a namespace run.
#[derive(Debug, Default)]
pub struct Thresholds {
    table: toml::Table,
}

impl Thresholds {
    /// Load and validate every top-level ID before any check executes.
    ///
    /// # Errors
    /// Returns an error for unreadable files, invalid TOML, unknown IDs or
    /// duplicate registrations. A missing file is an empty configuration.
    pub fn load<'a, I>(path: &Path, ids: I) -> Result<Self>
    where
        I: IntoIterator<Item = &'a str>,
    {
        let mut known = BTreeSet::new();
        for id in ids {
            ensure!(
                !id.is_empty()
                    && id
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_'),
                "invalid check id `{id}`"
            );
            ensure!(known.insert(id), "duplicate check id `{id}`");
        }
        let table = match fs::read_to_string(path) {
            Ok(text) => toml::from_str::<toml::Table>(&text)
                .with_context(|| format!("parse {}", path.display()))?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => toml::Table::new(),
            Err(error) => return Err(error).with_context(|| format!("read {}", path.display())),
        };
        for id in table.keys() {
            ensure!(
                known.contains(id.as_str()),
                "unknown threshold key `{id}` in {}",
                path.display()
            );
        }
        Ok(Self { table })
    }

    /// Parse one check's configuration. Check schemas should use
    /// `#[serde(default, deny_unknown_fields)]`.
    ///
    /// # Errors
    /// Returns a deserialization error, including unknown fields.
    pub fn parse<C: DeserializeOwned>(&self, id: &str) -> Result<C> {
        self.table
            .get(id)
            .cloned()
            .unwrap_or_else(|| toml::Value::Table(toml::Table::new()))
            .try_into()
            .with_context(|| format!("parse thresholds for `{id}`"))
    }

    /// Deserialize only the built-in sections into their typed family config.
    ///
    /// # Errors
    /// Returns an error for invalid built-in fields.
    pub fn built_ins<C: DeserializeOwned>(&self, ids: &[&str]) -> Result<C> {
        let table = self
            .table
            .iter()
            .filter(|(id, _)| ids.contains(&id.as_str()))
            .map(|(id, value)| (id.clone(), value.clone()))
            .collect();
        toml::Value::Table(table)
            .try_into()
            .context("parse built-in thresholds")
    }
}

/// Project a plugin onto a family's typed configuration without type erasure.
struct PluginCheck<'a> {
    check: &'a dyn Check,
    thresholds: &'a Thresholds,
}

impl<C: CheckConfig> Check<C> for PluginCheck<'_> {
    fn id(&self) -> &'static str {
        self.check.id()
    }

    fn run(&self, ctx: &CheckContext<'_, C>) -> Result<Vec<Violation>> {
        self.check.run(&ctx.with_config(self.thresholds))
    }

    fn caches_by_file(&self) -> bool {
        self.check.caches_by_file()
    }

    fn policy(&self) -> ScanPolicy {
        self.check.policy()
    }

    fn autofix_hint(&self, namespace: Namespace) -> Option<String> {
        self.check.autofix_hint(namespace)
    }

    fn is_fixable(&self) -> bool {
        self.check.is_fixable()
    }

    fn fix(&self, ctx: &CheckContext<'_, C>, apply: bool) -> Result<crate::fix::FixOutcome> {
        self.check.fix(&ctx.with_config(self.thresholds), apply)
    }
}

/// Add plugins to the same registry used for filtering, fixes and baselines.
///
/// # Errors
/// Returns a plugin schema validation error before any check is run.
pub fn register_plugins<'a, C: CheckConfig + 'a>(
    registry: &mut Vec<Box<dyn Check<C> + 'a>>,
    thresholds: &'a Thresholds,
    plugins: &[&'a dyn Check],
) -> Result<()> {
    for &check in plugins {
        check.validate_config(thresholds)?;
        registry.push(Box::new(PluginCheck { check, thresholds }));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, Default, serde::Deserialize, PartialEq)]
    #[serde(default, deny_unknown_fields)]
    struct Limit {
        warn: usize,
    }

    #[test]
    fn registered_plugin_sections_are_strict_and_default_partial_fields() {
        let dir = tempfile::tempdir().expect("config");
        let path = dir.path().join("thresholds.toml");
        std::fs::write(&path, "[builtin]\nwarn = 4\n[plugin]\nwarn = 7\n").expect("write");
        let config = Thresholds::load(&path, ["builtin", "plugin"]).expect("registered IDs");
        assert_eq!(
            config.parse::<Limit>("plugin").expect("plugin schema"),
            Limit { warn: 7 }
        );
        assert_eq!(
            config.parse::<Limit>("absent").expect("defaults"),
            Limit::default()
        );
        assert!(
            Thresholds::load(&path, ["builtin"])
                .unwrap_err()
                .to_string()
                .contains("plugin")
        );
        assert!(Thresholds::load(&path, ["plugin", "plugin"]).is_err());
        assert!(Thresholds::load(&path, ["../escape"]).is_err());
        std::fs::write(&path, "[plugin]\nwarning = 7\n").expect("typo");
        let config = Thresholds::load(&path, ["plugin"]).expect("registered ID");
        assert!(config.parse::<Limit>("plugin").is_err());
    }
}
