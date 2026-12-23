use std::{
    collections::{BTreeSet, HashSet},
    fs,
    path::{Path, PathBuf},
    process::Command,
};

use anyhow::{Context, Result, bail, ensure};
use cargo_metadata::{Metadata, MetadataCommand, Package, Target, TargetKind};
use clap::{Parser, builder::NonEmptyStringValueParser};
use guppy::{CargoMetadata, PackageId};
use kithara_devtools_context::{
    common::project::{TestCargoOptions, TestCommandConfig, TestRunner},
    verdict::ChildFailure,
};
use nextest_filtering::{
    CompiledExpr, Filterset, FiltersetKind, FiltersetLeaf, KnownGroups, ParseContext,
};
use serde::Deserialize;
use toml::Value;

use super::features::{EnabledFeatures, enabled_features, project_features};
use crate::{
    request::TestRequest,
    resolve::{ResolvedLane, intersect, selects_packages, split_filters},
};

/// Scan supplied Rust target roots for declarations matching a configured platform.
pub type PlatformScan = fn(&[&Path], &str) -> Result<BTreeSet<PathBuf>>;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DocTestsMetadata {
    #[serde(default)]
    features: Vec<String>,
}

#[derive(Parser)]
#[command(no_binary_name = true, disable_help_flag = true)]
struct DocArgs {
    #[arg(short = 'p', long = "package", value_parser = NonEmptyStringValueParser::new())]
    packages: Vec<String>,
    #[arg(long, value_parser = NonEmptyStringValueParser::new())]
    exclude: Vec<String>,
    #[arg(long, conflicts_with = "packages")]
    workspace: bool,
    #[arg(long, value_parser = NonEmptyStringValueParser::new())]
    profile: Option<String>,
}

fn doc_cargo(cargo: &TestCargoOptions, caller: &[String]) -> Result<TestCargoOptions> {
    let args = DocArgs::try_parse_from(caller.iter().map(String::as_str))
        .context("invalid documentation arguments: use package selection or --profile")?;
    let mut cargo = cargo.clone();
    if args.workspace {
        cargo.workspace = true;
        cargo.packages.clear();
    } else if !args.packages.is_empty() && cargo.workspace {
        cargo.workspace = false;
        cargo.exclude.clear();
    }
    cargo.packages.extend(args.packages);
    cargo.exclude.extend(args.exclude);
    cargo.profile = cargo.profile.or(args.profile);
    ensure!(
        cargo.workspace || cargo.exclude.is_empty(),
        "--exclude requires a workspace documentation selection"
    );
    Ok(cargo)
}

fn apply_doc_test_metadata(
    mut lane: ResolvedLane,
    passthrough: &[String],
    root: &Path,
) -> Result<ResolvedLane> {
    let cargo = doc_cargo(&lane.cargo, passthrough)?;
    let (metadata, _) = load_metadata(&lane, root, false)?;
    let selected_packages = doc_packages(&cargo, &metadata)?;
    let selected_names: BTreeSet<String> = selected_packages
        .iter()
        .map(|pkg| pkg.name.to_string())
        .collect();
    let original_names: BTreeSet<String> = original_packages(&lane, &metadata)
        .iter()
        .map(|pkg| pkg.name.to_string())
        .collect();
    if selected_names != original_names {
        lane.features = project_features(
            &metadata,
            &selected_packages,
            &selected_names,
            &lane.features,
        );
    }

    let mut features: BTreeSet<String> = lane.features.iter().cloned().collect();
    for pkg in selected_packages {
        let Some(raw) = pkg.metadata.pointer("/kithara/doc-tests") else {
            continue;
        };
        let doc_tests: DocTestsMetadata =
            serde_json::from_value(raw.clone()).with_context(|| {
                format!(
                    "invalid [package.metadata.kithara.doc-tests] in `{}`",
                    pkg.name
                )
            })?;
        for feat in doc_tests.features {
            if !pkg.features.contains_key(&feat) {
                bail!(
                    "package `{}` [package.metadata.kithara.doc-tests] names unknown feature `{feat}`",
                    pkg.name
                );
            }
            features.insert(format!("{}/{feat}", pkg.name));
        }
    }
    lane.features = features.into_iter().collect();
    lane.cargo = cargo;
    Ok(lane)
}

pub(crate) fn doc_packages<'a>(
    cargo: &TestCargoOptions,
    metadata: &'a Metadata,
) -> Result<Vec<&'a Package>> {
    let packages = metadata.workspace_packages();
    for name in cargo.packages.iter().chain(&cargo.exclude) {
        ensure!(
            packages
                .iter()
                .any(|package| package.name.as_str() == name.as_str()),
            "doc lane received unknown workspace package `{name}`"
        );
    }
    Ok(packages
        .into_iter()
        .filter(|package| {
            let name = package.name.as_str();
            if cargo.workspace {
                !cargo.exclude.iter().any(|excluded| excluded == name)
            } else {
                cargo.packages.iter().any(|selected| selected == name)
            }
        })
        .collect())
}

