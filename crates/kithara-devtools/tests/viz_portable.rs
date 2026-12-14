#![cfg(feature = "viz")]

use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
    sync::{Mutex, MutexGuard, OnceLock, PoisonError},
};

use clap::{FromArgMatches, Subcommand};
use kithara_devtools::{CoreCommand, Ctx};
use tempfile::tempdir;

fn package_root() -> PathBuf {
    PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").expect("Cargo test package directory"))
}

fn runtime_scenario_guard() -> MutexGuard<'static, ()> {
    static GUARD: OnceLock<Mutex<()>> = OnceLock::new();
    GUARD
        .get_or_init(|| Mutex::new(()))
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
}

fn prepare_runtime_test(root: &Path, package: &str) {
    let output = Command::new("cargo")
        .args(["test", "-p", package, "--test", "architecture", "--no-run"])
        .current_dir(root)
        .output()
        .expect("compile runtime fixture");
    assert!(
        output.status.success(),
        "runtime fixture {package}: {}\n{}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
}

fn architecture_output_dir(root: &Path) -> PathBuf {
    let dir = single_subdir(&root.join("target/architecture"));
    let name = dir
        .file_name()
        .expect("dir name")
        .to_string_lossy()
        .into_owned();
    assert!(
        name.starts_with("unversioned-"),
        "expected unversioned source identity dir, got {name}"
    );
    let manifest: serde_json::Value = serde_json::from_slice(
        &fs::read(dir.join("manifest.json")).expect("read architecture manifest"),
    )
    .expect("parse architecture manifest JSON");
    assert_eq!(manifest["revision"], name);
    assert_eq!(manifest["source_identity"]["provenance"], "unversioned");
    assert_eq!(manifest["source_identity"]["directory"], name);
    dir
}

fn single_subdir(base: &Path) -> PathBuf {
    let entries: Vec<PathBuf> = fs::read_dir(base)
        .expect("read artifact base directory")
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.is_dir())
        .collect();
    assert_eq!(
        entries.len(),
        1,
        "expected a single source-identity dir under {}, got {entries:?}",
        base.display()
    );
    entries.into_iter().next().expect("single dir")
}

fn copy_tree(source: &Path, target: &Path) {
    fs::create_dir_all(target).expect("create fixture directory");
    for entry in fs::read_dir(source).expect("read fixture directory") {
        let entry = entry.expect("fixture entry");
        let destination = target.join(entry.file_name());
        if entry.file_type().expect("fixture type").is_dir() {
            copy_tree(&entry.path(), &destination);
        } else {
            fs::copy(entry.path(), destination).expect("copy fixture file");
        }
    }
}

fn viz_command(runtime: &str) -> CoreCommand {
    let command = CoreCommand::augment_subcommands(clap::Command::new("xtask"));
    let matches = command
        .try_get_matches_from([
            "xtask",
            "viz",
            "--crate",
            "flow",
            "--lod",
            "3",
            "--semantic",
            "off",
            "--runtime",
            runtime,
        ])
        .expect("parse viz command");
    CoreCommand::from_arg_matches(&matches).expect("build viz command")
}

fn selected_scenario_command(name: &str) -> CoreCommand {
    let command = CoreCommand::augment_subcommands(clap::Command::new("xtask"));
    let matches = command
        .try_get_matches_from([
            "xtask",
            "viz",
            "--crate",
            "flow",
            "--lod",
            "3",
            "--semantic",
            "off",
            "--scenario",
            name,
        ])
        .expect("parse selected scenario command");
    CoreCommand::from_arg_matches(&matches).expect("build selected scenario command")
}

fn workspace_lod_command(lod: &str) -> CoreCommand {
    workspace_lod_command_with_runtime(lod, "off")
}

fn workspace_lod_command_with_runtime(lod: &str, runtime: &str) -> CoreCommand {
    let command = CoreCommand::augment_subcommands(clap::Command::new("xtask"));
    let matches = command
        .try_get_matches_from([
            "xtask",
            "viz",
            "--lod",
            lod,
            "--semantic",
            "off",
            "--runtime",
            runtime,
        ])
        .expect("parse workspace LOD command");
    CoreCommand::from_arg_matches(&matches).expect("build workspace LOD command")
}

fn filtered_workspace_command() -> CoreCommand {
    let command = CoreCommand::augment_subcommands(clap::Command::new("xtask"));
    let matches = command
        .try_get_matches_from([
            "xtask",
            "viz",
            "--lod",
            "1",
            "--semantic",
            "off",
            "--runtime",
            "off",
            "--exclude-crate",
            "unrelated",
            "--exclude-module",
            "flow::runtime",
        ])
        .expect("parse filtered workspace command");
    CoreCommand::from_arg_matches(&matches).expect("build filtered workspace command")
}

