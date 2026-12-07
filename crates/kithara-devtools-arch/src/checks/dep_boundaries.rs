use std::collections::BTreeSet;

use anyhow::{Result, ensure};
use kithara_devtools_context::common::scope::packages_in_scope;
use kithara_devtools_ratchet::violation::Violation;

use super::{Check, Context, direction::transitive_deps};
use crate::config::ArchConfig;

pub(crate) mod consts {
    pub(crate) const ID: &str = "dep_boundaries";
}

pub(crate) struct DepBoundaries;

impl Check<ArchConfig> for DepBoundaries {
    fn id(&self) -> &'static str {
        consts::ID
    }

    fn run(&self, ctx: &Context<'_>) -> Result<Vec<Violation>> {
        let rules = &ctx.config.thresholds.dep_boundaries.rules;
        if rules.is_empty() {
            return Ok(Vec::new());
        }
        ensure!(
            ctx.metadata.resolve.is_some(),
            "dep_boundaries requires resolved Cargo metadata"
        );
        let mut violations = Vec::new();
        for package in packages_in_scope(ctx.metadata, ctx.scope) {
            let forbidden: BTreeSet<_> = rules
                .iter()
                .filter(|rule| rule.crates.iter().any(|name| name == package.name.as_str()))
                .flat_map(|rule| rule.forbidden.iter())
                .collect();
            if forbidden.is_empty() {
                continue;
            }
            let dependencies = transitive_deps(package.name.as_str(), ctx.metadata);
            for dependency in forbidden {
                if dependencies.contains(dependency) {
                    violations.push(Violation::deny(
                        self.id(),
                        format!("{} -> {dependency}", package.name),
                        format!("{} transitively depends on forbidden `{dependency}` through normal dependencies", package.name),
                    ));
                }
            }
        }
        Ok(violations)
    }
}

#[cfg(test)]
mod tests {
    use kithara_devtools_context::common::scope::Scope;

    use super::DepBoundaries;
    use crate::{
        checks::{Check, Context},
        config::ArchConfig,
        testing::{run_check, workspace},
    };

    #[test]
    fn empty_boundaries_are_neutral_and_configured_rules_follow_transitive_edges() {
        let (_directory, metadata) = workspace();
        let mut config = ArchConfig::default();
        assert!(run_check(&DepBoundaries, &config, &metadata, Scope::default()).is_empty());
        config.thresholds.dep_boundaries =
            toml::from_str("[[rules]]\ncrates=['client']\nforbidden=['engine','tool']\n")
                .expect("boundary rules");
        let findings = run_check(&DepBoundaries, &config, &metadata, Scope::default());
        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0].key, "client -> engine");
        let scope = Scope::new(vec!["bridge".into()], Vec::new());
        assert!(run_check(&DepBoundaries, &config, &metadata, scope).is_empty());
    }

    #[test]
    fn configured_boundaries_reject_an_unresolved_graph() {
        let (_directory, mut metadata) = workspace();
        metadata.resolve = None;
        let mut config = ArchConfig::default();
        config.thresholds.dep_boundaries =
            toml::from_str("[[rules]]\ncrates=['client']\nforbidden=['engine']\n")
                .expect("boundary rules");
        let root = metadata.workspace_root.as_std_path();
        let scope = Scope::default();
        let scan = kithara_devtools_ratchet::scan::Scan::new(root);
        let indexes = kithara_devtools_ratchet::SharedIndexes::default();
        let ctx = Context::new(&config, &metadata, root, &scope, &scan, &indexes);
        assert!(DepBoundaries.run(&ctx).is_err());
    }
}