/// Narrow a resolved nextest lane's Cargo package, target, and feature
/// selection to match its filterset and platform. Explicit Cargo selectors
/// continue to set the build scope when supplied.
pub(crate) fn narrow(
    mut lane: ResolvedLane,
    request: &TestRequest,
    test: &TestCommandConfig,
    root: &Path,
    scan_platform: PlatformScan,
) -> Result<ResolvedLane> {
    let nextest = match &lane.runner {
        TestRunner::Nextest(nextest) => nextest,
        TestRunner::Cargo(cargo) if cargo.doc => {
            return apply_doc_test_metadata(lane, &request.passthrough, root);
        }
        TestRunner::Cargo(_) => return Ok(lane),
    };
    if request.execution_only || (request.narrow.is_none() && request.platform.is_none()) {
        return Ok(lane);
    }
    let caller_packages = selects_packages(&request.passthrough);
    let caller_targets = selects_targets(&request.passthrough);
    if caller_packages || caller_targets {
        return Ok(lane);
    }

    let (_, caller_filters) = split_filters(&request.passthrough)?;
    let filter_expr = nextest
        .filter
        .as_deref()
        .map(|expr| intersect(expr, &caller_filters));
    let with_deps = filter_expr.as_deref().is_some_and(Filterset::needs_deps);
    let (metadata, raw_json) = load_metadata(&lane, root, with_deps)?;
    let orig_packages = original_packages(&lane, &metadata);
    let enabled = enabled_features(
        &metadata,
        &orig_packages,
        &lane.features,
        &request.passthrough,
    );
    let (all_active, inactive_targets) = collect_targets(&lane, &orig_packages, &enabled);
    let mut selected = all_active.clone();

    if let Some(expr) = filter_expr.as_deref() {
        selected = filter_by_nextest(selected, expr, &raw_json, root, &test.nextest_config)?;
    }
    if let Some(platform) = &request.platform {
        selected = filter_by_platform(selected, platform, scan_platform)?;
    }
    if selected.is_empty() {
        bail_empty_selection(&lane.lane, request.platform.as_deref())?;
    }

    let selected_pkgs: BTreeSet<String> = selected
        .iter()
        .map(|target| target.package.clone())
        .collect();
    let orig_pkg_names: BTreeSet<String> = orig_packages
        .iter()
        .map(|package| package.name.to_string())
        .collect();

    if selected_pkgs != orig_pkg_names {
        lane.cargo.workspace = false;
        lane.cargo.exclude.clear();
        lane.cargo.packages = selected_pkgs.iter().cloned().collect();
        lane.features = project_features(&metadata, &orig_packages, &selected_pkgs, &lane.features);
    }
    apply_target_narrowing(
        &mut lane,
        &all_active,
        &selected,
        &selected_pkgs,
        &inactive_targets,
    )?;
    Ok(lane)
}

fn filter_by_nextest(
    mut candidates: Vec<CandidateTarget>,
    expr: &str,
    raw_json: &str,
    root: &Path,
    nextest_config: &str,
) -> Result<Vec<CandidateTarget>> {
    let graph = CargoMetadata::parse_json(raw_json)
        .context("parse Cargo metadata for filterset narrowing")?
        .build_graph()
        .context("build package graph for filterset narrowing")?;
    let custom_groups = nextest_custom_groups(root, nextest_config);
    let filterset = Filterset::parse(
        expr.to_owned(),
        &ParseContext::new(&graph),
        FiltersetKind::Test,
        &KnownGroups::Known { custom_groups },
    )
    .map_err(|errors| {
        let reasons = errors
            .errors
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("; ");
        anyhow::anyhow!("filterset `{expr}` is not accepted by nextest: {reasons}")
    })?;
    candidates.retain(|target| eval_binary(&filterset.compiled, target) != Some(false));
    Ok(candidates)
}

fn filter_by_platform(
    mut candidates: Vec<CandidateTarget>,
    platform: &str,
    scan_platform: PlatformScan,
) -> Result<Vec<CandidateTarget>> {
    let roots: Vec<_> = candidates
        .iter()
        .map(|target| target.src_path.as_path())
        .collect();
    let matching = scan_platform(&roots, platform)?;
    candidates.retain(|target| matching.contains(&target.src_path));
    Ok(candidates)
}

