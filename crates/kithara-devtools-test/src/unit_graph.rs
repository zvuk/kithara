use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    process::Command,
};

use anyhow::{Context, Result, bail};
use kithara_devtools_context::{common::project::TestRunner, verdict::ChildFailure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use url::Url;

use super::ResolvedLane;

/// A version-checked Cargo unit graph for one build command.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UnitGraph {
    version: u64,
    units: Vec<Unit>,
    roots: Vec<usize>,
}

#[derive(Debug, Deserialize, Serialize)]
struct Unit {
    pkg_id: String,
    target: Value,
    profile: Value,
    platform: Value,
    mode: CompileMode,
    features: Vec<String>,
    dependencies: Vec<Dependency>,
    #[serde(flatten)]
    properties: BTreeMap<String, Value>,
}

#[derive(Debug, Deserialize, Serialize)]
struct Dependency {
    index: usize,
    #[serde(flatten)]
    properties: BTreeMap<String, Value>,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
enum CompileMode {
    Build,
    Check,
    Test,
    Doc,
    Doctest,
    RunCustomBuild,
    DocScrape,
}

/// A test-build root, with an identity independent of graph indices.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct GraphTarget {
    pub package: String,
    pub name: String,
    pub kind: String,
    pub is_test: bool,
}

impl UnitGraph {
    /// Finds the graph roots that reach the units selected by `matches`.
    pub fn affected_targets<F>(&self, mut matches: F) -> BTreeSet<GraphTarget>
    where
        F: FnMut(&str, &Path, &[String]) -> bool,
    {
        let mut users = vec![Vec::new(); self.units.len()];
        let mut pending = Vec::new();
        for (index, unit) in self.units.iter().enumerate() {
            if unit.target["src_path"]
                .as_str()
                .is_some_and(|path| matches(&unit.pkg_id, Path::new(path), &unit.features))
            {
                pending.push(index);
            }
            for dependency in &unit.dependencies {
                users[dependency.index].push(index);
            }
        }
        let mut affected = vec![false; self.units.len()];
        while let Some(index) = pending.pop() {
            if !std::mem::replace(&mut affected[index], true) {
                pending.extend(&users[index]);
            }
        }
        self.roots
            .iter()
            .filter(|&&index| affected[index])
            .filter_map(|&index| self.units[index].root_target())
            .collect()
    }

    pub(super) fn all_roots(&self) -> Result<BTreeMap<String, usize>> {
        self.selected_roots(&self.units.iter().map(|u| u.pkg_id.clone()).collect())
    }

    /// Finds the current roots with a different build closure from the base.
    ///
    /// # Errors
    /// Returns an error when either graph cannot be normalized or hashed.
    pub fn changed_targets(
        &self,
        checkout: &Path,
        base: &Self,
        base_checkout: &Path,
    ) -> Result<BTreeSet<GraphTarget>> {
        let current = self.root_digests(checkout)?;
        let previous = base.root_digests(base_checkout)?;
        let checkout = Checkout::new(checkout)?;
        let mut changed = BTreeSet::new();
        for target in self.targets() {
            let mut key = target.clone();
            key.package = checkout.package(&key.package);
            if current.get(&key) != previous.get(&key) {
                changed.insert(target);
            }
        }
        Ok(changed)
    }

    pub(super) fn closure_packages(&self, packages: &BTreeSet<String>) -> BTreeSet<String> {
        let mut pending: Vec<_> = self
            .roots
            .iter()
            .copied()
            .filter(|&root| packages.contains(&self.units[root].pkg_id))
            .collect();
        let mut visited = BTreeSet::new();
        let mut reached = BTreeSet::new();
        while let Some(index) = pending.pop() {
            if visited.insert(index) {
                let unit = &self.units[index];
                reached.insert(unit.pkg_id.clone());
                pending.extend(unit.dependencies.iter().map(|dependency| dependency.index));
            }
        }
        reached
    }

