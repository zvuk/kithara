#![cfg(feature = "commands")]
//! Workspace topology contracts for the split devtools crate graph.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque},
    error::Error,
    fs,
    path::PathBuf,
};

use cargo_metadata::{
    CargoOpt, DepKindInfo, DependencyKind, Metadata, MetadataCommand, Node, Package, TargetKind,
};
use serde::Deserialize;

#[derive(Deserialize)]
struct DirectionFile {
    layer: Vec<DirectionLayer>,
    #[serde(default)]
    exemptions: BTreeMap<String, String>,
}

#[derive(Deserialize)]
struct DirectionLayer {
    index: u32,
    name: String,
    #[serde(default)]
    isolated: bool,
    crates: Vec<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "kebab-case")]
struct HakariFile {
    traversal_excludes: HakariExcludes,
}

#[derive(Deserialize)]
#[serde(rename_all = "kebab-case")]
struct HakariExcludes {
    workspace_members: Vec<String>,
}

fn workspace_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

#[derive(Clone, Copy)]
enum DepScope {
    NormalOnly,
    RootAllThenNormalAndBuild,
}

fn load_metadata() -> Metadata {
    MetadataCommand::new()
        .manifest_path(workspace_root().join("Cargo.toml"))
        .other_options(["--offline".to_owned()])
        .exec()
        .expect("load workspace cargo metadata")
}

fn load_metadata_with(all_features: bool) -> Result<Metadata, cargo_metadata::Error> {
    let mut cmd = MetadataCommand::new();
    cmd.manifest_path(workspace_root().join("Cargo.toml"))
        .other_options(["--offline".to_owned()]);
    if all_features {
        cmd.features(CargoOpt::AllFeatures);
    }
    cmd.exec()
}

const MINIMAL_FORBIDDEN: [&str; 2] = ["syn", "kithara-devtools-arch"];

fn minimal_metadata(extra_dev_dependencies: &[&str]) -> Metadata {
    isolated_metadata("kithara-devtools", extra_dev_dependencies)
}

fn isolated_metadata(package: &str, extra_dev_dependencies: &[&str]) -> Metadata {
    let root = workspace_root().canonicalize().expect("workspace root");
    let facade = root.join("crates").join(package);
    let mut manifest: toml::Value =
        toml::from_str(&fs::read_to_string(facade.join("Cargo.toml")).expect("facade manifest"))
            .expect("valid facade manifest");
    let workspace_manifest: toml::Value =
        toml::from_str(&fs::read_to_string(root.join("Cargo.toml")).expect("workspace manifest"))
            .expect("valid workspace manifest");
    let mut workspace = workspace_manifest["workspace"].clone();
    let table = workspace.as_table_mut().expect("workspace table");
    table.insert("members".into(), toml::Value::Array(Vec::new()));
    table.remove("default-members");
    for (_, dependency) in table["dependencies"]
        .as_table_mut()
        .expect("workspace dependencies")
        .iter_mut()
    {
        if let Some(dependency) = dependency.as_table_mut()
            && let Some(path) = dependency.get("path").and_then(toml::Value::as_str)
        {
            let path = root
                .join(path)
                .to_str()
                .expect("UTF-8 workspace path")
                .to_owned();
            dependency.insert("path".into(), toml::Value::String(path));
        }
    }
    manifest
        .as_table_mut()
        .expect("facade table")
        .insert("workspace".into(), workspace);
    manifest.as_table_mut().expect("facade table").insert(
        "lib".into(),
        toml::Value::try_from(BTreeMap::from([(
            "path",
            facade
                .join("src/lib.rs")
                .to_str()
                .expect("UTF-8 library path")
                .to_owned(),
        )]))
        .expect("library target"),
    );
    let dev_dependencies = manifest["dev-dependencies"]
        .as_table_mut()
        .expect("facade dev dependencies");
    for &name in extra_dev_dependencies {
        dev_dependencies.insert(
            name.into(),
            toml::Value::try_from(BTreeMap::from([("workspace", true)]))
                .expect("workspace dependency"),
        );
    }
    let directory = tempfile::tempdir().expect("isolated facade workspace");
    fs::write(
        directory.path().join("Cargo.toml"),
        toml::to_string(&manifest).expect("fixture manifest"),
    )
    .expect("write fixture manifest");
    fs::copy(root.join("Cargo.lock"), directory.path().join("Cargo.lock"))
        .expect("seed pinned dependencies");
    MetadataCommand::new()
        .current_dir(directory.path())
        .manifest_path(directory.path().join("Cargo.toml"))
        .features(CargoOpt::NoDefaultFeatures)
        .other_options(["--offline".to_owned()])
        .exec()
        .expect("resolve minimal facade graph from the pinned lockfile")
}

