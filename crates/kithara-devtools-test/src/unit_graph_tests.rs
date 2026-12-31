use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::Path,
    process::Command,
};

use serde_json::{Value, json};

use super::unit_graph::{UnitGraph, pinned_cargo};

fn unit(package: &str, dependencies: &[usize]) -> Value {
    json!({
        "pkg_id": package,
        "target": {"name": package, "kind": ["lib"], "crate_types": ["lib"], "src_path": format!("/{package}/lib.rs"), "edition": "2024"},
        "profile": {"name": "test"},
        "platform": null,
        "mode": "test",
        "features": [],
        "dependencies": dependencies.iter().map(|index| json!({
            "index": index, "extern_crate_name": "shared", "public": false,
        })).collect::<Vec<_>>(),
    })
}

fn parsed(value: &Value) -> UnitGraph {
    UnitGraph::parse(&serde_json::to_vec(value).unwrap()).unwrap()
}

fn graph() -> Value {
    json!({"version": 1, "units": [unit("required", &[1]), unit("shared", &[]), unit("optional", &[])], "roots": [0, 2]})
}

#[test]
fn selected_root_digests_preserve_dependency_edges_across_reindexing() {
    let full = parsed(&graph());
    let candidate = parsed(&json!({
        "version": 1, "units": [unit("shared", &[]), unit("required", &[0])], "roots": [1],
    }));
    let packages = BTreeSet::from(["required".to_owned()]);
    assert_eq!(
        full.closure_packages(&packages),
        BTreeSet::from(["required".to_owned(), "shared".to_owned()])
    );
    assert_eq!(
        full.selected_roots(&packages).unwrap(),
        candidate.all_roots().unwrap()
    );
}

#[test]
fn a_dependency_feature_profile_or_edge_change_invalidates_its_roots() {
    let packages = BTreeSet::from(["required".to_owned()]);
    let baseline = parsed(&graph()).selected_roots(&packages).unwrap();
    for changed in [
        ("features", json!(["extra"])),
        ("profile", json!({"name": "release"})),
        ("platform", json!("aarch64-apple-darwin")),
    ] {
        let mut value = graph();
        value["units"][1][changed.0] = changed.1;
        assert_ne!(baseline, parsed(&value).selected_roots(&packages).unwrap());
    }
    let mut value = graph();
    value["units"][0]["dependencies"][0]["extern_crate_name"] = json!("renamed");
    assert_ne!(baseline, parsed(&value).selected_roots(&packages).unwrap());
    let mut unrelated = graph();
    unrelated["units"][2]["features"] = json!(["extra"]);
    assert_eq!(
        baseline,
        parsed(&unrelated).selected_roots(&packages).unwrap()
    );
}

#[test]
fn an_affected_unit_reaches_only_its_dependent_roots() {
    let graph = parsed(&graph());
    let targets = graph.affected_targets(|_, path, _| path == Path::new("/shared/lib.rs"));
    assert_eq!(targets.len(), 1);
    assert_eq!(targets.first().unwrap().package, "required");
}

#[test]
fn graph_digests_do_not_change_with_the_checkout_path() {
    let base = tempfile::tempdir().unwrap();
    let head = tempfile::tempdir().unwrap();
    let at = |root: &Path| {
        let mut value = graph();
        for index in 0..3 {
            let unit = &mut value["units"][index];
            let package = unit["pkg_id"].as_str().unwrap().to_owned();
            let path = root.join(&package);
            let url = url::Url::from_directory_path(&path).unwrap();
            unit["pkg_id"] = json!(format!("path+{}#0.1.0", url.as_str().trim_end_matches('/')));
            unit["target"]["src_path"] = json!(path.join("lib.rs"));
        }
        value
    };
    let old = parsed(&at(base.path()));
    let mut new = at(head.path());
    assert!(
        parsed(&new)
            .changed_targets(head.path(), &old, base.path())
            .unwrap()
            .is_empty()
    );
    new["units"][1]["features"] = json!(["extra"]);
    let affected = parsed(&new)
        .changed_targets(head.path(), &old, base.path())
        .unwrap();
    assert_eq!(affected.len(), 1);
    assert_eq!(affected.first().unwrap().name, "required");
}

