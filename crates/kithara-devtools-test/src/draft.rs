use std::{
    collections::{BTreeSet, HashSet},
    path::Path,
};

use anyhow::{Context, Result, bail};
use guppy::{MetadataCommand, graph::PackageGraph};
use kithara_devtools_context::common::project::{TestCargoOptions, TestCommandConfig};
use nextest_filtering::{Filterset, FiltersetKind, KnownGroups, ParseContext};
use serde::Deserialize;

/// The environment variable a draft pipeline hands its pull request's test
/// block in, as the TOML between the fences.
pub const PR_TESTS_ENV: &str = "KITHARA_PR_TESTS";

#[derive(Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
struct PrTests {
    packages: Vec<String>,
    filter: Option<String>,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct DraftScope {
    packages: BTreeSet<String>,
    filter: Option<String>,
    members: BTreeSet<String>,
}

impl DraftScope {
    pub(crate) fn filterset(&self) -> String {
        self.packages
            .iter()
            .map(|package| format!("package({package})"))
            .chain(self.filter.iter().map(|filter| format!("({filter})")))
            .collect::<Vec<_>>()
            .join(" | ")
    }

    pub(crate) fn holds(&self, cargo: &TestCargoOptions) -> bool {
        self.package_selection(cargo)
            .is_none_or(|packages| !packages.is_empty())
    }

    pub(super) fn holds_narrow(&self, narrow: Option<&str>) -> bool {
        self.filter.is_some() || self.includes_package(narrow)
    }

    fn includes_package(&self, narrow: Option<&str>) -> bool {
        narrow
            .and_then(|filter| filter.strip_prefix("package(="))
            .and_then(|name| name.strip_suffix(')'))
            .filter(|name| self.members.contains(*name))
            .is_none_or(|name| self.packages.contains(name))
    }

    pub(crate) fn load(test: &TestCommandConfig, root: &Path, block: Option<&str>) -> Result<Self> {
        let (graph, named) = read_scope(root, block, false)?;
        Self::of(test, &graph, named)
    }

    pub(crate) fn load_offline(
        test: &TestCommandConfig,
        root: &Path,
        block: Option<&str>,
    ) -> Result<Self> {
        let (graph, named) = read_scope(root, block, true)?;
        Self::of(test, &graph, named)
    }

    pub(super) fn needs_inventory(&self, narrow: Option<&str>) -> bool {
        self.filter.is_some() && !self.includes_package(narrow)
    }

    fn of(test: &TestCommandConfig, graph: &PackageGraph, named: PrTests) -> Result<Self> {
        let members: BTreeSet<String> = graph
            .workspace()
            .iter()
            .map(|package| package.name().to_owned())
            .collect();
        validate_block(graph, &members, &named)?;
        if test.required.packages.is_empty() {
            bail!("test.required.packages in .config/xtask.toml names no package");
        }
        for package in &test.required.packages {
            if !members.contains(package) {
                bail!("test.required.packages names `{package}`, which is not a workspace package");
            }
        }
        let packages = test
            .required
            .packages
            .iter()
            .chain(&named.packages)
            .cloned()
            .collect();
        Ok(Self {
            packages,
            filter: named.filter,
            members,
        })
    }