fn load_direction() -> DirectionFile {
    let raw = fs::read_to_string(workspace_root().join(".config/arch/direction.toml"))
        .expect("read direction config");
    toml::from_str(&raw).expect("parse direction config")
}

fn load_hakari() -> HakariFile {
    let raw = fs::read_to_string(workspace_root().join(".config/hakari.toml"))
        .expect("read hakari config");
    toml::from_str(&raw).expect("parse hakari config")
}

fn is_proc_macro_only(pkg: &Package) -> bool {
    pkg.targets
        .iter()
        .any(|target| target.kind.contains(&TargetKind::ProcMacro))
        && !pkg.targets.iter().any(|target| {
            target.kind.iter().any(|kind| {
                matches!(
                    kind,
                    TargetKind::Lib
                        | TargetKind::RLib
                        | TargetKind::DyLib
                        | TargetKind::CDyLib
                        | TargetKind::StaticLib
                )
            })
        })
}

fn dep_kind_followed(kind: DependencyKind, scope: DepScope, at_root: bool) -> bool {
    match scope {
        DepScope::NormalOnly => matches!(kind, DependencyKind::Normal | DependencyKind::Unknown),
        DepScope::RootAllThenNormalAndBuild => {
            at_root
                || matches!(
                    kind,
                    DependencyKind::Normal | DependencyKind::Build | DependencyKind::Unknown
                )
        }
    }
}

fn is_edge_followed(dep_kinds: &[DepKindInfo], scope: DepScope, at_root: bool) -> bool {
    dep_kinds.is_empty()
        || dep_kinds
            .iter()
            .any(|dk| dep_kind_followed(dk.kind, scope, at_root))
}

fn transitive_deps(
    pkg_name: &str,
    metadata: &Metadata,
    scope: DepScope,
    skip_proc_macros: bool,
) -> Result<HashSet<String>, String> {
    let resolve = metadata
        .resolve
        .as_ref()
        .ok_or_else(|| "missing resolved dependency graph in cargo metadata".to_owned())?;
    let node_map: HashMap<&str, &Node> = resolve
        .nodes
        .iter()
        .map(|node| (node.id.repr.as_str(), node))
        .collect();
    let pkg_map: HashMap<&str, &Package> = metadata
        .packages
        .iter()
        .map(|pkg| (pkg.id.repr.as_str(), pkg))
        .collect();
    let start = metadata
        .packages
        .iter()
        .find(|pkg| pkg.name.as_str() == pkg_name)
        .ok_or_else(|| format!("workspace package `{pkg_name}` not found in cargo metadata"))?;
    let start_id = start.id.repr.as_str();

    let mut visited = HashSet::new();
    let mut queue = VecDeque::new();
    queue.push_back(start_id);

    while let Some(current_id) = queue.pop_front() {
        let Some(node) = node_map.get(current_id) else {
            continue;
        };
        let at_root = current_id == start_id;
        for dep in &node.deps {
            if !is_edge_followed(&dep.dep_kinds, scope, at_root) {
                continue;
            }
            let dep_id = dep.pkg.repr.as_str();
            if skip_proc_macros
                && let Some(pkg) = pkg_map.get(dep_id)
                && is_proc_macro_only(pkg)
            {
                continue;
            }
            if visited.insert(dep_id.to_owned()) {
                queue.push_back(dep_id);
            }
        }
    }

    Ok(visited
        .iter()
        .filter_map(|id| pkg_map.get(id.as_str()).map(|pkg| pkg.name.to_string()))
        .collect())
}

fn normal_transitive_deps(
    pkg_name: &str,
    metadata: &Metadata,
    skip_proc_macros: bool,
) -> HashSet<String> {
    match transitive_deps(pkg_name, metadata, DepScope::NormalOnly, skip_proc_macros) {
        Ok(deps) => deps,
        Err(err) => panic!("{err}"),
    }
}