fn crate_lod_command(package: &str, lod: &str) -> CoreCommand {
    let command = CoreCommand::augment_subcommands(clap::Command::new("xtask"));
    let matches = command
        .try_get_matches_from([
            "xtask",
            "viz",
            "--crate",
            package,
            "--lod",
            lod,
            "--semantic",
            "off",
            "--runtime",
            "off",
        ])
        .expect("parse crate LOD command");
    CoreCommand::from_arg_matches(&matches).expect("build crate LOD command")
}

fn auto_lod_command(scope: &[&str]) -> CoreCommand {
    let command = CoreCommand::augment_subcommands(clap::Command::new("xtask"));
    let mut arguments = vec!["xtask", "viz", "--semantic", "off", "--runtime", "off"];
    arguments.extend_from_slice(scope);
    let matches = command
        .try_get_matches_from(arguments)
        .expect("parse automatic LOD command");
    CoreCommand::from_arg_matches(&matches).expect("build automatic LOD command")
}

#[test]
fn workspace_lod_zero_shows_every_crate_without_internal_nodes() {
    let temp = tempdir().expect("tempdir");
    let fixture = package_root().join("tests/fixtures/architecture-workspace");
    copy_tree(&fixture, temp.path());
    let manifest = temp.path().join("Cargo.toml");
    let ctx = Ctx::load_from_manifest(&manifest).expect("load fixture context");

    kithara_devtools::run(&workspace_lod_command("0"), &ctx).expect("workspace LOD 0 run");

    let output = architecture_output_dir(temp.path()).join("architecture.md");
    let document = fs::read_to_string(&output).expect("architecture document");
    let crate_document = fs::read_to_string(
        output
            .parent()
            .expect("architecture output")
            .join("crates/flow")
            .with_extension("md"),
    )
    .expect("flow crate document");
    let manifest: serde_json::Value = serde_json::from_slice(
        &fs::read(output.with_file_name("manifest.json")).expect("manifest"),
    )
    .expect("manifest JSON");
    let projection: serde_json::Value = serde_json::from_slice(
        &fs::read(output.with_file_name("projection.json")).expect("projection"),
    )
    .expect("projection JSON");
    assert!(document.contains("consumer"));
    assert!(document.contains("conditional"));
    assert!(document.contains("flow"));
    assert!(document.contains("support"));
    assert!(document.contains("unrelated"));
    assert!(document.contains("depends on"));
    assert!(!crate_document.contains("depends on"));
    assert!(!crate_document.contains("[\"consumer\"]"));
    assert!(!document.contains("[\"start\"]"));
    assert!(!document.contains("[\"worker\"]"));
    assert!(!document.contains("Arc&lt;"));
    assert_eq!(manifest["lod"], 0);
    assert_eq!(manifest["hidden_nodes"], 0);
    assert!(
        projection["edges"]
            .as_array()
            .expect("projection edges")
            .iter()
            .any(|edge| {
                edge["source"]["package"] == "flow"
                    && edge["target"]["package"] == "conditional"
                    && edge["style"] == "conditional"
            })
    );
}

#[test]
fn focused_crate_hides_workspace_dependencies_and_incoming_neighbors() {
    let temp = tempdir().expect("tempdir");
    let fixture = package_root().join("tests/fixtures/architecture-workspace");
    copy_tree(&fixture, temp.path());
    let manifest = temp.path().join("Cargo.toml");
    let ctx = Ctx::load_from_manifest(&manifest).expect("load fixture context");

    kithara_devtools::run(&crate_lod_command("flow", "1"), &ctx).expect("crate LOD 1 run");

    let output = architecture_output_dir(temp.path()).join("architecture.md");
    let document = fs::read_to_string(&output).expect("architecture document");
    let projection: serde_json::Value = serde_json::from_slice(
        &fs::read(output.with_file_name("projection.json")).expect("projection"),
    )
    .expect("projection JSON");
    let metrics: serde_json::Value =
        serde_json::from_slice(&fs::read(output.with_file_name("metrics.json")).expect("metrics"))
            .expect("metrics JSON");

    assert!(!document.contains("depends on"));
    assert!(!document.contains("[\"consumer\"]"));
    assert!(
        projection["nodes"]
            .as_array()
            .expect("projection nodes")
            .iter()
            .all(|node| node["id"]["package"] != "consumer")
    );
    assert!(
        projection["edges"]
            .as_array()
            .expect("projection edges")
            .iter()
            .all(|edge| edge["kind"] != "depends_on")
    );
    assert_eq!(metrics["including_candidates"]["incoming_relations"], 0);
}

