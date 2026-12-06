use std::collections::{HashMap, HashSet, VecDeque};

use anyhow::Result;
use cargo_metadata::{DependencyKind, Metadata, Node, Package};
use kithara_devtools_context::common::scope::packages_in_scope;
use kithara_devtools_ratchet::violation::Violation;

use super::{Check, Context};

pub(crate) mod consts {
    pub(crate) const ID: &str = "direction";
}

pub(crate) struct Direction;

impl Check<crate::config::ArchConfig> for Direction {
    fn id(&self) -> &'static str {
        consts::ID
    }

    fn run(&self, ctx: &Context<'_>) -> Result<Vec<Violation>> {
        let cfg = &ctx.config.direction;
        if cfg.layers.is_empty() {
            return Ok(Vec::new());
        }

        let mut crate_to_layer: HashMap<&str, (u32, &str, bool)> = HashMap::new();
        for layer in &cfg.layers {
            for c in &layer.crates {
                crate_to_layer.insert(
                    c.as_str(),
                    (layer.index, layer.name.as_str(), layer.isolated),
                );
            }
        }

        let workspace_members: HashSet<&str> = packages_in_scope(ctx.metadata, ctx.scope)
            .iter()
            .map(|p| p.name.as_str())
            .collect();

        let mut violations = Vec::new();
        for member in &workspace_members {
            let Some(&(from_idx, from_name, from_isolated)) = crate_to_layer.get(member) else {
                continue;
            };
            let deps = transitive_deps(member, ctx.metadata);
            for dep in deps {
                let Some(&(to_idx, to_name, _)) = crate_to_layer.get(dep.as_str()) else {
                    continue;
                };
                if to_idx < from_idx {
                    continue;
                }
                if to_idx == from_idx && (!from_isolated || *member == dep.as_str()) {
                    continue;
                }
                let key = format!("{member} -> {dep}");
                if cfg.exemptions.contains_key(&key) {
                    continue;
                }
                let message = if to_idx == from_idx {
                    format!(
                        "crate '{member}' (isolated layer {from_idx} '{from_name}') transitively \
                         depends on peer '{dep}' in the same isolated layer"
                    )
                } else {
                    format!(
                        "crate '{member}' (layer {from_idx} '{from_name}') transitively depends on \
                         '{dep}' (layer {to_idx} '{to_name}'), which is higher in the hierarchy"
                    )
                };
                violations.push(Violation::deny(consts::ID, key, message));
            }
        }
        Ok(violations)
    }
}

/// Collect all transitive normal dependencies of a workspace member by name.
pub(crate) fn transitive_deps(pkg_name: &str, metadata: &Metadata) -> HashSet<String> {
    let Some(resolve) = &metadata.resolve else {
        return HashSet::new();
    };

    let node_map: HashMap<&str, &Node> = resolve
        .nodes
        .iter()
        .map(|n| (n.id.repr.as_str(), n))
        .collect();

    let pkg_id_map: HashMap<&str, &str> = metadata
        .packages
        .iter()
        .map(|p: &Package| (p.name.as_str(), p.id.repr.as_str()))
        .collect();

    let Some(start_id) = pkg_id_map.get(pkg_name) else {
        return HashSet::new();
    };

    let mut visited: HashSet<String> = HashSet::new();
    let mut queue: VecDeque<&str> = VecDeque::new();
    queue.push_back(start_id);

    while let Some(current_id) = queue.pop_front() {
        if let Some(node) = node_map.get(current_id) {
            for dep in &node.deps {
                let is_normal = dep
                    .dep_kinds
                    .iter()
                    .any(|dk| dk.kind == DependencyKind::Normal);
                if !is_normal {
                    continue;
                }
                let dep_id = dep.pkg.repr.as_str();
                if visited.insert(dep_id.to_string()) {
                    queue.push_back(dep_id);
                }
            }
        }
    }

    let id_to_name: HashMap<&str, &str> = metadata
        .packages
        .iter()
        .map(|p| (p.id.repr.as_str(), p.name.as_str()))
        .collect();

    visited
        .iter()
        .filter_map(|id| id_to_name.get(id.as_str()).map(ToString::to_string))
        .collect()
}

