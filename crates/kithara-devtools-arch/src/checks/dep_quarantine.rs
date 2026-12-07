use std::collections::BTreeSet;

use anyhow::Result;
use cargo_metadata::DependencyKind;
use kithara_devtools_context::common::scope::packages_in_scope;
use kithara_devtools_ratchet::violation::Violation;

use super::{Check, Context};
use crate::config::{ArchConfig, DepQuarantineThreshold};

pub(crate) mod consts {
    pub(crate) const ID: &str = "dep_quarantine";
}

pub(crate) struct DepQuarantine;

impl Check<ArchConfig> for DepQuarantine {
    fn id(&self) -> &'static str {
        consts::ID
    }

    fn run(&self, ctx: &Context<'_>) -> Result<Vec<Violation>> {
        Ok(violations(
            ctx,
            &ctx.config.thresholds.dep_quarantine,
            self.id(),
        ))
    }
}

pub(super) fn violations(
    ctx: &Context<'_>,
    cfg: &DepQuarantineThreshold,
    id: &'static str,
) -> Vec<Violation> {
    if cfg.quarantined.is_empty() {
        return Vec::new();
    }
    let mut violations = Vec::new();
    for package in packages_in_scope(ctx.metadata, ctx.scope) {
        let name = package.name.as_str();
        if cfg
            .allowed_crates
            .iter()
            .chain(&cfg.exempt_crates)
            .any(|allowed| allowed == name)
        {
            continue;
        }
        let dependencies: BTreeSet<_> = package
            .dependencies
            .iter()
            .filter(|dependency| {
                dependency.kind == DependencyKind::Normal
                    && cfg.quarantined.contains(&dependency.name)
            })
            .map(|dependency| dependency.name.as_str())
            .collect();
        for dependency in dependencies {
            violations.push(Violation::deny(
                id,
                format!("{name}::{dependency}"),
                format!(
                    "{name} declares a direct production dependency on quarantined `{dependency}`"
                ),
            ));
        }
    }
    violations
}

#[cfg(test)]
mod tests {
    use kithara_devtools_context::common::scope::Scope;

    use super::DepQuarantine;
    use crate::{
        config::ArchConfig,
        testing::{run_check, workspace},
    };

    #[test]
    fn empty_quarantine_is_neutral_and_configured_rules_use_real_package_names() {
        let (_directory, metadata) = workspace();
        let mut config = ArchConfig::default();
        assert!(run_check(&DepQuarantine, &config, &metadata, Scope::default()).is_empty());
        config.thresholds.dep_quarantine.quarantined = vec!["bridge".into(), "tool".into()];
        let findings = run_check(&DepQuarantine, &config, &metadata, Scope::default());
        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0].key, "client::bridge");
        config.thresholds.dep_quarantine.allowed_crates = vec!["client".into()];
        assert!(run_check(&DepQuarantine, &config, &metadata, Scope::default()).is_empty());
        config.thresholds.dep_quarantine.allowed_crates.clear();
        config.thresholds.dep_quarantine.exempt_crates = vec!["client".into()];
        assert!(run_check(&DepQuarantine, &config, &metadata, Scope::default()).is_empty());
    }

    #[test]
    fn target_and_disabled_optional_dependencies_are_still_declarations() {
        let (directory, _) = workspace();
        let manifest = directory.path().join("client/Cargo.toml");
        let source = std::fs::read_to_string(&manifest)
            .expect("client manifest")
            .replace("default=['dep:renamed']", "default=[]");
        std::fs::write(
            &manifest,
            format!("{source}\n[target.'cfg(any())'.dependencies]\nengine={{path='../engine'}}\n"),
        )
        .expect("target dependency");
        let metadata = cargo_metadata::MetadataCommand::new()
            .current_dir(directory.path())
            .manifest_path(directory.path().join("Cargo.toml"))
            .no_deps()
            .exec()
            .expect("metadata");
        let mut config = ArchConfig::default();
        config.thresholds.dep_quarantine.quarantined = vec!["bridge".into(), "engine".into()];
        let scope = Scope::new(vec!["client".into()], Vec::new());
        let keys: Vec<_> = run_check(&DepQuarantine, &config, &metadata, scope)
            .into_iter()
            .map(|finding| finding.key)
            .collect();
        assert_eq!(keys, ["client::bridge", "client::engine"]);
    }
}