#[test]
fn workspace_filters_remove_crates_modules_edges_and_report_findings() {
    let temp = tempdir().expect("tempdir");
    let fixture = package_root().join("tests/fixtures/architecture-workspace");
    copy_tree(&fixture, temp.path());
    let manifest_path = temp.path().join("Cargo.toml");
    let ctx = Ctx::load_from_manifest(&manifest_path).expect("load fixture context");

    kithara_devtools::run(&filtered_workspace_command(), &ctx).expect("filtered workspace run");

    let output = architecture_output_dir(temp.path()).join("architecture.md");
    let document = fs::read_to_string(&output).expect("architecture document");
    let manifest: serde_json::Value = serde_json::from_slice(
        &fs::read(output.with_file_name("manifest.json")).expect("manifest"),
    )
    .expect("manifest JSON");
    let projection: serde_json::Value = serde_json::from_slice(
        &fs::read(output.with_file_name("projection.json")).expect("projection"),
    )
    .expect("projection JSON");
    let metrics: serde_json::Value =
        serde_json::from_slice(&fs::read(output.with_file_name("metrics.json")).expect("metrics"))
            .expect("metrics JSON");
    let graph: serde_json::Value =
        serde_json::from_slice(&fs::read(output.with_file_name("graph.json")).expect("graph"))
            .expect("graph JSON");

    assert!(!document.contains("unrelated"));
    assert!(!document.contains("[\"runtime\"]"));
    assert!(
        projection["nodes"]
            .as_array()
            .expect("projection nodes")
            .iter()
            .all(|node| {
                node["id"]["package"] != "unrelated" && node["id"]["module"] != "runtime"
            })
    );
    assert!(
        projection["edges"]
            .as_array()
            .expect("projection edges")
            .iter()
            .all(|edge| {
                edge["source"]["package"] != "unrelated"
                    && edge["target"]["package"] != "unrelated"
                    && edge["source"]["module"] != "runtime"
                    && edge["target"]["module"] != "runtime"
            })
    );
    assert_eq!(manifest["schema_version"], 5);
    assert_eq!(manifest["lod"], 1);
    assert_eq!(
        manifest["filters"]["exclude_crates"],
        serde_json::json!(["unrelated"])
    );
    assert_eq!(
        manifest["filters"]["exclude_modules"],
        serde_json::json!(["flow::runtime"])
    );
    assert!(
        manifest["filters"]["excluded_nodes"]
            .as_u64()
            .is_some_and(|count| count > 0)
    );
    assert!(
        manifest["filters"]["excluded_edges"]
            .as_u64()
            .is_some_and(|count| count > 0)
    );
    assert!(metrics["contours"].as_object().is_some_and(|contours| {
        contours
            .keys()
            .all(|path| !path.contains("unrelated") && !path.contains("flow/runtime"))
    }));
    assert!(graph["nodes"].as_array().is_some_and(|nodes| {
        nodes
            .iter()
            .any(|node| node["id"]["package"] == "unrelated")
    }));
}

#[test]
fn exclusion_filters_reject_invalid_or_empty_scope() {
    let temp = tempdir().expect("tempdir");
    let fixture = package_root().join("tests/fixtures/architecture-workspace");
    copy_tree(&fixture, temp.path());
    let manifest_path = temp.path().join("Cargo.toml");
    let ctx = Ctx::load_from_manifest(&manifest_path).expect("load fixture context");

    let selected = kithara_devtools::run(
        &auto_lod_command(&["--crate", "flow", "--exclude-crate", "flow"]),
        &ctx,
    )
    .expect_err("selected excluded crate");
    assert!(selected.to_string().contains("selected workspace package"));

    let selected_module = kithara_devtools::run(
        &auto_lod_command(&[
            "--crate",
            "flow",
            "--module",
            "runtime",
            "--exclude-module",
            "flow::runtime",
        ]),
        &ctx,
    )
    .expect_err("selected excluded module");
    assert!(
        selected_module
            .to_string()
            .contains("selected module scope")
    );

    let unknown = kithara_devtools::run(&auto_lod_command(&["--exclude-crate", "missing"]), &ctx)
        .expect_err("unknown exact excluded crate");
    assert!(
        unknown
            .to_string()
            .contains("workspace package not found for --exclude-crate")
    );

    let empty = kithara_devtools::run(&auto_lod_command(&["--exclude-crate", "*"]), &ctx)
        .expect_err("empty projection");
    assert!(empty.to_string().contains("removed every node"));
}

#[test]
fn automatic_lod_follows_workspace_crate_and_module_scope() {
    let temp = tempdir().expect("tempdir");
    let fixture = package_root().join("tests/fixtures/architecture-workspace");
    copy_tree(&fixture, temp.path());
    let manifest_path = temp.path().join("Cargo.toml");
    let ctx = Ctx::load_from_manifest(&manifest_path).expect("load fixture context");

    for (scope, expected) in [
        (&[][..], 0),
        (&["--crate", "flow"][..], 1),
        (&["--crate", "flow", "--module", "runtime"][..], 2),
    ] {
        kithara_devtools::run(&auto_lod_command(scope), &ctx).expect("automatic LOD run");
        let output = architecture_output_dir(temp.path()).join("manifest.json");
        let manifest: serde_json::Value =
            serde_json::from_slice(&fs::read(&output).expect("manifest")).expect("manifest JSON");
        assert_eq!(manifest["lod"], expected);
    }
}