    pub(super) fn package_selection(&self, cargo: &TestCargoOptions) -> Option<BTreeSet<String>> {
        self.filter.is_none().then(|| {
            self.packages
                .iter()
                .filter(|&package| {
                    if cargo.workspace {
                        self.members.contains(package) && !cargo.exclude.contains(package)
                    } else {
                        cargo.packages.contains(package)
                    }
                })
                .cloned()
                .collect()
        })
    }
}

/// Checks a pull request's test block against the workspace at `root`: the
/// shape, every package it names, and its filterset.
/// # Errors
/// Returns the first thing wrong with the block, or why the workspace could
/// not be read.
pub fn validate_pr_tests(root: &Path, block: &str) -> Result<()> {
    let (graph, named) = read_scope(root, Some(block), false)?;
    let members = graph
        .workspace()
        .iter()
        .map(|package| package.name().to_owned())
        .collect();
    validate_block(&graph, &members, &named)
}

fn read_scope(
    root: &Path,
    block: Option<&str>,
    locked_offline: bool,
) -> Result<(PackageGraph, PrTests)> {
    let named: PrTests = toml::from_str(block.unwrap_or_default())
        .context("the pull request's kithara-tests block")?;
    let mut command = MetadataCommand::new();
    command.current_dir(root);
    if !named.filter.as_deref().is_some_and(Filterset::needs_deps) {
        command.no_deps();
    }
    if locked_offline {
        command.other_options(["--locked", "--offline"]);
    }
    let graph = command
        .build_graph()
        .context("reading the workspace package graph")?;
    Ok((graph, named))
}

fn validate_block(graph: &PackageGraph, members: &BTreeSet<String>, named: &PrTests) -> Result<()> {
    for package in &named.packages {
        if !members.contains(package) {
            bail!(
                "the pull request's kithara-tests block names `{package}`, which is not a workspace package"
            );
        }
    }
    if let Some(filter) = &named.filter {
        Filterset::parse(
            filter.clone(),
            &ParseContext::new(graph),
            FiltersetKind::Test,
            &KnownGroups::Known {
                custom_groups: HashSet::new(),
            },
        )
        .map_err(|errors| {
            let reasons = errors
                .errors
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("; ");
            anyhow::anyhow!(
                "the pull request's kithara-tests filter `{filter}` is not a filterset nextest accepts: {reasons}"
            )
        })?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::{fs, sync::OnceLock};

    use kithara_devtools_context::common::project::TestRequiredConfig;

    use super::*;
    use crate::testing::root as workspace_root;

    fn graph() -> &'static PackageGraph {
        static GRAPH: OnceLock<PackageGraph> = OnceLock::new();
        GRAPH.get_or_init(|| {
            read_scope(&workspace_root(), None, false)
                .expect("the workspace package graph")
                .0
        })
    }

    fn config(required: &[&str]) -> TestCommandConfig {
        TestCommandConfig {
            required: TestRequiredConfig {
                packages: required.iter().map(|name| (*name).to_owned()).collect(),
            },
            ..TestCommandConfig::default()
        }
    }

    fn scope(block: Option<&str>) -> Result<DraftScope> {
        DraftScope::load(&config(&["xtask"]), &workspace_root(), block)
    }

    fn rejected(block: &str) -> String {
        format!(
            "{:#}",
            scope(Some(block)).expect_err("the block is rejected")
        )
    }

    fn packages(names: &[&str]) -> TestCargoOptions {
        TestCargoOptions {
            packages: names.iter().map(|name| (*name).to_owned()).collect(),
            ..TestCargoOptions::default()
        }
    }

    #[test]
    fn no_block_runs_the_required_packages() {
        let scope = scope(None).unwrap();

        assert_eq!(scope.filterset(), "package(xtask)");
    }

    #[test]
    fn package_scope_does_not_resolve_unrequested_dependencies() {
        let temp = tempfile::tempdir().expect("fixture workspace");
        let root = temp.path();
        fs::create_dir(root.join("src")).expect("fixture sources");
        fs::create_dir(root.join(".cargo")).expect("fixture Cargo configuration");
        fs::create_dir(root.join("empty")).expect("empty dependency source");
        fs::write(root.join("src/lib.rs"), "").expect("fixture library");
        fs::write(
            root.join("Cargo.toml"),
            "[workspace]\n[package]\nname = \"probe\"\nversion = \"0.0.0\"\nedition = \"2024\"\n[dependencies]\nnot-in-fixture-registry = \"=0.0.0\"\n",
        )
        .expect("fixture manifest");
        fs::write(
            root.join(".cargo/config.toml"),
            "[source.crates-io]\nreplace-with = \"fixture\"\n[source.fixture]\ndirectory = \"empty\"\n",
        )
        .expect("local dependency source");

        for block in [None, Some("packages = [\"probe\"]")] {
            let scope = DraftScope::load(&config(&["probe"]), root, block)
                .expect("package selection needs only workspace members");
            assert_eq!(scope.filterset(), "package(probe)");
        }

        let all = DraftScope::load(&config(&["probe"]), root, Some("filter = \"all()\""))
            .expect("dependency-free filters need only workspace members");
        assert_eq!(all.filterset(), "package(probe) | (all())");
        let seek = DraftScope::load(&config(&["probe"]), root, Some("filter = \"test(seek)\""))
            .expect("dependency-free filters need only workspace members");
        assert_eq!(seek.filterset(), "package(probe) | (test(seek))");

        let error = DraftScope::load(&config(&["probe"]), root, Some("filter = \"deps(probe)\""))
            .expect_err("dependency filters still resolve dependencies");
        assert!(format!("{error:#}").contains("not-in-fixture-registry"));
        let error = DraftScope::load(&config(&["probe"]), root, Some("filter = \"rdeps(probe)\""))
            .expect_err("dependency filters still resolve dependencies");
        assert!(format!("{error:#}").contains("not-in-fixture-registry"));
    }

    #[test]
    fn an_empty_block_asks_for_nothing() {
        assert_eq!(scope(Some("\n")).unwrap().filterset(), "package(xtask)");
    }

    #[test]
    fn a_named_package_joins_the_required_ones() {
        let scope = scope(Some(r#"packages = ["kithara-devtools"]"#)).unwrap();

        assert_eq!(
            scope.filterset(),
            "package(kithara-devtools) | package(xtask)"
        );
    }

    #[test]
    fn a_named_filter_joins_the_required_packages() {
        let scope = scope(Some(r#"filter = "test(/seek_past_end/)""#)).unwrap();

        assert_eq!(
            scope.filterset(),
            "package(xtask) | (test(/seek_past_end/))"
        );
    }

    #[test]
    fn a_block_with_both_keys_names_both() {
        let scope = scope(Some(
            "packages = [\"kithara-devtools\"]\nfilter = \"test(seek)\"",
        ))
        .unwrap();

        assert_eq!(
            scope.filterset(),
            "package(kithara-devtools) | package(xtask) | (test(seek))"
        );
    }

    #[test]
    fn an_unknown_key_is_rejected() {
        assert!(rejected(r#"tests = ["seek"]"#).contains("unknown field"));
    }

    #[test]
    fn an_unknown_package_is_rejected_by_name() {
        assert!(rejected(r#"packages = ["kithara-nothing"]"#).contains("`kithara-nothing`"));
    }

    #[test]
    fn a_filterset_nextest_rejects_is_rejected() {
        assert!(rejected(r#"filter = "test(seek""#).contains("not a filterset nextest accepts"));
    }

    #[test]
    fn a_filterset_naming_an_unknown_package_is_rejected() {
        assert!(
            rejected(r#"filter = "package(kithara-nothing)""#)
                .contains("not a filterset nextest accepts")
        );
    }

    #[test]
    fn a_required_package_outside_the_workspace_is_rejected() {
        let error = DraftScope::of(&config(&["kithara-nothing"]), graph(), PrTests::default())
            .expect_err("the required list names a workspace package");

        assert!(format!("{error:#}").contains("`kithara-nothing`"));
    }

    #[test]
    fn a_lane_holds_the_scope_by_its_packages() {
        let scope = scope(None).unwrap();
        let workspace = TestCargoOptions {
            workspace: true,
            exclude: vec!["xtask".to_owned()],
            ..TestCargoOptions::default()
        };

        assert!(scope.holds(&packages(&["xtask", "kithara-devtools"])));
        assert!(!scope.holds(&packages(&["kithara-devtools"])));
        assert!(!scope.holds(&workspace));
        assert!(scope.holds(&TestCargoOptions {
            workspace: true,
            ..TestCargoOptions::default()
        }));
    }

    #[test]
    fn a_lane_holds_any_block_filterset() {
        let scope = scope(Some(r#"filter = "test(seek)""#)).unwrap();

        assert!(scope.holds(&packages(&["kithara-devtools"])));
    }

    #[test]
    fn the_repository_required_list_names_workspace_packages() {
        let config =
            kithara_devtools_context::common::project::ProjectConfig::load(&workspace_root())
                .expect("the repository configuration");

        DraftScope::of(&config.test, graph(), PrTests::default()).expect("the required list loads");
    }
}