fn bail_empty_selection(lane: &str, platform: Option<&str>) -> Result<()> {
    if let Some(platform) = platform {
        bail!("test lane `{lane}` matches no test targets for platform `{platform}`");
    }
    bail!("test lane `{lane}` matches no test targets for the requested selection");
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum CandidateKind {
    Lib { is_proc_macro: bool },
    Test,
    Bin,
}

impl CandidateKind {
    const fn nextest_kind(self) -> &'static str {
        match self {
            Self::Lib {
                is_proc_macro: true,
            } => "proc-macro",
            Self::Lib {
                is_proc_macro: false,
            } => "lib",
            Self::Test => "test",
            Self::Bin => "bin",
        }
    }
}

#[derive(Clone, Debug)]
struct CandidateTarget {
    kind: CandidateKind,
    package_id: PackageId,
    src_path: PathBuf,
    binary_id: String,
    name: String,
    package: String,
}

fn selects_targets(args: &[String]) -> bool {
    args.iter().any(|arg| {
        matches!(
            arg.as_str(),
            "--lib"
                | "--bin"
                | "--bins"
                | "--test"
                | "--tests"
                | "--example"
                | "--examples"
                | "--bench"
                | "--benches"
                | "--all-targets"
        ) || arg.starts_with("--bin=")
            || arg.starts_with("--test=")
            || arg.starts_with("--example=")
            || arg.starts_with("--bench=")
    })
}

pub(crate) fn load_metadata(
    lane: &ResolvedLane,
    root: &Path,
    with_deps: bool,
) -> Result<(Metadata, String)> {
    let mut command = match lane.env.get("CARGO") {
        Some(cargo) => Command::new(cargo),
        None => Command::new(
            which::which(MetadataCommand::new().cargo_command().get_program())
                .context("resolve Cargo for build narrowing")?,
        ),
    };
    command
        .envs(&lane.env)
        .current_dir(root)
        .args(["metadata", "--format-version=1"]);
    if !with_deps {
        command.arg("--no-deps");
    }
    let output = command
        .output()
        .context("resolve workspace Cargo metadata for build narrowing")?;
    if !output.status.success() {
        return Err(ChildFailure::captured(
            "resolve workspace Cargo metadata for build narrowing".to_owned(),
            output.status.code(),
            String::from_utf8_lossy(&output.stderr).into_owned(),
        ));
    }
    let raw = String::from_utf8(output.stdout).context("Cargo metadata output is not UTF-8")?;
    let metadata: Metadata =
        serde_json::from_str(&raw).context("parse Cargo metadata for build narrowing")?;
    Ok((metadata, raw))
}

fn original_packages<'a>(lane: &ResolvedLane, metadata: &'a Metadata) -> Vec<&'a Package> {
    metadata
        .workspace_packages()
        .into_iter()
        .filter(|package| {
            let name = package.name.as_str();
            if lane.cargo.workspace {
                !lane.cargo.exclude.iter().any(|excluded| excluded == name)
            } else {
                lane.cargo.packages.iter().any(|selected| selected == name)
            }
        })
        .collect()
}

fn collect_targets(
    lane: &ResolvedLane,
    packages: &[&Package],
    enabled: &EnabledFeatures,
) -> (Vec<CandidateTarget>, Vec<CandidateTarget>) {
    let explicit_targets =
        lane.cargo.lib || !lane.cargo.bins.is_empty() || !lane.cargo.tests.is_empty();
    let mut active = Vec::new();
    let mut inactive = Vec::new();

    for package in packages {
        for target in &package.targets {
            let Some(kind) = classify_target(target) else {
                continue;
            };
            if !target.test || (explicit_targets && !matches_explicit_target(lane, kind, target)) {
                continue;
            }
            let satisfied = target
                .required_features
                .iter()
                .all(|req| enabled.has(package.name.as_str(), req));
            if !satisfied {
                inactive.push(candidate_target(package, target, kind));
                continue;
            }
            active.push(candidate_target(package, target, kind));
        }
    }
    (active, inactive)
}

fn matches_explicit_target(lane: &ResolvedLane, kind: CandidateKind, target: &Target) -> bool {
    match kind {
        CandidateKind::Lib { .. } => lane.cargo.lib,
        CandidateKind::Test => lane.cargo.tests.iter().any(|name| name == &target.name),
        CandidateKind::Bin => lane.cargo.bins.iter().any(|name| name == &target.name),
    }
}

fn candidate_target(package: &Package, target: &Target, kind: CandidateKind) -> CandidateTarget {
    let binary_id = match kind {
        CandidateKind::Lib { .. } => package.name.to_string(),
        CandidateKind::Test => format!("{}::{}", package.name, target.name),
        CandidateKind::Bin => format!("{}::bin/{}", package.name, target.name),
    };
    CandidateTarget {
        binary_id,
        kind,
        package_id: PackageId::new(package.id.repr.clone()),
        src_path: target.src_path.as_std_path().to_path_buf(),
        package: package.name.to_string(),
        name: target.name.clone(),
    }
}