#[test]
fn crate_lod_one_contracts_modules_into_subsystems() {
    let temp = tempdir().expect("tempdir");
    let fixture = package_root().join("tests/fixtures/architecture-workspace");
    copy_tree(&fixture, temp.path());
    let manifest = temp.path().join("Cargo.toml");
    let ctx = Ctx::load_from_manifest(&manifest).expect("load fixture context");

    kithara_devtools::run(&crate_lod_command("flow", "1"), &ctx).expect("crate LOD 1 run");

    let output = architecture_output_dir(temp.path()).join("architecture.md");
    let projection: serde_json::Value = serde_json::from_slice(
        &fs::read(output.with_file_name("projection.json")).expect("projection"),
    )
    .expect("projection JSON");
    let modules = projection["nodes"]
        .as_array()
        .expect("projection nodes")
        .iter()
        .filter(|node| node["id"]["package"] == "flow" && node["kind"] == "module")
        .map(|node| node["id"]["module"].as_str().expect("module"))
        .collect::<Vec<_>>();

    assert_eq!(modules, ["crate", "runtime"]);
    let manifest: serde_json::Value = serde_json::from_slice(
        &fs::read(output.with_file_name("manifest.json")).expect("manifest"),
    )
    .expect("manifest JSON");
    let metrics: serde_json::Value =
        serde_json::from_slice(&fs::read(output.with_file_name("metrics.json")).expect("metrics"))
            .expect("metrics JSON");
    let subsystem = manifest["partition"]["pages"]
        .as_array()
        .expect("subsystem pages")
        .iter()
        .find(|page| page["label"] == "flow::runtime")
        .expect("runtime subsystem page");
    let subsystem_document = fs::read_to_string(
        output
            .parent()
            .expect("architecture output")
            .join(subsystem["file"].as_str().expect("subsystem page file")),
    )
    .expect("subsystem document");
    assert!(subsystem_document.contains("## Architectural complexity"));
    assert!(subsystem_document.contains("### Metric findings"));
    assert_eq!(metrics["confirmed"]["incoming_relations"], 0);
    assert_eq!(metrics["confirmed"]["outgoing_relations"], 0);
}

#[test]
fn workspace_metrics_are_explainable_and_machine_readable() {
    let temp = tempdir().expect("tempdir");
    let fixture = package_root().join("tests/fixtures/architecture-workspace");
    copy_tree(&fixture, temp.path());
    let manifest = temp.path().join("Cargo.toml");
    let ctx = Ctx::load_from_manifest(&manifest).expect("load fixture context");

    kithara_devtools::run(&workspace_lod_command("0"), &ctx).expect("workspace metrics run");

    let output = architecture_output_dir(temp.path()).join("metrics.json");
    let metrics: serde_json::Value =
        serde_json::from_slice(&fs::read(output).expect("metrics")).expect("metrics JSON");
    let contours: serde_json::Value = serde_json::from_slice(
        &fs::read(architecture_output_dir(temp.path()).join("contours.json")).expect("contours"),
    )
    .expect("contours JSON");
    let manifest: serde_json::Value = serde_json::from_slice(
        &fs::read(architecture_output_dir(temp.path()).join("manifest.json")).expect("manifest"),
    )
    .expect("manifest JSON");

    assert_eq!(metrics["schema_version"], 1);
    assert_eq!(metrics["scope"]["kind"], "workspace");
    assert_eq!(metrics["confirmed"]["node_count"], 6);
    assert!(
        metrics["confirmed"]["propagation_cost"]
            .as_f64()
            .is_some_and(|value| value > 0.0)
    );
    assert!(
        metrics["architecture_complexity_index"]
            .as_f64()
            .is_some_and(|value| (0.0..=100.0).contains(&value))
    );
    assert!(
        metrics["including_candidates_complexity_index"]
            .as_f64()
            .is_some_and(|value| (0.0..=100.0).contains(&value))
    );
    assert!(
        metrics["contributions"]
            .as_object()
            .is_some_and(|contributions| !contributions.is_empty())
    );
    assert_eq!(contours["schema_version"], 1);
    assert!(
        contours["contours"]
            .as_array()
            .is_some_and(|records| records.iter().any(|record| {
                record["id"]["package"] == "flow"
                    && record["id"]["module"] == "runtime"
                    && record["parent"]["module"] == "crate"
            }))
    );
    assert_eq!(manifest["partition"]["state"], "hierarchical");
    assert_eq!(manifest["files"]["workspace_mermaid"], "workspace.mmd");
    assert!(
        architecture_output_dir(temp.path())
            .join("workspace.mmd")
            .is_file()
    );
    assert!(
        architecture_output_dir(temp.path())
            .join("crates/flow.mmd")
            .is_file()
    );
    let pages = manifest["partition"]["pages"]
        .as_array()
        .expect("hierarchical pages");
    assert!(pages.iter().any(|page| page["label"] == "flow"));
    let contour_metrics = metrics["contours"].as_object().expect("contour metrics");
    assert!(contour_metrics.contains_key("crates/flow"));
}