#[test]
fn devtools_and_xtask_crates_are_layered_without_isolated_peer_or_upward_edges() {
    let metadata = load_metadata();
    let direction = load_direction();

    let mut crate_to_layer: HashMap<&str, (u32, &str, bool)> = HashMap::new();
    for layer in &direction.layer {
        for name in &layer.crates {
            crate_to_layer.insert(
                name.as_str(),
                (layer.index, layer.name.as_str(), layer.isolated),
            );
        }
    }

    let devtools_members: Vec<&str> = metadata
        .workspace_packages()
        .into_iter()
        .map(|pkg| pkg.name.as_str())
        .filter(|name| name.starts_with("kithara-devtools") || *name == "xtask")
        .collect();

    for name in &devtools_members {
        assert!(
            crate_to_layer.contains_key(name),
            "devtools crate `{name}` missing from .config/arch/direction.toml"
        );
    }

    for &member in &devtools_members {
        let (from_idx, from_name, from_isolated) = crate_to_layer[member];
        let deps = normal_transitive_deps(member, &metadata, false);
        for dep in deps {
            let Some(&(to_idx, to_name, _)) = crate_to_layer.get(dep.as_str()) else {
                continue;
            };
            assert!(
                to_idx <= from_idx,
                "devtools crate `{member}` (layer {from_idx} `{from_name}`) depends upward on \
                 `{dep}` (layer {to_idx} `{to_name}`)"
            );
            if to_idx == from_idx && from_isolated && member != dep {
                panic!(
                    "devtools crate `{member}` in isolated layer {from_idx} `{from_name}` \
                     transitively depends on peer `{dep}`"
                );
            }
        }
        let edge_prefix = format!("{member} -> ");
        assert!(
            !direction
                .exemptions
                .keys()
                .any(|key| key.starts_with(&edge_prefix)),
            "devtools crate `{member}` must not carry direction exemptions"
        );
    }
}

#[test]
fn non_ast_devtools_crates_do_not_depend_on_syn_proc_macro2_or_quote() {
    let metadata = load_metadata();
    let forbidden = BTreeSet::from(["syn", "proc-macro2", "quote"]);
    let non_ast_crates = [
        "kithara-devtools-lease",
        "kithara-devtools-context",
        "kithara-devtools-trace-format",
        "kithara-devtools-test",
        "kithara-devtools-stress",
        "kithara-devtools-perf",
    ];

    for crate_name in non_ast_crates {
        let deps = normal_transitive_deps(crate_name, &metadata, true);
        let hits: Vec<_> = deps
            .iter()
            .filter(|dep| forbidden.contains(dep.as_str()))
            .cloned()
            .collect();
        assert!(
            hits.is_empty(),
            "non-AST crate `{crate_name}` has non-proc-macro dependencies on {hits:?}"
        );
    }
}

#[test]
fn isolated_lease_has_no_syntax_dependencies_including_proc_macros() {
    let metadata = isolated_metadata("kithara-devtools-lease", &[]);
    let dependencies = transitive_deps(
        "kithara-devtools-lease",
        &metadata,
        DepScope::RootAllThenNormalAndBuild,
        false,
    )
    .expect("complete lease dependency graph");
    for forbidden in ["syn", "quote", "proc-macro2"] {
        assert!(
            !dependencies.contains(forbidden),
            "lease depends on {forbidden}"
        );
    }
}

#[test]
fn lease_stays_below_workspace_context_and_runtime_dependencies() {
    let metadata = load_metadata();
    let dependencies = normal_transitive_deps("kithara-devtools-lease", &metadata, true);
    for dependency in dependencies {
        assert!(
            !dependency.starts_with("kithara-")
                && !["cargo_metadata", "toml", "reqwest", "tokio"].contains(&dependency.as_str()),
            "lease has a heavy dependency: {dependency}"
        );
    }
}

#[test]
fn all_devtools_crates_are_excluded_from_hakari_traversal() {
    let metadata = load_metadata();
    let hakari = load_hakari();
    let excluded: HashSet<&str> = hakari
        .traversal_excludes
        .workspace_members
        .iter()
        .map(String::as_str)
        .collect();

    for pkg in metadata.workspace_packages() {
        let name = pkg.name.as_str();
        if name.starts_with("kithara-devtools") {
            assert!(
                excluded.contains(name),
                "host tooling crate `{name}` missing from .config/hakari.toml traversal-excludes"
            );
        }
    }
}

