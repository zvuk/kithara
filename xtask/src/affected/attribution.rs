use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path as FsPath, PathBuf},
};

use anyhow::{Context, Result, ensure};
use cargo_metadata::Metadata;
use glob::Pattern;
use kithara_devtools::{common::project::ProjectConfig, test::UnitGraph};
use serde::Deserialize;

use super::module_inputs;

type UnitPaths<T> = BTreeMap<PathBuf, BTreeSet<T>>;

/// The fuzz evidence custody contract one affected route declares: the input
/// classes a campaign and its retrieval consume, and the trust/key scope that
/// binds them. Declared inputs are paths. Trust scope names identities in
/// the sealed envelope, so static source verdicts never satisfy a campaign.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CustodyDeclaration {
    pub(crate) corpus: BTreeSet<String>,
    pub(crate) config: BTreeSet<String>,
    pub(crate) invocation: BTreeSet<String>,
    pub(crate) retrieval: BTreeSet<String>,
    pub(crate) trust: BTreeSet<String>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct NamedInput {
    packages: BTreeSet<String>,
    pub(super) configurations: BTreeSet<String>,
    pub(crate) custody: Option<CustodyDeclaration>,
}

impl NamedInput {
    fn validate_custody(&self, glob: &str) -> Result<()> {
        let Some(custody) = &self.custody else {
            return Ok(());
        };
        for (group, values) in [
            ("corpus", &custody.corpus),
            ("config", &custody.config),
            ("invocation", &custody.invocation),
            ("retrieval", &custody.retrieval),
            ("trust", &custody.trust),
        ] {
            ensure!(
                !values.is_empty(),
                "affected input {glob} declares an empty custody {group}"
            );
        }
        Ok(())
    }
}

#[derive(fieldwork::Fieldwork)]
#[fieldwork(opt_in, get)]
pub(super) struct Workspace {
    #[field(get, vis = "pub(super)")]
    root: PathBuf,
    members: BTreeMap<String, Member>,
    modules: BTreeMap<BTreeMap<String, String>, UnitPaths<PathBuf>>,
}

struct Member {
    directory: PathBuf,
    name: String,
}

pub(super) enum Attribution {
    Full(String),
    Changes(Inputs),
}

#[derive(Default)]
pub(super) struct Inputs {
    pub(super) rendered: Option<String>,
    package_paths: BTreeMap<String, BTreeSet<String>>,
    unit_paths: BTreeMap<BTreeMap<String, String>, UnitPaths<String>>,
    config_paths: BTreeMap<String, BTreeSet<String>>,
}

impl Workspace {
    pub(super) fn new(metadata: &Metadata) -> Result<Self> {
        let root = metadata.workspace_root.as_std_path().to_owned();
        let mut members = BTreeMap::new();
        for package in metadata.workspace_packages() {
            let directory = package
                .manifest_path
                .parent()
                .context("manifest path has no parent")?
                .as_std_path()
                .to_owned();
            members.insert(
                package.id.repr.clone(),
                Member {
                    directory,
                    name: package.name.to_string(),
                },
            );
        }
        Ok(Self {
            root,
            members,
            modules: BTreeMap::new(),
        })
    }

    /// Index the module trees of Cargo units used by this configuration.
    fn index(
        &mut self,
        package: &str,
        source: &FsPath,
        env: &BTreeMap<String, String>,
    ) -> Result<()> {
        if !source.starts_with(&self.root) {
            return Ok(());
        }
        let modules = self.modules.entry(env.clone()).or_default();
        if modules.contains_key(source) {
            return Ok(());
        }
        let mut env = env.clone();
        if let Some(member) = self.members.get(package) {
            env.insert(
                "CARGO_MANIFEST_DIR".to_owned(),
                member.directory.display().to_string(),
            );
        }
        let paths = module_inputs::inputs(&self.root, source, &env)?;
        modules.insert(source.to_owned(), paths);
        Ok(())
    }

    pub(super) fn validate_graph(&self, graph: &UnitGraph) -> Result<()> {
        for (package, source) in graph.inputs() {
            ensure!(
                !package.starts_with("path+file:") || self.members.contains_key(package),
                "Cargo unit for {} belongs to {package}, outside workspace metadata",
                source.display(),
            );
        }
        Ok(())
    }

    pub(super) fn index_graph(
        &mut self,
        graph: &UnitGraph,
        environment: &BTreeMap<String, String>,
    ) -> Result<()> {
        self.validate_graph(graph)?;
        for (package, source) in graph.inputs() {
            self.index(package, source, environment)?;
        }
        Ok(())
    }

    pub(super) fn name(&self, package: &str) -> Option<&str> {
        self.members.get(package).map(|member| member.name.as_str())
    }

