//! Explicit workspace policy registration, without global discovery.

use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
};

use anyhow::{Result, bail};
#[cfg(feature = "lint")]
use kithara_devtools_ratchet::{Check, Namespace};

use crate::test::PlatformScan;

/// Resolver for source predicates belonging to the caller's test syntax.
pub trait PlatformTargetResolver {
    fn test_targets(&self) -> PlatformScan;
    fn apple_cfg_targets(&self) -> AppleCfgScan;
}

/// Resolves target roots requiring Apple cfg compilation.
pub type AppleCfgScan = fn(&[&Path]) -> Result<BTreeSet<PathBuf>>;

/// Optional project policy supplied to `run_with_plugins`.
#[derive(Default)]
pub struct PluginRegistry {
    #[cfg(feature = "lint")]
    checks: Vec<(Namespace, Box<dyn Check>)>,
    platform_targets: Option<Box<dyn PlatformTargetResolver>>,
}

impl PluginRegistry {
    /// Register a namespace-local check. Duplicate IDs fail before execution.
    #[cfg(feature = "lint")]
    pub fn add_check<C: Check + 'static>(&mut self, namespace: Namespace, check: C) {
        self.checks.push((namespace, Box::new(check)));
    }

    pub fn set_platform_targets<R: PlatformTargetResolver + 'static>(&mut self, resolver: R) {
        self.platform_targets = Some(Box::new(resolver));
    }

    #[cfg(feature = "lint")]
    pub(crate) fn checks(&self, namespace: Namespace) -> Vec<&dyn Check> {
        self.checks
            .iter()
            .filter(|(owner, _)| *owner == namespace)
            .map(|(_, check)| check.as_ref())
            .collect()
    }

    pub(crate) fn test_targets(&self) -> PlatformScan {
        self.platform_targets
            .as_ref()
            .map_or(missing_test_targets as PlatformScan, |resolver| {
                resolver.test_targets()
            })
    }

    pub(crate) fn apple_cfg_targets(&self) -> AppleCfgScan {
        self.platform_targets
            .as_ref()
            .map_or(missing_apple_targets as AppleCfgScan, |resolver| {
                resolver.apple_cfg_targets()
            })
    }
}

fn missing_test_targets(_roots: &[&Path], _platform: &str) -> Result<BTreeSet<PathBuf>> {
    bail!("platform test selection requires a registered PlatformTargetResolver")
}

fn missing_apple_targets(_roots: &[&Path]) -> Result<BTreeSet<PathBuf>> {
    bail!("Apple cfg selection requires a registered PlatformTargetResolver")
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    struct Targets;

    impl PlatformTargetResolver for Targets {
        fn test_targets(&self) -> PlatformScan {
            kithara_test_args::discovery::test_targets_for_platform
        }

        fn apple_cfg_targets(&self) -> AppleCfgScan {
            kithara_test_args::discovery::apple_cfg_targets
        }
    }

    #[test]
    fn platform_selection_requires_and_uses_explicit_registration() -> Result<()> {
        let mut registry = PluginRegistry::default();
        assert!((registry.test_targets())(&[], "android").is_err());
        assert!((registry.apple_cfg_targets())(&[]).is_err());
        let dir = tempfile::tempdir()?;
        let source = dir.path().join("tests.rs");
        fs::write(
            &source,
            "#[kithara::test(platform = android)] fn contract() {}",
        )?;
        registry.set_platform_targets(Targets);
        assert_eq!(
            (registry.test_targets())(&[&source], "android")?,
            BTreeSet::from([source.clone()])
        );
        assert!((registry.apple_cfg_targets())(&[&source])?.is_empty());
        Ok(())
    }
}
