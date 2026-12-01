use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
    process::Command,
};

use anyhow::{Context, Result, ensure};
use cargo_metadata::MetadataCommand;
use kithara_devtools::test::{GraphTarget, UnitGraph};

use super::{
    attribution::{Inputs, Workspace},
    catalog::Entry,
};

pub(super) fn workspace(root: &Path, cargo: &Path, toolchain: &str) -> Result<Workspace> {
    let metadata = MetadataCommand::new()
        .cargo_path(cargo)
        .current_dir(root)
        .env("RUSTUP_TOOLCHAIN", toolchain)
        .env("RUSTC_WRAPPER", "")
        .env("RUSTC_WORKSPACE_WRAPPER", "")
        .no_deps()
        .other_options(vec!["--locked".to_owned()])
        .exec()
        .context("read affected workspace metadata")?;
    Workspace::new(&metadata)
}

pub(super) fn runner(root: &Path, cargo: &Path, toolchain: &str) -> Result<UnitGraph> {
    let mut command = Command::new(cargo);
    command
        .current_dir(root)
        .env("RUSTUP_TOOLCHAIN", toolchain)
        .env("RUSTC_WRAPPER", "")
        .env("RUSTC_WORKSPACE_WRAPPER", "")
        .args([
            "build",
            "--locked",
            "-p",
            env!("CARGO_PKG_NAME"),
            "--bin",
            env!("CARGO_BIN_NAME"),
            "--unit-graph",
            "-Z",
            "unstable-options",
        ]);
    let graph = UnitGraph::from_command(command)?;
    let targets = graph.targets();
    ensure!(
        targets.len() == 1
            && targets.first().is_some_and(|target| {
                target.name == env!("CARGO_BIN_NAME") && target.kind == "bin" && !target.is_test
            }),
        "Cargo unit graph has no single xtask binary root"
    );
    Ok(graph)
}

pub(super) fn runner_source(graph: &UnitGraph, inputs: &Inputs) -> Option<String> {
    let environment = BTreeMap::new();
    let mut path = None;
    let affected = graph.affected_targets(|_, source, _| {
        let matched = inputs.compiled(source, &environment);
        if let Some(matched) = matched {
            path.get_or_insert_with(|| matched.to_owned());
        }
        matched.is_some()
    });
    path.filter(|_| !affected.is_empty())
}

pub(super) fn affected_tests(
    graph: &UnitGraph,
    workspace: &Workspace,
    inputs: &Inputs,
    environment: &BTreeMap<String, String>,
) -> (BTreeSet<GraphTarget>, Option<String>) {
    let mut reason = None;
    let targets = graph.affected_targets(|package, source, _| {
        let matched = inputs.unit(workspace.name(package), source, environment);
        if let Some(path) = matched {
            reason.get_or_insert_with(|| path.to_owned());
        }
        matched.is_some()
    });
    (targets, reason)
}

pub(super) fn configurations(
    root: &Path,
    cargo: &Path,
    catalog: &BTreeMap<String, Entry>,
    workspace: &mut Workspace,
) -> Result<BTreeMap<String, UnitGraph>> {
    let mut graphs = BTreeMap::new();
    for (name, entry) in catalog {
        if let Some(query) = entry
            .test
            .as_ref()
            .filter(|_| entry.native_graph_reason.is_none())
        {
            let graph = query.graph(root, cargo, &[])?;
            workspace.index_graph(&graph, &query.lane().env)?;
            graphs.insert(name.clone(), graph);
        }
    }
    Ok(graphs)
}