#[test]
fn crate_lod_two_groups_methods_into_architectural_abstractions() {
    let temp = tempdir().expect("tempdir");
    let fixture = package_root().join("tests/fixtures/architecture-workspace");
    copy_tree(&fixture, temp.path());
    let manifest = temp.path().join("Cargo.toml");
    let ctx = Ctx::load_from_manifest(&manifest).expect("load fixture context");

    kithara_devtools::run(&crate_lod_command("flow", "2"), &ctx).expect("crate LOD 2 run");

    let output = architecture_output_dir(temp.path()).join("architecture.md");
    let document = fs::read_to_string(&output).expect("architecture document");
    let manifest: serde_json::Value = serde_json::from_slice(
        &fs::read(output.with_file_name("manifest.json")).expect("manifest"),
    )
    .expect("manifest JSON");
    let projection: serde_json::Value = serde_json::from_slice(
        &fs::read(output.with_file_name("projection.json")).expect("projection"),
    )
    .expect("projection JSON");

    assert!(document.contains("[\"Primary\"]"));
    assert!(document.contains("[\"Work\"]"));
    assert!(document.contains("[\"runtime functions\"]"));
    assert!(document.contains("implements"));
    assert!(document.contains("|calls|"));
    assert!(!document.contains("[\"FixtureOnly\"]"));
    assert!(!document.contains("[\"InlineNoise\"]"));
    assert!(!document.contains("[\"testing\"]"));
    assert!(!document.contains("[\"fn start()\"]"));
    assert!(!document.contains("[\"fn worker()\"]"));
    assert!(document.contains("Architecture contours:"));
    assert!(document.contains("abstractions"));
    assert_eq!(manifest["schema_version"], 5);
    assert_eq!(manifest["lod"], 2);
    let lifted_call = projection["edges"]
        .as_array()
        .expect("projection edges")
        .iter()
        .find(|edge| {
            edge["kind"] == "calls"
                && edge["source"]["symbol"]
                    .as_str()
                    .is_some_and(|symbol| symbol.contains("Primary"))
        })
        .expect("lifted call from Primary");
    assert!(
        lifted_call["details"]
            .as_array()
            .expect("call details")
            .iter()
            .any(|detail| {
                detail.as_str().is_some_and(|detail| {
                    detail.contains("Primary::run") && detail.contains("recurse")
                })
            })
    );
    assert!(lifted_call["count"].as_u64().is_some_and(|count| count > 0));
    assert!(
        lifted_call["origins"]
            .as_array()
            .is_some_and(|origins| !origins.is_empty())
    );
}

#[test]
fn crate_lod_three_reveals_constructor_and_boundary_methods() {
    let temp = tempdir().expect("tempdir");
    let fixture = package_root().join("tests/fixtures/architecture-workspace");
    copy_tree(&fixture, temp.path());
    let manifest = temp.path().join("Cargo.toml");
    let ctx = Ctx::load_from_manifest(&manifest).expect("load fixture context");

    kithara_devtools::run(&crate_lod_command("flow", "3"), &ctx).expect("crate LOD 3 run");

    let output = architecture_output_dir(temp.path()).join("architecture.md");
    let document = fs::read_to_string(&output).expect("architecture document");

    assert!(document.contains("subgraph "));
    assert!(document.contains("[\"fn Primary::new()\"]"));
    assert!(document.contains("[\"fn Primary::run()\"]"));
    assert!(document.contains("[\"fn Work::run()\"]"));
    assert!(document.contains("[\"fn recurse()\"]"));
    assert!(document.contains("[\"fn invoke()\"]"));
    assert!(document.contains("[\"fn worker()\"]"));
    assert!(!document.contains("[\"fn local()\"]"));
}

#[test]
fn crate_lod_one_and_four_bound_the_detail_range() {
    let temp = tempdir().expect("tempdir");
    let fixture = package_root().join("tests/fixtures/architecture-workspace");
    copy_tree(&fixture, temp.path());
    let manifest = temp.path().join("Cargo.toml");
    let ctx = Ctx::load_from_manifest(&manifest).expect("load fixture context");

    kithara_devtools::run(&crate_lod_command("flow", "1"), &ctx).expect("crate LOD 1 run");
    let output = architecture_output_dir(temp.path()).join("architecture.md");
    let modules = fs::read_to_string(&output).expect("module architecture document");
    assert!(modules.contains("[\"runtime\"]"));
    assert!(!modules.contains("[\"Primary\"]"));
    assert!(!modules.contains("[\"fn start()\"]"));

    kithara_devtools::run(&crate_lod_command("flow", "4"), &ctx).expect("crate LOD 4 run");
    let full = fs::read_to_string(&output).expect("full architecture document");
    let manifest: serde_json::Value = serde_json::from_slice(
        &fs::read(output.with_file_name("manifest.json")).expect("manifest"),
    )
    .expect("manifest JSON");
    let projection: serde_json::Value = serde_json::from_slice(
        &fs::read(output.with_file_name("projection.json")).expect("projection"),
    )
    .expect("projection JSON");
    assert_eq!(manifest["partition"]["state"], "partitioned");
    assert_eq!(
        manifest["partition"]["covered_nodes"],
        projection["nodes"]
            .as_array()
            .expect("projection nodes")
            .len()
    );
    let mut rendered = full;
    for page in manifest["partition"]["pages"]
        .as_array()
        .expect("partition pages")
    {
        let page = output
            .parent()
            .expect("architecture output directory")
            .join(page["file"].as_str().expect("page file"));
        assert!(page.is_file());
        rendered.push_str(&fs::read_to_string(page).expect("contour document"));
    }
    assert!(rendered.contains("[\"Primary\"]"));
    assert!(rendered.contains("[\"fn start()\"]"));
    assert!(rendered.contains("[\"fn local()\"]"));
    assert!(rendered.contains("Arc&lt;"));
}

