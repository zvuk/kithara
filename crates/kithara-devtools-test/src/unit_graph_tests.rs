use std::{collections::BTreeSet, path::Path};

use serde_json::{Value, json};

use super::unit_graph::UnitGraph;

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