    pub(super) fn attribute(
        &self,
        paths: &BTreeSet<String>,
        named: &BTreeMap<String, NamedInput>,
    ) -> Result<Attribution> {
        let rules = named
            .iter()
            .map(|(glob, owner)| {
                ensure!(
                    !owner.packages.is_empty() || !owner.configurations.is_empty(),
                    "affected input {glob} has no owner"
                );
                for package in &owner.packages {
                    ensure!(
                        self.members.values().any(|member| member.name == *package),
                        "affected input {glob} references unknown package {package}"
                    );
                }
                owner.validate_custody(glob)?;
                Ok((
                    Pattern::new(glob).with_context(|| format!("parse affected input {glob}"))?,
                    owner,
                ))
            })
            .collect::<Result<Vec<_>>>()?;
        let project_paths = if paths.iter().any(|path| path.starts_with(".config/")) {
            ProjectConfig::input_paths(&self.root)?
        } else {
            BTreeSet::new()
        };
        let mut inputs = Inputs::default();
        for path in paths {
            if global(path) {
                return Ok(Attribution::Full(format!("global input changed: {path}")));
            }
            let project_input = project_paths.contains(path);
            let mut attributed = inputs.attribute_named(path, &rules, project_input);
            let absolute = self.root.join(path);
            for (env, modules) in &self.modules {
                for source in modules
                    .iter()
                    .filter_map(|(source, tree)| tree.contains(&absolute).then_some(source))
                {
                    attributed = true;
                    inputs
                        .unit_paths
                        .entry(env.clone())
                        .or_default()
                        .entry(source.clone())
                        .or_default()
                        .insert(path.clone());
                }
            }
            if project_input || just_input(path) {
                inputs.rendered.get_or_insert_with(|| path.clone());
                continue;
            }
            if matches!(path.as_str(), "Cargo.toml" | "Cargo.lock")
                || (graph_input(path)
                    && self
                        .members
                        .values()
                        .any(|member| member.directory.join("Cargo.toml") == absolute))
            {
                continue;
            }
            if let Some(member) = self
                .members
                .values()
                .filter(|member| absolute.starts_with(&member.directory))
                .max_by_key(|member| member.directory.components().count())
            {
                if !attributed {
                    inputs
                        .package_paths
                        .entry(member.name.clone())
                        .or_default()
                        .insert(path.clone());
                }
                attributed = true;
            }
            if !attributed {
                return Ok(Attribution::Full(format!("unattributed input: {path}")));
            }
        }
        Ok(Attribution::Changes(inputs))
    }
}

impl Inputs {
    fn attribute_named(
        &mut self,
        path: &str,
        rules: &[(Pattern, &NamedInput)],
        project_input: bool,
    ) -> bool {
        let mut attributed = false;
        for (_, owner) in rules.iter().filter(|(pattern, _)| {
            pattern.matches(path) || (project_input && pattern.matches(".config/xtask.toml"))
        }) {
            attributed = true;
            for package in &owner.packages {
                self.package_paths
                    .entry(package.clone())
                    .or_default()
                    .insert(path.to_owned());
            }
            for config in &owner.configurations {
                self.config_paths
                    .entry(config.clone())
                    .or_default()
                    .insert(path.to_owned());
            }
        }
        attributed
    }

    pub(super) fn configuration(&self, name: &str) -> Option<&str> {
        self.config_paths.get(name)?.first().map(String::as_str)
    }

    pub(super) fn unit(
        &self,
        package: Option<&str>,
        source: &FsPath,
        env: &BTreeMap<String, String>,
    ) -> Option<&str> {
        self.compiled(source, env).or_else(|| {
            package
                .and_then(|package| self.package_paths.get(package))?
                .first()
                .map(String::as_str)
        })
    }

    pub(super) fn compiled(&self, source: &FsPath, env: &BTreeMap<String, String>) -> Option<&str> {
        self.unit_paths
            .get(env)?
            .get(source)?
            .first()
            .map(String::as_str)
    }
}

pub(super) fn graph_input(path: &str) -> bool {
    path == "Cargo.lock"
        || FsPath::new(path)
            .file_name()
            .is_some_and(|name| name == "Cargo.toml")
}

pub(super) fn just_input(path: &str) -> bool {
    path == "justfile" || path.starts_with(".config/just/")
}

pub(super) fn global(path: &str) -> bool {
    matches!(
        path,
        ".config/ci-pins.toml"
            | ".config/nextest.toml"
            | ".gitlab-ci.yml"
            | "rust-toolchain.toml"
            | "rust-toolchain"
    ) || [".cargo/", ".github/workflows/", ".gitlab/"]
        .iter()
        .any(|prefix| path.starts_with(prefix))
}

#[cfg(test)]
mod tests {
    use std::fs;

    use cargo_metadata::MetadataCommand;

    use super::*;