#[test]
fn lock_resolution_and_dev_dependency_changes_reach_exactly_their_test_roots() {
    let checkout = tempfile::tempdir().unwrap();
    let root = checkout.path();
    let mut library = unit("required", &[]);
    library["mode"] = json!("build");
    let mut development = unit("shared", &[]);
    development["mode"] = json!("build");
    let baseline = json!({
        "version": 1,
        "units": [unit("required", &[1, 2]), library, development, unit("optional", &[1])],
        "roots": [0, 3],
    });
    let base = parsed(&baseline);
    let owner = base
        .targets()
        .into_iter()
        .find(|target| target.package == "required")
        .unwrap();
    for (field, value) in [
        (
            "pkg_id",
            json!("registry+https://example.invalid/index#shared@0.2.0"),
        ),
        ("features", json!(["extra"])),
    ] {
        let mut changed = baseline.clone();
        changed["units"][2][field] = value;
        assert_eq!(
            parsed(&changed).changed_targets(root, &base, root).unwrap(),
            BTreeSet::from([owner.clone()])
        );
    }
    let mut removed = baseline.clone();
    removed["units"][0]["dependencies"] = json!([{"index": 1}]);
    assert_eq!(
        parsed(&removed).changed_targets(root, &base, root).unwrap(),
        BTreeSet::from([owner])
    );
    let mut shared = baseline.clone();
    shared["units"][1]["features"] = json!(["extra"]);
    assert_eq!(
        parsed(&shared).changed_targets(root, &base, root).unwrap(),
        base.targets()
    );
}

#[test]
fn malformed_or_unknown_graph_structure_is_rejected() {
    for (path, replacement) in [
        ("/version", json!(2)),
        ("/units/0/mode", json!("unknown")),
        ("/units/0/target/kind", json!(["unknown"])),
        ("/units/0/dependencies/0/index", json!(999)),
        ("/units/1/dependencies", json!([{"index": 0}])),
        ("/roots", json!([0, 0])),
        ("/roots", json!([999])),
    ] {
        let mut value = graph();
        *value.pointer_mut(path).unwrap() = replacement;
        assert!(
            UnitGraph::parse(&serde_json::to_vec(&value).unwrap()).is_err(),
            "{path}"
        );
    }
}

#[test]
fn an_empty_match_cannot_prove_parity_and_missing_active_roots_change_the_digest_set() {
    let full = parsed(&graph());
    assert!(
        full.selected_roots(&BTreeSet::from(["unknown".to_owned()]))
            .is_err()
    );
    let empty = parsed(&json!({"version": 1, "units": [], "roots": []}));
    assert!(empty.all_roots().is_err());
    let mut value = graph();
    value["units"][2]["pkg_id"] = json!("required");
    let expected = parsed(&value)
        .selected_roots(&BTreeSet::from(["required".to_owned()]))
        .unwrap();
    assert_ne!(
        expected,
        full.selected_roots(&BTreeSet::from(["required".to_owned()]))
            .unwrap()
    );
}

#[test]
fn an_inactive_package_does_not_invent_a_reference_root() {
    let full = parsed(&graph());
    let active = full
        .selected_roots(&BTreeSet::from(["required".to_owned()]))
        .unwrap();
    assert_eq!(
        active,
        full.selected_roots(&BTreeSet::from([
            "required".to_owned(),
            "inactive".to_owned()
        ]))
        .unwrap()
    );
}

#[test]
fn native_parity_excludes_only_standard_library_units_in_each_configuration() {
    let mut standard = unit("shared", &[]);
    standard["mode"] = json!("build");
    standard["is_std"] = json!(true);
    let mut dependency = standard.clone();
    dependency["is_std"] = json!(false);
    let artifact = |features: &[&str]| {
        json!({
            "reason": "compiler-artifact", "package_id": "shared",
            "target": dependency["target"], "profile": {"test": false}, "features": features,
        })
        .to_string()
    };
    let root = unit("subject", &[1, 2]);
    let subject = json!({
        "reason": "compiler-artifact", "package_id": "subject",
        "target": root["target"], "profile": {"test": true}, "features": [],
    });
    let standard_artifact = artifact(&[]);
    let without_local = format!("{subject}\n{standard_artifact}");
    for (feature, other) in [("read", "write"), ("write", "read")] {
        let mut local = dependency.clone();
        local["features"] = json!([feature]);
        let graph = parsed(&json!({
            "version": 1, "units": [root, standard, local], "roots": [0],
        }));
        let output = format!("{subject}\n{}", artifact(&[feature]));
        graph.verify_artifacts(output.as_bytes()).unwrap();
        let complete = format!("{output}\n{standard_artifact}");
        graph.verify_artifacts(complete.as_bytes()).unwrap();
        let swapped = format!("{subject}\n{}", artifact(&[other]));
        let error = graph.verify_artifacts(swapped.as_bytes()).unwrap_err();
        assert!(error.to_string().contains("1 missing, 1 unexpected"));
        let error = graph
            .verify_artifacts(without_local.as_bytes())
            .unwrap_err();
        assert!(error.to_string().contains("1 missing, 0 unexpected"));
    }
    let overlap = parsed(&json!({
        "version": 1, "units": [root, standard, dependency], "roots": [0],
    }));
    overlap.verify_artifacts(without_local.as_bytes()).unwrap();
    let error = overlap
        .verify_artifacts(subject.to_string().as_bytes())
        .unwrap_err();
    assert!(error.to_string().contains("1 missing, 0 unexpected"));
}

