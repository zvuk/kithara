use std::{fs, path::Path, process::Command};

use anyhow::{Context, Result, ensure};
use cargo_metadata::{Package, TargetKind};
use kithara_devtools_context::{
    common::project::TestCommandConfig,
    markdown::{fenced_blocks, is_shell_doctest},
};
use tracing::info;

use crate::{NextestAction, build_scope, command::execute, resolve::ResolvedLane};

pub(super) fn run(
    test: &TestCommandConfig,
    root: &Path,
    lane: &ResolvedLane,
    caller: &[String],
) -> Result<()> {
    let mut lane = lane.clone();
    lane.cargo = build_scope::doc_cargo(&lane.cargo, caller)?;
    let (metadata, _) = build_scope::load_metadata(&lane, root, false)?;
    let packages = build_scope::doc_packages(&lane.cargo, &metadata)?;
    let rustdoc = packages
        .iter()
        .any(|pkg| pkg.targets.iter().any(|target| target.doctest));
    if rustdoc {
        let mut command = lane.command(NextestAction::Run, &[])?;
        execute(test, root, &lane.lane, &mut command)?;
    }
    let mut executed = 0;
    for package in packages {
        executed += run_package(test, root, &lane, package)?;
    }
    ensure!(
        rustdoc || executed > 0,
        "doc lane `{}` selected no documentation examples",
        lane.lane
    );
    Ok(())
}

fn run_package(
    test: &TestCommandConfig,
    root: &Path,
    lane: &ResolvedLane,
    package: &Package,
) -> Result<usize> {
    let directory = package
        .manifest_path
        .parent()
        .context("package has no directory")?;
    let path = directory.join(
        package
            .readme
            .as_deref()
            .map_or("README.md", |path| path.as_str()),
    );
    let binary_only = package
        .targets
        .iter()
        .any(|target| target.kind.contains(&TargetKind::Bin))
        && !package.targets.iter().any(|target| {
            target.kind.iter().any(|kind| {
                matches!(
                    kind,
                    TargetKind::Lib
                        | TargetKind::RLib
                        | TargetKind::DyLib
                        | TargetKind::CDyLib
                        | TargetKind::StaticLib
                        | TargetKind::ProcMacro
                )
            })
        });
    if !path.is_file() {
        ensure!(
            !binary_only,
            "{}: binary package `{}` has no README",
            path,
            package.name
        );
        return Ok(0);
    }
    let source = fs::read_to_string(&path).with_context(|| format!("read {path}"))?;
    let fences = fenced_blocks(&source);
    let examples: Vec<_> = fences
        .iter()
        .filter(|fence| is_shell_doctest(fence.info))
        .collect();
    ensure!(
        !binary_only || !examples.is_empty(),
        "{path}: binary package `{}` needs a shell doctest",
        package.name
    );
    for (index, example) in examples.iter().enumerate() {
        ensure!(
            example
                .body
                .lines()
                .any(|line| !line.trim().is_empty() && !line.trim_start().starts_with('#')),
            "{path}: empty shell doctest"
        );
        let language = example
            .info
            .split(|ch: char| ch == ',' || ch.is_whitespace())
            .next();
        ensure!(
            matches!(language, Some("sh" | "bash")),
            "{path}: shell doctests require sh or bash"
        );
        let mut command = Command::new("bash");
        command
            .args(["-euo", "pipefail", "-c", &example.body])
            .envs(&lane.env);
        let label = format!("{path} native example {}", index + 1);
        info!(readme = %path, example = index + 1, "running native documentation example");
        execute(test, root, &label, &mut command)?;
    }
    Ok(examples.len())
}