#[test]
fn portable_workspace_produces_stable_mermaid_artifacts() {
    let temp = tempdir().expect("tempdir");
    let fixture = package_root().join("tests/fixtures/architecture-workspace");
    copy_tree(&fixture, temp.path());
    let manifest = temp.path().join("Cargo.toml");
    let ctx = Ctx::load_from_manifest(&manifest).expect("load fixture context");

    kithara_devtools::run(&viz_command("off"), &ctx).expect("first viz run");
    let output = architecture_output_dir(temp.path()).join("architecture.md");
    let first = fs::read_to_string(&output).expect("architecture document");
    assert!(first.contains("flowchart LR"));
    assert!(first.contains("flow"));
    assert!(!first.contains("consumer"));
    assert!(!first.contains("support"));
    assert!(!first.contains("depends on"));
    assert!(!first.contains("unrelated"));
    assert!(first.contains("start"));
    assert!(first.contains("worker"));
    assert!(first.contains("Arc&lt;"));
    assert!(first.contains("## Limitations"));
    assert!(output.with_file_name("graph.json").is_file());
    assert!(output.with_file_name("manifest.json").is_file());
    let first_metrics = fs::read(output.with_file_name("metrics.json")).expect("first metrics");
    let first_contours = fs::read(output.with_file_name("contours.json")).expect("first contours");

    kithara_devtools::run(&viz_command("off"), &ctx).expect("second viz run");
    let second = fs::read_to_string(output).expect("architecture document");
    assert_eq!(first, second);
    assert_eq!(
        first_metrics,
        fs::read(architecture_output_dir(temp.path()).join("metrics.json"))
            .expect("second metrics")
    );
    assert_eq!(
        first_contours,
        fs::read(architecture_output_dir(temp.path()).join("contours.json"))
            .expect("second contours")
    );
}

#[test]
fn configured_runtime_scenario_enriches_the_same_graph() {
    let _guard = runtime_scenario_guard();
    let temp = tempdir().expect("tempdir");
    let fixture = package_root().join("tests/fixtures/architecture-workspace");
    copy_tree(&fixture, temp.path());
    let manifest = temp.path().join("Cargo.toml");
    let ctx = Ctx::load_from_manifest(&manifest).expect("load fixture context");

    kithara_devtools::run(&viz_command("off"), &ctx).expect("static viz run");
    let output = architecture_output_dir(temp.path()).join("architecture.md");
    let static_metrics: serde_json::Value = serde_json::from_slice(
        &fs::read(output.with_file_name("metrics.json")).expect("static metrics"),
    )
    .expect("static metrics JSON");

    prepare_runtime_test(temp.path(), "flow");
    kithara_devtools::run(&viz_command("auto"), &ctx).expect("runtime viz run");

    let document = fs::read_to_string(&output).expect("architecture document");
    let manifest: serde_json::Value = serde_json::from_slice(
        &fs::read(output.with_file_name("manifest.json")).expect("manifest"),
    )
    .expect("manifest JSON");
    let runtime_metrics: serde_json::Value = serde_json::from_slice(
        &fs::read(output.with_file_name("metrics.json")).expect("runtime metrics"),
    )
    .expect("runtime metrics JSON");
    assert!(document.contains("classDef observed"));
    assert_eq!(
        manifest["status"],
        "runtime-enriched",
        "runtime scenario stderr: {:?}",
        fs::read_to_string(
            output
                .with_file_name("logs")
                .join("flow-runtime.stderr.log")
        )
    );
    assert_eq!(manifest["runtime"]["scenarios"][0]["state"], "complete");
    assert_eq!(runtime_metrics["confirmed"], static_metrics["confirmed"]);
    assert_eq!(
        runtime_metrics["architecture_complexity_index"],
        static_metrics["architecture_complexity_index"]
    );
    assert_eq!(
        runtime_metrics["including_candidates_complexity_index"],
        static_metrics["including_candidates_complexity_index"]
    );
    assert!(runtime_metrics["runtime"]["observed_relations"].is_number());
    assert!(
        manifest["runtime"]["scenarios"][0]["trace"]["records"]
            .as_u64()
            .is_some_and(|records| records > 0)
    );
    assert!(
        output
            .with_file_name("traces")
            .join("flow-runtime.jsonl")
            .is_file()
    );
}