#[test]
fn native_artifacts_must_cover_the_graph_and_keep_its_feature_sets() {
    let value = graph();
    let graph = parsed(&value);
    let messages = value["units"]
        .as_array()
        .unwrap()
        .iter()
        .map(|unit| {
            json!({
                "reason": "compiler-artifact", "package_id": unit["pkg_id"],
                "target": unit["target"], "profile": {"test": true}, "features": [],
            })
        })
        .collect::<Vec<_>>();
    let encode = |messages: &[Value]| {
        messages
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n")
    };
    graph
        .verify_artifacts(encode(&messages).as_bytes())
        .unwrap();
    assert!(graph.verify_artifacts(b"").is_err());
    assert!(
        graph
            .verify_artifacts(encode(&messages[..1]).as_bytes())
            .is_err()
    );
    for (field, replacement) in [
        ("package_id", json!("different-package")),
        ("target", {
            let mut target = messages[1]["target"].clone();
            target["name"] = json!("different-target");
            target
        }),
        ("profile", json!({"test": false})),
        ("features", json!(["extra"])),
    ] {
        let mut changed = messages.clone();
        changed[1][field] = replacement;
        let error = graph
            .verify_artifacts(encode(&changed).as_bytes())
            .expect_err("each D2 identity dimension must reject divergence");
        assert!(
            error.to_string().contains("1 missing, 1 unexpected"),
            "{field}: {error}"
        );
    }
    let mut changed = messages.clone();
    changed[1]["features"] = json!(["extra"]);
    let error = graph
        .verify_artifacts(encode(&changed).as_bytes())
        .unwrap_err()
        .to_string();
    let (missing, unexpected) = error
        .split_once("\nunexpected: ")
        .expect("the error identifies unexpected units");
    let (_, missing) = missing
        .split_once("\nmissing: ")
        .expect("the error identifies missing units");
    let missing: Vec<Value> = serde_json::from_str(missing).unwrap();
    let unexpected: Vec<Value> = serde_json::from_str(unexpected).unwrap();
    assert_eq!(missing.len(), 1);
    assert_eq!(unexpected.len(), 1);
    assert_eq!(missing[0]["package"], "shared");
    assert_eq!(missing[0]["features"], json!([]));
    assert_eq!(unexpected[0]["package"], "shared");
    assert_eq!(unexpected[0]["features"], json!(["extra"]));
}

#[test]
fn doctest_and_build_script_execution_units_do_not_expect_compiler_artifacts() {
    let macro_target = json!({
        "name": "macro_helper",
        "kind": ["proc-macro"],
        "crate_types": ["proc-macro"],
        "src_path": "/macro_helper/src/lib.rs",
        "edition": "2024",
    });
    let build_script_target = json!({
        "name": "build_script_build",
        "kind": ["custom-build"],
        "crate_types": ["bin"],
        "src_path": "/consumer/build.rs",
        "edition": "2024",
    });
    let value = json!({
        "version": 1,
        "units": [
            {
                "pkg_id": "macro_helper",
                "target": macro_target,
                "profile": {"name": "test", "opt_level": "0"},
                "platform": null,
                "mode": "build",
                "features": [],
                "dependencies": [],
            },
            {
                "pkg_id": "macro_helper",
                "target": macro_target,
                "profile": {"name": "test", "opt_level": "3"},
                "platform": null,
                "mode": "test",
                "features": [],
                "dependencies": [],
            },
            {
                "pkg_id": "macro_helper",
                "target": macro_target,
                "profile": {"name": "test", "opt_level": "3"},
                "platform": null,
                "mode": "doctest",
                "features": [],
                "dependencies": [],
            },
            {
                "pkg_id": "consumer",
                "target": build_script_target,
                "profile": {"name": "test", "opt_level": "0"},
                "platform": null,
                "mode": "run-custom-build",
                "features": [],
                "dependencies": [],
            },
        ],
        "roots": [1, 2],
    });
    let graph = parsed(&value);
    let build_artifact = json!({
        "reason": "compiler-artifact",
        "package_id": "macro_helper",
        "target": macro_target,
        "profile": {"opt_level": "0", "test": false},
        "features": [],
    });
    let test_artifact = json!({
        "reason": "compiler-artifact",
        "package_id": "macro_helper",
        "target": macro_target,
        "profile": {"opt_level": "3", "test": true},
        "features": [],
    });
    let encode = |items: &[Value]| {
        items
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n")
    };
    graph
        .verify_artifacts(encode(&[build_artifact.clone(), test_artifact.clone()]).as_bytes())
        .unwrap();
    assert!(
        graph
            .verify_artifacts(encode(&[test_artifact]).as_bytes())
            .is_err()
    );
    assert!(
        graph
            .verify_artifacts(encode(&[build_artifact]).as_bytes())
            .is_err()
    );
}

