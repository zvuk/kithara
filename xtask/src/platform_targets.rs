use kithara_devtools::{
    PlatformTargetResolver, PluginRegistry, plugin::AppleCfgScan, test::PlatformScan,
};
use kithara_test_args::discovery::{apple_cfg_targets, test_targets_for_platform};

struct KitharaTargets;

impl PlatformTargetResolver for KitharaTargets {
    fn test_targets(&self) -> PlatformScan {
        test_targets_for_platform
    }

    fn apple_cfg_targets(&self) -> AppleCfgScan {
        apple_cfg_targets
    }
}

pub(crate) fn registry() -> PluginRegistry {
    let mut registry = PluginRegistry::default();
    registry.set_platform_targets(KitharaTargets);
    registry
}

#[cfg(test)]
mod tests {
    use std::{collections::BTreeSet, fs};

    use super::*;

    #[test]
    fn project_resolver_keeps_platform_syntax_with_its_owner() -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let source = directory.path().join("tests.rs");
        fs::write(
            &source,
            "#[kithara::test(platform = android)] fn contract() {}",
        )?;
        let resolver = KitharaTargets;
        assert_eq!(
            (resolver.test_targets())(&[&source], "android")?,
            BTreeSet::from([source.clone()])
        );
        assert!((resolver.apple_cfg_targets())(&[&source])?.is_empty());
        Ok(())
    }
}
