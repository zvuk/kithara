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