    fn digest(
        &self,
        index: usize,
        digests: &mut [Option<String>],
        pending: &mut BTreeSet<usize>,
        checkout: Option<&Checkout<'_>>,
    ) -> Result<String> {
        if let Some(digest) = &digests[index] {
            return Ok(digest.clone());
        }
        if !pending.insert(index) {
            bail!("Cargo unit graph contains a dependency cycle");
        }
        let unit = &self.units[index];
        let mut dependencies = Vec::new();
        for dependency in &unit.dependencies {
            let mut edge = dependency.properties.clone();
            edge.insert(
                "unit-digest".to_owned(),
                Value::String(self.digest(dependency.index, digests, pending, checkout)?),
            );
            dependencies.push(serde_json::to_string(&edge)?);
        }
        dependencies.sort();
        let mut value = serde_json::to_value(unit)?;
        if let Some(checkout) = checkout {
            value["pkg_id"] = json!(checkout.package(&unit.pkg_id));
            if let Some(source) = unit.target["src_path"].as_str()
                && let Ok(relative) = Path::new(source).strip_prefix(checkout.path)
            {
                value["target"]["src_path"] = json!(relative.to_string_lossy().replace('\\', "/"));
            }
        }
        value["dependencies"] = json!(dependencies);
        let mut features = unit.features.clone();
        features.sort();
        value["features"] = json!(features);
        let digest = hex::encode(Sha256::digest(canonical(&value).to_string()));
        pending.remove(&index);
        digests[index] = Some(digest.clone());
        Ok(digest)
    }

    fn digests(&self, checkout: Option<&Checkout<'_>>) -> Result<Vec<String>> {
        let mut digests = vec![None; self.units.len()];
        let mut pending = BTreeSet::new();
        for index in 0..self.units.len() {
            self.digest(index, &mut digests, &mut pending, checkout)?;
        }
        digests
            .into_iter()
            .map(|digest| digest.context("Cargo unit digest was not computed"))
            .collect()
    }

    /// Runs a rendered Cargo unit-graph command and checks its output.
    ///
    /// # Errors
    /// Returns Cargo diagnostics on failure or rejects a malformed graph.
    pub fn from_command(mut command: Command) -> Result<Self> {
        let output = command.output().context("resolve Cargo unit graph")?;
        if !output.status.success() {
            return Err(ChildFailure::captured(
                "resolve Cargo unit graph".to_owned(),
                output.status.code(),
                String::from_utf8_lossy(&output.stderr).into_owned(),
            ));
        }
        Self::parse(&output.stdout)
    }

    pub(super) fn has_selected_roots(&self, packages: &BTreeSet<String>) -> bool {
        self.roots
            .iter()
            .any(|&root| packages.contains(&self.units[root].pkg_id))
    }

    /// Visits paths Cargo actually compiles in this configuration.
    pub fn inputs(&self) -> impl Iterator<Item = (&str, &Path)> {
        self.units.iter().filter_map(|unit| {
            Some((
                unit.pkg_id.as_str(),
                Path::new(unit.target["src_path"].as_str()?),
            ))
        })
    }

    /// Reads the pinned Cargo unit graph with the test lane's native rustc.
    ///
    /// # Errors
    /// Returns Cargo diagnostics on a failed invocation or rejects a malformed graph.
    pub fn load(lane: &ResolvedLane, root: &Path, cargo: &Path) -> Result<Self> {
        let mut command = cargo_test_command(lane, root, cargo);
        command
            .arg("--locked")
            .args(lane.cargo_args("--profile", false));
        Self::from_command(graph_command(command))
    }