#[test]
fn proc_macro_doctest_units_match_native_artifacts() {
    let repo = crate::testing::root();
    let pins: toml::Value =
        toml::from_str(&fs::read_to_string(repo.join(".config/ci-pins.toml")).unwrap()).unwrap();
    let nightly = pins["nightly_toolchain"].as_str().unwrap();
    let stable = pins["stable_toolchain"].as_str().unwrap();
    let checkout = tempfile::tempdir().unwrap();
    let root = checkout.path();
    let cargo_home = root.join("cargo-home");
    fs::create_dir(&cargo_home).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nresolver = \"3\"\nmembers = [\"subject\", \"subject_macro\"]\n\n[profile.dev]\nopt-level = 1\n\n[profile.dev.build-override]\nopt-level = 0\n",
    )
    .unwrap();
    fs::create_dir_all(root.join("subject_macro/src")).unwrap();
    fs::write(root.join("subject_macro/src/lib.rs"), "").unwrap();
    fs::write(
        root.join("subject_macro/Cargo.toml"),
        "[package]\nname = \"subject_macro\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[lib]\nproc-macro = true\n",
    )
    .unwrap();
    fs::create_dir_all(root.join("subject/src")).unwrap();
    fs::write(root.join("subject/src/lib.rs"), "pub fn subject() {}\n").unwrap();
    fs::write(
        root.join("subject/Cargo.toml"),
        "[package]\nname = \"subject\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[dependencies]\nsubject_macro = { path = \"../subject_macro\" }\n",
    )
    .unwrap();
    fs::write(
        root.join("Cargo.lock"),
        "version = 4\n\n[[package]]\nname = \"subject\"\nversion = \"0.1.0\"\ndependencies = [\n \"subject_macro\",\n]\n\n[[package]]\nname = \"subject_macro\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    let target_dir = root.join("target");
    let configure = |command: &mut Command| {
        command
            .current_dir(root)
            .env("RUSTUP_TOOLCHAIN", stable)
            .env("CARGO_TARGET_DIR", &target_dir)
            .env("CARGO_HOME", &cargo_home)
            .env("CARGO_NET_OFFLINE", "true")
            .env("RUSTC_WRAPPER", "")
            .env("RUSTC_WORKSPACE_WRAPPER", "")
            .env_remove("RUSTFLAGS")
            .env_remove("CARGO_ENCODED_RUSTFLAGS");
    };
    let graph_cargo = pinned_cargo(nightly, &BTreeMap::new()).unwrap();
    let mut graph_cmd = Command::new(&graph_cargo);
    graph_cmd.args([
        "test",
        "--no-run",
        "--locked",
        "--workspace",
        "--unit-graph",
        "-Z",
        "unstable-options",
    ]);
    configure(&mut graph_cmd);
    let graph = UnitGraph::from_command(graph_cmd).unwrap();
    let native_cargo = pinned_cargo(stable, &BTreeMap::new()).unwrap();
    let mut native_cmd = Command::new(&native_cargo);
    native_cmd.args([
        "test",
        "--no-run",
        "--locked",
        "--workspace",
        "--message-format=json",
    ]);
    configure(&mut native_cmd);
    let artifact = native_cmd.output().unwrap();
    assert!(
        artifact.status.success(),
        "{}",
        String::from_utf8_lossy(&artifact.stderr)
    );
    graph.verify_artifacts(&artifact.stdout).unwrap();
}