fn classify_target(target: &Target) -> Option<CandidateKind> {
    if target.kind.contains(&TargetKind::Test) {
        return Some(CandidateKind::Test);
    }
    if target.kind.contains(&TargetKind::Bin) {
        return Some(CandidateKind::Bin);
    }
    if target.kind.contains(&TargetKind::ProcMacro) {
        return Some(CandidateKind::Lib {
            is_proc_macro: true,
        });
    }
    if target.kind.iter().any(|kind| {
        matches!(
            kind,
            TargetKind::Lib
                | TargetKind::RLib
                | TargetKind::DyLib
                | TargetKind::CDyLib
                | TargetKind::StaticLib
        )
    }) {
        return Some(CandidateKind::Lib {
            is_proc_macro: false,
        });
    }
    None
}

/// Cargo applies each named target to every selected package, including
/// targets whose required features are disabled.
fn apply_target_narrowing(
    lane: &mut ResolvedLane,
    all_active: &[CandidateTarget],
    selected: &[CandidateTarget],
    selected_pkgs: &BTreeSet<String>,
    inactive_targets: &[CandidateTarget],
) -> Result<()> {
    let active_in_selected = all_active
        .iter()
        .filter(|target| selected_pkgs.contains(&target.package))
        .count();
    if selected.len() == active_in_selected {
        return Ok(());
    }
    let want_lib = selected
        .iter()
        .any(|target| matches!(target.kind, CandidateKind::Lib { .. }));
    let want_bins: BTreeSet<String> = selected
        .iter()
        .filter(|target| target.kind == CandidateKind::Bin)
        .map(|target| target.name.clone())
        .collect();
    let want_tests: BTreeSet<String> = selected
        .iter()
        .filter(|target| target.kind == CandidateKind::Test)
        .map(|target| target.name.clone())
        .collect();

    for target in inactive_targets {
        if selected_pkgs.contains(&target.package)
            && match target.kind {
                CandidateKind::Lib { .. } => want_lib,
                CandidateKind::Test => want_tests.contains(&target.name),
                CandidateKind::Bin => want_bins.contains(&target.name),
            }
        {
            bail!(
                "test lane `{}` cannot narrow its build: --{} `{}` also selects inactive {} target `{}`",
                lane.lane,
                target.kind.nextest_kind(),
                target.name,
                target.kind.nextest_kind(),
                target.binary_id,
            );
        }
    }

    lane.cargo.lib = want_lib;
    lane.cargo.bins = want_bins.into_iter().collect();
    lane.cargo.tests = want_tests.into_iter().collect();
    Ok(())
}

fn nextest_custom_groups(root: &Path, config_rel: &str) -> HashSet<String> {
    let Ok(text) = fs::read_to_string(root.join(config_rel)) else {
        return HashSet::new();
    };
    let Ok(table) = text.parse::<toml::Table>() else {
        return HashSet::new();
    };
    table
        .get("test-groups")
        .and_then(Value::as_table)
        .map(|groups| groups.keys().cloned().collect())
        .unwrap_or_default()
}

fn eval_binary(expr: &CompiledExpr, target: &CandidateTarget) -> Option<bool> {
    match expr {
        CompiledExpr::Not(inner) => eval_binary(inner, target).map(|value| !value),
        CompiledExpr::Union(lhs, rhs) => match (eval_binary(lhs, target), eval_binary(rhs, target))
        {
            (Some(true), _) | (_, Some(true)) => Some(true),
            (Some(false), Some(false)) => Some(false),
            _ => None,
        },
        CompiledExpr::Intersection(lhs, rhs) => {
            match (eval_binary(lhs, target), eval_binary(rhs, target)) {
                (Some(false), _) | (_, Some(false)) => Some(false),
                (Some(true), Some(true)) => Some(true),
                _ => None,
            }
        }
        CompiledExpr::Set(leaf) => match leaf {
            FiltersetLeaf::All => Some(true),
            FiltersetLeaf::None => Some(false),
            FiltersetLeaf::Packages(packages) => Some(packages.contains(&target.package_id)),
            FiltersetLeaf::Binary(matcher, _) => Some(matcher.is_match(&target.name)),
            FiltersetLeaf::BinaryId(matcher, _) => Some(matcher.is_match(&target.binary_id)),
            FiltersetLeaf::Kind(matcher, _) => Some(matcher.is_match(target.kind.nextest_kind())),
            FiltersetLeaf::Default
            | FiltersetLeaf::Test(_, _)
            | FiltersetLeaf::Group(_, _)
            | FiltersetLeaf::Platform(_, _) => None,
        },
    }
}