    pub(super) fn parse(bytes: &[u8]) -> Result<Self> {
        let graph: Self = serde_json::from_slice(bytes).context("parse Cargo unit graph")?;
        if graph.version != 1 {
            bail!("unsupported Cargo unit graph version {}", graph.version);
        }
        let mut roots = BTreeSet::new();
        for &root in &graph.roots {
            if root >= graph.units.len() || !roots.insert(root) {
                bail!("Cargo unit graph has an invalid or duplicate root {root}");
            }
        }
        for unit in &graph.units {
            if unit.pkg_id.is_empty() || !unit.profile.is_object() {
                bail!("Cargo unit graph has an invalid package or profile");
            }
            for field in ["name", "src_path", "edition"] {
                if !unit.target[field]
                    .as_str()
                    .is_some_and(|value| !value.is_empty())
                {
                    bail!("Cargo unit graph target has no {field}");
                }
            }
            if !unit.platform.is_null() && !unit.platform.is_string() {
                bail!("Cargo unit graph has an unsupported platform");
            }
            let kinds = unit.target["kind"]
                .as_array()
                .context("Cargo unit graph target has no kinds")?;
            if kinds.is_empty() {
                bail!("Cargo unit graph target has no kind");
            }
            for kind in kinds {
                if !matches!(
                    kind.as_str(),
                    Some(
                        "lib"
                            | "rlib"
                            | "dylib"
                            | "cdylib"
                            | "staticlib"
                            | "proc-macro"
                            | "bin"
                            | "test"
                            | "bench"
                            | "example"
                            | "custom-build"
                    )
                ) {
                    bail!("unsupported Cargo unit graph target kind {kind}");
                }
            }
            if unit
                .dependencies
                .iter()
                .any(|d| d.index >= graph.units.len())
            {
                bail!("Cargo unit graph has a dangling dependency index");
            }
        }
        graph.digests(None)?;
        Ok(graph)
    }

    /// Digests each root in a way that can be compared between checkouts.
    ///
    /// # Errors
    /// Returns an error when the graph cannot be hashed or the root is not an absolute path.
    fn root_digests(
        &self,
        checkout: &Path,
    ) -> Result<BTreeMap<GraphTarget, BTreeMap<String, usize>>> {
        let location = Checkout::new(checkout)?;
        let digests = self.digests(Some(&location))?;
        let mut result = BTreeMap::<GraphTarget, BTreeMap<String, usize>>::new();
        for &index in &self.roots {
            if let Some(mut target) = self.units[index].root_target() {
                target.package = location.package(&target.package);
                *result
                    .entry(target)
                    .or_default()
                    .entry(digests[index].clone())
                    .or_default() += 1;
            }
        }
        Ok(result)
    }

    pub(super) fn selected_roots(
        &self,
        packages: &BTreeSet<String>,
    ) -> Result<BTreeMap<String, usize>> {
        let digests = self.digests(None)?;
        let mut selected = BTreeMap::new();
        for &root in &self.roots {
            if packages.contains(&self.units[root].pkg_id) {
                *selected.entry(digests[root].clone()).or_default() += 1;
            }
        }
        if selected.is_empty() {
            bail!("Cargo unit graph matched no active selected roots");
        }
        Ok(selected)
    }

    /// The targets Cargo identifies as graph roots.
    #[must_use]
    pub fn targets(&self) -> BTreeSet<GraphTarget> {
        self.roots
            .iter()
            .filter_map(|&index| self.units[index].root_target())
            .collect()
    }

    /// Compares the graph with the native Cargo artifact stream.
    ///
    /// # Errors
    /// Returns an error when any artifact is missing, unexpected, or malformed.
    pub fn verify_artifacts(&self, output: &[u8]) -> Result<()> {
        let expected = self
            .units
            .iter()
            .filter(|unit| {
                matches!(
                    unit.mode,
                    CompileMode::Build | CompileMode::Check | CompileMode::Test
                )
            })
            .map(|unit| {
                artifact_key(
                    &unit.pkg_id,
                    &unit.target,
                    &unit.profile,
                    &unit.features,
                    unit.mode == CompileMode::Test,
                )
            })
            .collect::<BTreeSet<_>>();
        let mut actual = BTreeSet::new();
        for line in output
            .split(|byte| *byte == b'\n')
            .filter(|line| !line.is_empty())
        {
            let message: Value =
                serde_json::from_slice(line).context("parse native Cargo artifact")?;
            if message["reason"] != "compiler-artifact" {
                continue;
            }
            let package = message["package_id"]
                .as_str()
                .context("native artifact has no package ID")?;
            let features: Vec<String> = serde_json::from_value(message["features"].clone())?;
            let test = message["profile"]["test"]
                .as_bool()
                .context("native artifact has no test mode")?;
            actual.insert(artifact_key(
                package,
                &message["target"],
                &message["profile"],
                &features,
                test,
            ));
        }
        if actual.is_empty() || actual != expected {
            let missing = expected
                .difference(&actual)
                .map(String::as_str)
                .collect::<Vec<_>>();
            let unexpected = actual
                .difference(&expected)
                .map(String::as_str)
                .collect::<Vec<_>>();
            bail!(
                "native Cargo artifacts disagree with the admitted graph: {} missing, {} unexpected\nmissing: [{}]\nunexpected: [{}]",
                missing.len(),
                unexpected.len(),
                missing.join(","),
                unexpected.join(",")
            );
        }
        Ok(())
    }
}