#[test]
fn degraded_selected_scenario_preserves_the_static_projection_before_failing() {
    let temp = tempdir().expect("tempdir");
    let fixture = package_root().join("tests/fixtures/architecture-workspace");
    copy_tree(&fixture, temp.path());
    fs::write(
        temp.path().join(".config/xtask.toml"),
        r#"
[project]
name = "portable-flow"

[[architecture.runtime.scenarios]]
name = "broken-runtime"
command = "trace"
path = "missing.jsonl"
"#,
    )
    .expect("degraded runtime config");
    let manifest_path = temp.path().join("Cargo.toml");
    let ctx = Ctx::load_from_manifest(&manifest_path).expect("load fixture context");

    let error = kithara_devtools::run(&selected_scenario_command("broken-runtime"), &ctx)
        .expect_err("degraded selected scenario");

    assert!(
        error
            .to_string()
            .contains("explicitly requested architecture evidence degraded")
    );
    let output = architecture_output_dir(temp.path()).join("manifest.json");
    let manifest: serde_json::Value =
        serde_json::from_slice(&fs::read(output).expect("preserved manifest"))
            .expect("manifest JSON");
    assert_eq!(manifest["schema_version"], 5);
    assert_eq!(manifest["status"], "runtime-degraded");
    assert!(
        manifest["visible_nodes"]
            .as_u64()
            .is_some_and(|nodes| nodes > 0)
    );
}

#[test]
fn excluded_test_harness_can_still_produce_runtime_evidence() {
    let _guard = runtime_scenario_guard();
    let temp = tempdir().expect("tempdir");
    let fixture = package_root().join("tests/fixtures/architecture-workspace");
    copy_tree(&fixture, temp.path());
    fs::write(
        temp.path().join(".config/xtask.toml"),
        r#"
[project]
name = "portable-flow"

[architecture.filters]
exclude_crates = ["harness"]

[[architecture.runtime.scenarios]]
name = "harness-runtime"
command = "test"
package = "harness"
test = "architecture"
filter = "writes_architecture_trace"
timeout_secs = 30
"#,
    )
    .expect("filtered runtime config");
    let manifest_path = temp.path().join("Cargo.toml");
    let ctx = Ctx::load_from_manifest(&manifest_path).expect("load fixture context");

    prepare_runtime_test(temp.path(), "harness");
    kithara_devtools::run(&workspace_lod_command_with_runtime("3", "auto"), &ctx)
        .expect("runtime evidence from excluded harness");

    let output = architecture_output_dir(temp.path()).join("architecture.md");
    let document = fs::read_to_string(&output).expect("architecture document");
    let graph: serde_json::Value =
        serde_json::from_slice(&fs::read(output.with_file_name("graph.json")).expect("graph"))
            .expect("graph JSON");
    let projection: serde_json::Value = serde_json::from_slice(
        &fs::read(output.with_file_name("projection.json")).expect("projection"),
    )
    .expect("projection JSON");

    assert!(document.contains("classDef observed"));
    assert!(!document.contains("[\"harness\"]"));
    assert!(
        graph["nodes"]
            .as_array()
            .expect("graph nodes")
            .iter()
            .any(|node| node["id"]["package"] == "harness")
    );
    assert!(
        projection["nodes"]
            .as_array()
            .expect("projection nodes")
            .iter()
            .all(|node| node["id"]["package"] != "harness")
    );
}

#[cfg(unix)]
mod native {
    use super::*;

    fn similarity_command() -> CoreCommand {
        let command = CoreCommand::augment_subcommands(clap::Command::new("xtask"));
        let matches = command
            .try_get_matches_from(["xtask", "similarity"])
            .expect("parse similarity command");
        CoreCommand::from_arg_matches(&matches).expect("build similarity command")
    }