#[test]
fn devtools_crates_do_not_depend_on_kithara_runtime_or_test_utils() -> Result<(), Box<dyn Error>> {
    let metadata = load_metadata_with(true)?;
    let forbidden = BTreeSet::from([
        "kithara-config",
        "kithara-platform",
        "kithara-derive",
        "kithara-test-utils",
    ]);

    for pkg in metadata.workspace_packages() {
        let name = pkg.name.as_str();
        if !name.starts_with("kithara-devtools") {
            continue;
        }
        let mut transitive_hits: Vec<_> =
            transitive_deps(name, &metadata, DepScope::RootAllThenNormalAndBuild, false)?
                .into_iter()
                .filter(|dep| forbidden.contains(dep.as_str()))
                .collect();
        transitive_hits.sort();
        assert!(
            transitive_hits.is_empty(),
            "devtools crate `{name}` transitively depends on forbidden runtime/test crates: {transitive_hits:?}"
        );

        let mut direct_hits: Vec<_> = pkg
            .dependencies
            .iter()
            .map(|dep| dep.name.as_str())
            .filter(|dep| forbidden.contains(dep))
            .collect();
        direct_hits.sort_unstable();
        direct_hits.dedup();
        assert!(
            direct_hits.is_empty(),
            "devtools crate `{name}` directly depends on forbidden runtime/test crates: {direct_hits:?}"
        );
    }

    Ok(())
}

#[test]
fn root_all_scope_follows_dev_and_build_root_edges_and_skips_transitive_dev_edges() {
    assert!(dep_kind_followed(
        DependencyKind::Normal,
        DepScope::RootAllThenNormalAndBuild,
        true
    ));
    assert!(dep_kind_followed(
        DependencyKind::Development,
        DepScope::RootAllThenNormalAndBuild,
        true
    ));
    assert!(dep_kind_followed(
        DependencyKind::Build,
        DepScope::RootAllThenNormalAndBuild,
        true
    ));
    assert!(dep_kind_followed(
        DependencyKind::Unknown,
        DepScope::RootAllThenNormalAndBuild,
        true
    ));

    assert!(dep_kind_followed(
        DependencyKind::Normal,
        DepScope::RootAllThenNormalAndBuild,
        false
    ));
    assert!(!dep_kind_followed(
        DependencyKind::Development,
        DepScope::RootAllThenNormalAndBuild,
        false
    ));
    assert!(dep_kind_followed(
        DependencyKind::Build,
        DepScope::RootAllThenNormalAndBuild,
        false
    ));
    assert!(dep_kind_followed(
        DependencyKind::Unknown,
        DepScope::RootAllThenNormalAndBuild,
        false
    ));

    assert!(dep_kind_followed(
        DependencyKind::Normal,
        DepScope::NormalOnly,
        true
    ));
    assert!(!dep_kind_followed(
        DependencyKind::Development,
        DepScope::NormalOnly,
        true
    ));
    assert!(!dep_kind_followed(
        DependencyKind::Build,
        DepScope::NormalOnly,
        true
    ));
    assert!(dep_kind_followed(
        DependencyKind::Unknown,
        DepScope::NormalOnly,
        true
    ));
}

fn minimal_facade_deps(extra_dev_dependencies: &[&str]) -> HashSet<String> {
    let metadata = minimal_metadata(extra_dev_dependencies);
    transitive_deps(
        "kithara-devtools",
        &metadata,
        DepScope::RootAllThenNormalAndBuild,
        false,
    )
    .expect("complete minimal facade graph")
}

#[test]
fn no_default_feature_graph_excludes_syntax_and_architecture() {
    let dependencies = minimal_facade_deps(&[]);
    for forbidden in MINIMAL_FORBIDDEN {
        assert!(
            !dependencies.contains(forbidden),
            "minimal facade depends on {forbidden}: {dependencies:?}"
        );
    }
}

#[test]
fn minimal_graph_validation_detects_forbidden_dev_dependencies() {
    let dependencies = minimal_facade_deps(&MINIMAL_FORBIDDEN);
    for forbidden in MINIMAL_FORBIDDEN {
        assert!(
            dependencies.contains(forbidden),
            "forbidden dev dependency {forbidden} was not traversed: {dependencies:?}"
        );
    }
}