struct Checkout<'a> {
    path: &'a Path,
    url: Url,
}

impl<'a> Checkout<'a> {
    fn new(path: &'a Path) -> Result<Self> {
        let url = Url::from_directory_path(path).map_err(|()| {
            anyhow::anyhow!("checkout must be an absolute directory: {}", path.display())
        })?;
        Ok(Self { path, url })
    }

    fn package(&self, id: &str) -> String {
        id.strip_prefix("path+")
            .and_then(|url| url.strip_prefix(self.url.as_str().trim_end_matches('/')))
            .filter(|rest| rest.starts_with('/') || rest.starts_with('#'))
            .map_or_else(|| id.to_owned(), |rest| format!("workspace:{rest}"))
    }
}

impl Unit {
    fn root_target(&self) -> Option<GraphTarget> {
        if self.mode == CompileMode::Doctest {
            return None;
        }
        Some(GraphTarget {
            package: self.pkg_id.clone(),
            name: self.target["name"].as_str()?.to_owned(),
            kind: self.target["kind"]
                .as_array()?
                .first()?
                .as_str()?
                .to_owned(),
            is_test: self.mode == CompileMode::Test,
        })
    }
}

pub(super) fn graph_command(mut command: Command) -> Command {
    command
        .env("RUSTC_WRAPPER", "")
        .env("RUSTC_WORKSPACE_WRAPPER", "")
        .args(["--unit-graph", "-Z", "unstable-options"]);
    command
}

pub(super) fn cargo_test_command(lane: &ResolvedLane, root: &Path, cargo: &Path) -> Command {
    let mut command = Command::new(cargo);
    command.envs(&lane.env).current_dir(root).arg("test");
    if !matches!(&lane.runner, TestRunner::Cargo(cargo) if cargo.doc) {
        command.arg("--no-run");
    }
    command
}

/// Locates a pinned Cargo binary without changing the lane's native rustc.
///
/// # Errors
/// Returns an error with the Rustup diagnostics when the pin is unavailable.
pub fn pinned_cargo(toolchain: &str, environment: &BTreeMap<String, String>) -> Result<PathBuf> {
    let output = Command::new("rustup")
        .args(["which", "--toolchain", toolchain, "cargo"])
        .envs(environment)
        .output()
        .context("locate pinned graph Cargo")?;
    if !output.status.success() {
        return Err(ChildFailure::captured(
            "locate pinned graph Cargo".to_owned(),
            output.status.code(),
            String::from_utf8_lossy(&output.stderr).into_owned(),
        ));
    }
    let cargo = String::from_utf8(output.stdout).context("graph Cargo path is not UTF-8")?;
    Ok(PathBuf::from(cargo.trim()))
}

fn canonical(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let sorted: BTreeMap<_, _> = map.iter().map(|(k, v)| (k, canonical(v))).collect();
            json!(sorted)
        }
        Value::Array(items) => Value::Array(items.iter().map(canonical).collect()),
        other => other.clone(),
    }
}

fn artifact_key(
    package: &str,
    target: &Value,
    profile: &Value,
    features: &[String],
    test: bool,
) -> String {
    let features: BTreeSet<_> = features.iter().collect();
    canonical(&json!({
        "package": package,
        "target": {
            "name": target["name"], "kind": target["kind"],
            "crate_types": target["crate_types"], "src_path": target["src_path"],
            "edition": target["edition"],
        },
        "profile": {
            "opt_level": profile["opt_level"], "debuginfo": profile["debuginfo"],
            "debug_assertions": profile["debug_assertions"],
            "overflow_checks": profile["overflow_checks"], "test": test,
        },
        "features": features,
    }))
    .to_string()
}