    #[test]
    fn cross_tool_parity_resolves_identical_source_identity_across_git_and_unversioned() {
        let temp = tempdir().expect("tempdir");
        let root = temp.path();
        let fixture = package_root().join("tests/fixtures/architecture-workspace");
        copy_tree(&fixture, root);
        fs::write(root.join(".gitignore"), "/target/\n").expect("write gitignore");
        fs::create_dir_all(root.join(".config")).expect("create .config");
        fs::write(
            root.join(".config/xtask.toml"),
            "[project]\nname = \"portable-flow\"\n\n[tools.similarity-rs]\nprogram = \"true\"\n",
        )
        .expect("write xtask.toml");
        fs::write(
            root.join(".config/similarity.toml"),
            "[gate]\nmin_behavior = 0.9\n",
        )
        .expect("write similarity.toml");
        let ctx = Ctx::load_from_manifest(&root.join("Cargo.toml")).expect("load fixture context");

        kithara_devtools::run(&workspace_lod_command("0"), &ctx).expect("unversioned viz");
        kithara_devtools::run(&similarity_command(), &ctx).expect("unversioned similarity");
        let unv_viz_dir = single_subdir(&root.join("target/architecture"));
        let unv_sim_dir = single_subdir(&root.join("target/similarity"));
        assert_eq!(unv_viz_dir.file_name(), unv_sim_dir.file_name());
        let unv_viz_manifest: serde_json::Value =
            serde_json::from_slice(&fs::read(unv_viz_dir.join("manifest.json")).expect("viz json"))
                .expect("viz json");
        let unv_sim_manifest: serde_json::Value =
            serde_json::from_slice(&fs::read(unv_sim_dir.join("manifest.json")).expect("sim json"))
                .expect("sim json");
        assert_eq!(
            unv_viz_manifest["source_identity"],
            unv_sim_manifest["source_identity"]
        );
        assert_eq!(
            unv_viz_manifest["source_identity"]["provenance"],
            "unversioned"
        );

        // Clean target before initializing Git so each Git phase creates one clear dir.
        fs::remove_dir_all(root.join("target")).expect("clean target");
        assert!(
            Command::new("cargo")
                .args(["generate-lockfile", "--quiet", "--manifest-path"])
                .arg(root.join("Cargo.toml"))
                .status()
                .expect("generate fixture lockfile")
                .success()
        );
        for args in [
            vec!["init", "-q"],
            vec!["config", "user.email", "test@example.com"],
            vec!["config", "user.name", "Tester"],
            vec!["add", "-A"],
            vec!["commit", "-q", "-m", "initial"],
        ] {
            let status = Command::new("git")
                .arg("-C")
                .arg(root)
                .args(&args)
                .status()
                .expect("git init fixture");
            assert!(status.success(), "git {args:?} failed");
        }

        kithara_devtools::run(&workspace_lod_command("0"), &ctx).expect("clean viz");
        kithara_devtools::run(&similarity_command(), &ctx).expect("clean similarity");
        let clean_viz_dir = single_subdir(&root.join("target/architecture"));
        let clean_sim_dir = single_subdir(&root.join("target/similarity"));
        assert_eq!(clean_viz_dir.file_name(), clean_sim_dir.file_name());
        let clean_viz_manifest: serde_json::Value = serde_json::from_slice(
            &fs::read(clean_viz_dir.join("manifest.json")).expect("viz json"),
        )
        .expect("viz json");
        let clean_sim_manifest: serde_json::Value = serde_json::from_slice(
            &fs::read(clean_sim_dir.join("manifest.json")).expect("sim json"),
        )
        .expect("sim json");
        assert_eq!(
            clean_viz_manifest["source_identity"],
            clean_sim_manifest["source_identity"]
        );
        assert_eq!(
            clean_viz_manifest["source_identity"]["provenance"],
            "git_clean"
        );

        fs::remove_dir_all(root.join("target")).expect("clean target");
        let edited_file = root.join("flow/src/lib.rs");
        let original = fs::read_to_string(&edited_file).expect("read flow lib");
        fs::write(
            &edited_file,
            format!("{original}\npub fn parity_marker_one() -> u32 {{ 1 }}\n"),
        )
        .expect("dirty edit one");
        kithara_devtools::run(&workspace_lod_command("0"), &ctx).expect("dirty viz one");
        kithara_devtools::run(&similarity_command(), &ctx).expect("dirty similarity one");
        let dirty_one_viz = single_subdir(&root.join("target/architecture"));
        let dirty_one_sim = single_subdir(&root.join("target/similarity"));
        assert_eq!(dirty_one_viz.file_name(), dirty_one_sim.file_name());
        let dirty_one_name = dirty_one_viz
            .file_name()
            .expect("dir name")
            .to_string_lossy()
            .into_owned();
        assert!(dirty_one_name.contains("-dirty-"));

        fs::remove_dir_all(root.join("target")).expect("clean target");
        fs::write(
            &edited_file,
            format!("{original}\npub fn parity_marker_two() -> u32 {{ 2 }}\n"),
        )
        .expect("dirty edit two");
        kithara_devtools::run(&workspace_lod_command("0"), &ctx).expect("dirty viz two");
        kithara_devtools::run(&similarity_command(), &ctx).expect("dirty similarity two");
        let dirty_two_viz = single_subdir(&root.join("target/architecture"));
        let dirty_two_sim = single_subdir(&root.join("target/similarity"));
        assert_eq!(dirty_two_viz.file_name(), dirty_two_sim.file_name());
        let dirty_two_name = dirty_two_viz
            .file_name()
            .expect("dir name")
            .to_string_lossy()
            .into_owned();
        assert!(dirty_two_name.contains("-dirty-"));
        assert_ne!(dirty_one_name, dirty_two_name);
    }
}