#[cfg(test)]
mod tests {
    use cargo_metadata::MetadataCommand;
    use kithara_devtools_context::common::scope::Scope;

    use super::*;
    use crate::consts;

    #[test]
    fn transitive_deps_returns_empty_for_unknown_crate() {
        let metadata = MetadataCommand::new().exec().expect("cargo metadata");
        let deps = transitive_deps("nonexistent-crate-xyz", &metadata);
        assert!(deps.is_empty());
    }

    #[test]
    fn transitive_deps_base_does_not_include_high_crates() {
        let metadata = MetadataCommand::new().exec().expect("cargo metadata");
        let high_set: HashSet<&str> = consts::HIGH_CRATES.iter().copied().collect();

        for &base in consts::BASE_CRATES {
            let deps = transitive_deps(base, &metadata);
            for dep in &deps {
                assert!(
                    !high_set.contains(dep.as_str()),
                    "base crate '{base}' transitively depends on high-level crate '{dep}'"
                );
            }
        }
    }

    #[test]
    fn transitive_deps_mid_crates_do_not_include_facade() {
        let metadata = MetadataCommand::new().exec().expect("cargo metadata");

        for &mid in consts::MID_CRATES {
            let deps = transitive_deps(mid, &metadata);
            assert!(
                !deps.contains(consts::FACADE_CRATE),
                "mid crate '{mid}' transitively depends on facade crate '{facade}'",
                facade = consts::FACADE_CRATE,
            );
        }
    }

    #[test]
    fn transitive_deps_includes_known_dependency() {
        let metadata = MetadataCommand::new().exec().expect("cargo metadata");
        let deps = transitive_deps("kithara-hls", &metadata);
        assert!(
            deps.contains("kithara-stream"),
            "kithara-hls should depend on kithara-stream"
        );
    }

    fn direction_fixture(isolated: bool, exempted: bool) -> Vec<Violation> {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path();
        for (name, extra_dep) in [
            ("alpha", ", { path = \"../beta\", package = \"beta\" }"),
            ("beta", ""),
        ] {
            let dir = root.join(name).join("src");
            std::fs::create_dir_all(&dir).expect("mkdir");
            std::fs::write(dir.join("lib.rs"), "").expect("write lib");
            let deps = if extra_dep.is_empty() {
                String::new()
            } else {
                "beta = { path = \"../beta\" }\n".to_owned()
            };
            std::fs::write(
                root.join(name).join("Cargo.toml"),
                format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2024\"\n[dependencies]\n{deps}"),
            )
            .expect("write manifest");
        }
        std::fs::write(
            root.join("Cargo.toml"),
            "[workspace]\nmembers = [\"alpha\", \"beta\"]\nresolver = \"3\"\n",
        )
        .expect("write workspace");
        let metadata = MetadataCommand::new()
            .manifest_path(root.join("Cargo.toml"))
            .exec()
            .expect("fixture metadata");
        let mut cfg = crate::config::ArchConfig::default();
        cfg.direction.layers.push(crate::config::Layer {
            name: "isolated-group".to_owned(),
            crates: vec!["alpha".to_owned(), "beta".to_owned()],
            index: 100,
            isolated,
        });
        if exempted {
            cfg.direction
                .exemptions
                .insert("alpha -> beta".to_owned(), "test exemption".to_owned());
        }
        let scope = Scope::default();
        let scan = kithara_devtools_ratchet::scan::Scan::new(root);

        let indexes = kithara_devtools_ratchet::SharedIndexes::default();

        let ctx = Context::new(&cfg, &metadata, root, &scope, &scan, &indexes);
        Direction.run(&ctx).expect("run direction check")
    }

    #[test]
    fn isolated_layer_rejects_peer_dependency() {
        let violations = direction_fixture(true, false);
        assert_eq!(violations.len(), 1);
        assert_eq!(violations[0].key, "alpha -> beta");
        assert!(violations[0].message.contains("isolated layer"));
    }

    #[test]
    fn non_isolated_layer_allows_peer_dependency() {
        let violations = direction_fixture(false, false);
        assert!(violations.is_empty());
    }

    #[test]
    fn isolated_layer_respects_exemption() {
        let violations = direction_fixture(true, true);
        assert!(violations.is_empty());
    }
}