    #[test]
    fn package_runtime_inputs_and_module_inputs_reach_the_right_units() {
        let checkout = tempfile::tempdir().unwrap();
        let root = checkout.path().canonicalize().unwrap();
        fs::write(
            root.join("Cargo.toml"),
            "[workspace]\nresolver = \"3\"\nmembers = [\"product\"]\n",
        )
        .unwrap();
        let package = root.join("product");
        fs::create_dir_all(package.join("src")).unwrap();
        fs::create_dir_all(package.join("tests")).unwrap();
        fs::write(
            package.join("Cargo.toml"),
            "[package]\nname = \"product\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        )
        .unwrap();
        fs::write(package.join("src/lib.rs"), "mod inner;\n").unwrap();
        fs::write(package.join("src/inner.rs"), "").unwrap();
        fs::write(package.join("tests/probe.rs"), "").unwrap();
        fs::write(package.join("runtime.txt"), "data").unwrap();
        let metadata = MetadataCommand::new()
            .current_dir(&root)
            .no_deps()
            .exec()
            .unwrap();
        let id = &metadata.workspace_members[0].repr;
        let mut workspace = Workspace::new(&metadata).unwrap();
        let env = BTreeMap::new();
        let library = package.join("src/lib.rs");
        let test = package.join("tests/probe.rs");
        workspace.index(id, &library, &env).unwrap();
        workspace.index(id, &test, &env).unwrap();
        let case = |path: &str| {
            let paths = BTreeSet::from([path.to_owned()]);
            let Attribution::Changes(inputs) =
                workspace.attribute(&paths, &BTreeMap::new()).unwrap()
            else {
                panic!("{path} should have an owner");
            };
            inputs
        };
        let module = case("product/src/inner.rs");
        assert_eq!(
            module.unit(Some("product"), &library, &env),
            Some("product/src/inner.rs")
        );
        assert_eq!(module.unit(Some("product"), &test, &env), None);
        let runtime = case("product/runtime.txt");
        assert_eq!(
            runtime.unit(Some("product"), &library, &env),
            Some("product/runtime.txt")
        );
        assert_eq!(
            runtime.unit(Some("product"), &test, &env),
            Some("product/runtime.txt")
        );
        for (path, category) in [
            (".config/nextest.toml", "global"),
            ("not-owned.txt", "unattributed"),
        ] {
            let paths = BTreeSet::from([path.to_owned()]);
            let Attribution::Full(reason) = workspace.attribute(&paths, &BTreeMap::new()).unwrap()
            else {
                panic!("{path} should require a full plan");
            };
            assert!(
                reason.contains(path) && reason.contains(category),
                "{reason}"
            );
        }
    }

    #[test]
    fn named_input_parses_custody_declaration() {
        let named = toml::from_str::<BTreeMap<String, NamedInput>>(
            r#"
[route]
packages = ["product"]
custody.corpus = ["corpus/"]
custody.config = ["fuzz.toml"]
custody.invocation = ["run.sh"]
custody.retrieval = ["out/"]
custody.trust = ["ci"]
"#,
        )
        .unwrap();
        let custody = named["route"].custody.as_ref().unwrap();
        assert_eq!(custody.corpus, BTreeSet::from(["corpus/".to_owned()]));
        assert_eq!(custody.config, BTreeSet::from(["fuzz.toml".to_owned()]));
        assert_eq!(custody.invocation, BTreeSet::from(["run.sh".to_owned()]));
        assert_eq!(custody.retrieval, BTreeSet::from(["out/".to_owned()]));
        assert_eq!(custody.trust, BTreeSet::from(["ci".to_owned()]));
    }

    #[test]
    fn validate_custody_requires_non_empty_groups() {
        let complete = NamedInput {
            packages: BTreeSet::from(["product".to_owned()]),
            configurations: BTreeSet::new(),
            custody: Some(CustodyDeclaration {
                corpus: BTreeSet::from(["corpus/".to_owned()]),
                config: BTreeSet::from(["fuzz.toml".to_owned()]),
                invocation: BTreeSet::from(["run.sh".to_owned()]),
                retrieval: BTreeSet::from(["out/".to_owned()]),
                trust: BTreeSet::from(["ci".to_owned()]),
            }),
        };
        complete.validate_custody("route").unwrap();

        for group in ["corpus", "config", "invocation", "retrieval", "trust"] {
            let mut empty = complete.clone();
            let custody = empty.custody.as_mut().unwrap();
            match group {
                "corpus" => custody.corpus.clear(),
                "config" => custody.config.clear(),
                "invocation" => custody.invocation.clear(),
                "retrieval" => custody.retrieval.clear(),
                "trust" => custody.trust.clear(),
                _ => unreachable!(),
            }
            let err = empty.validate_custody("route").unwrap_err();
            assert!(
                err.to_string().contains(&format!("empty custody {group}")),
                "{err}"
            );
        }
    }
}
