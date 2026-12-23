use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

use serde_json::{Value, json};

use super::{
    catalog::{Catalog, canonical_digest},
    request::{
        PlacementMode, PlanRequest, PlanningPolicy, Platform, Pool, Purpose, VerificationIdentity,
    },
    resolve::resolve,
};
use crate::{
    ci::{lane::select::Fleet, run::PipelineKind},
    config::KitharaExt,
    testing::workspace::root,
};

fn plan_request(only: &[&str]) -> PlanRequest {
    PlanRequest {
        identity: VerificationIdentity {
            repository: "source/project".to_owned(),
            head: "a".repeat(40),
            base: "b".repeat(40),
            policy_revision: "c".repeat(40),
            expected_trees: BTreeMap::from([(Purpose::SourceHead, "d".repeat(40))]),
        },
        kind: PipelineKind::MergeRequest,
        full: false,
        only: only.iter().map(|id| (*id).to_owned()).collect(),
        changed_paths: None,
        narrow: None,
        draft_tests: None,
        parameters: BTreeMap::new(),
    }
}

fn policy(catalog: &Catalog, request: &PlanRequest) -> PlanningPolicy {
    let platforms = BTreeSet::from([
        Platform {
            os: "linux".to_owned(),
            arch: "x86_64".to_owned(),
        },
        Platform {
            os: "macos".to_owned(),
            arch: "aarch64".to_owned(),
        },
        Platform {
            os: "windows".to_owned(),
            arch: "aarch64".to_owned(),
        },
        Platform {
            os: "windows".to_owned(),
            arch: "x86_64".to_owned(),
        },
    ]);
    let capabilities = catalog
        .checks
        .values()
        .flat_map(|check| check.capabilities.iter().cloned())
        .collect::<BTreeSet<_>>();
    let mut pools = BTreeMap::new();
    let mut assignments = BTreeMap::new();
    for platform in &platforms {
        let name = format!("pool-{}-{}", platform.os, platform.arch.replace('_', "-"));
        pools.insert(
            name.clone(),
            Pool {
                provider: if platform.os == "linux" {
                    Fleet::Github
                } else {
                    Fleet::Gitlab
                },
                platform: platform.clone(),
                enabled: true,
                capabilities: capabilities.clone(),
            },
        );
        for id in catalog.checks.keys() {
            for purpose in request.identity.expected_trees.keys() {
                let purpose = match purpose {
                    Purpose::SourceHead => "source-head",
                    Purpose::Merge => "merge",
                    Purpose::Revision => "revision",
                };
                assignments.insert(
                    format!("{id}@{purpose}/{}/{}", platform.os, platform.arch),
                    vec![name.clone()],
                );
            }
        }
    }
    PlanningPolicy {
        revision: request.identity.policy_revision.clone(),
        catalog_digest: catalog.fingerprint().unwrap(),
        mode: PlacementMode::Hybrid,
        platforms,
        pools,
        assignments,
        qualification: BTreeSet::new(),
        inherited_timeouts: catalog
            .checks
            .iter()
            .filter(|(_, check)| check.timeout_minutes.is_none())
            .map(|(id, _)| (id.clone(), 60))
            .collect(),
    }
}

fn value(
    catalog: &Catalog,
    ext: &KitharaExt,
    request: PlanRequest,
    policy: &PlanningPolicy,
) -> Value {
    serde_json::to_value(resolve(catalog, &ext.ci, request, policy).unwrap()).unwrap()
}

#[test]
fn inventory_classifies_every_native_entrypoint_and_existing_lane_owner() {
    let ext = KitharaExt::load(&root()).unwrap();
    let catalog = Catalog::load(&root(), &ext.ci).unwrap();
    assert_eq!(ext.ci.lanes.len(), 72);
    assert_eq!(ext.ci.planning.residuals.len(), 8);
    assert_eq!(catalog.bindings.len(), 136);
    assert_eq!(catalog.checks.len(), 100);
    let qualification = &catalog.checks["deep-affected-parity"];
    assert!(qualification.kinds.is_empty());
    assert_eq!(
        qualification.platforms,
        BTreeSet::from(["linux".to_owned()])
    );
    for id in [
        "live-network",
        "stress",
        "test-census",
        "windows-diagnostics",
        "host-provision",
        "host-replace-binary",
        "release-publish",
        "verdict",
    ] {
        assert!(catalog.checks.contains_key(id));
    }
}

#[test]
fn unclassified_shadowed_and_stale_inventory_entries_fail_closed() {
    for fault in 0..3 {
        let mut ext = KitharaExt::load(&root()).unwrap();
        match fault {
            0 => ext.ci.lanes.get_mut("linux-lint").unwrap().semantics = None,
            1 => {
                let lane = ext.ci.lanes["linux-lint"].clone();
                ext.ci.lanes.insert("verdict".to_owned(), lane);
            }
            _ => {
                ext.ci.planning.bindings.pop_last();
            }
        }
        assert!(Catalog::load(&root(), &ext.ci).is_err());
    }
}

#[test]
fn equivalent_review_events_resolve_one_normalized_contract() {
    let ext = KitharaExt::load(&root()).unwrap();
    let catalog = Catalog::load(&root(), &ext.ci).unwrap();
    let source = plan_request(&["linux-lint"]);
    let policy = policy(&catalog, &source);
    let a = value(&catalog, &ext, source.clone(), &policy);
    let mut merge = source;
    merge.kind = PipelineKind::Quarantine;
    assert_eq!(a, value(&catalog, &ext, merge, &policy));
}

#[test]
fn placement_and_pool_changes_do_not_rewrite_logical_contracts() {
    let ext = KitharaExt::load(&root()).unwrap();
    let catalog = Catalog::load(&root(), &ext.ci).unwrap();
    let request = plan_request(&["linux-lint"]);
    let mut policy = policy(&catalog, &request);
    let before = value(&catalog, &ext, request.clone(), &policy);
    policy.pools.get_mut("pool-linux-x86-64").unwrap().provider = Fleet::Gitlab;
    policy.mode = PlacementMode::GitlabOnly;
    let after = value(&catalog, &ext, request, &policy);
    assert_eq!(before["contract_digest"], after["contract_digest"]);
    assert_ne!(before["generation"], after["generation"]);
    assert_eq!(after["providers"]["github"], json!([]));
    assert_eq!(after["providers"]["gitlab"].as_array().unwrap().len(), 1);
}

#[test]
fn runner_priority_does_not_change_the_logical_catalog() {
    let mut ext = KitharaExt::load(&root()).unwrap();
    let before = Catalog::load(&root(), &ext.ci)
        .unwrap()
        .fingerprint()
        .unwrap();
    let mut lane = serde_json::to_value(&ext.ci.lanes["linux-lint"]).unwrap();
    lane["github_runner_priority"] = json!("kithara-priority");
    ext.ci.lanes.insert(
        "linux-lint".to_owned(),
        serde_json::from_value(lane).unwrap(),
    );
    let after = Catalog::load(&root(), &ext.ci)
        .unwrap()
        .fingerprint()
        .unwrap();
    assert_eq!(before, after);
}

#[test]
fn disabled_github_macos_does_not_queue_and_can_be_enabled_without_rewriting_definitions() {
    let ext = KitharaExt::load(&root()).unwrap();
    let catalog = Catalog::load(&root(), &ext.ci).unwrap();
    let request = plan_request(&["apple-test"]);
    let mut policy = policy(&catalog, &request);
    let mut github = policy.pools["pool-macos-aarch64"].clone();
    github.provider = Fleet::Github;
    github.enabled = false;
    policy.pools.insert("github-macos".to_owned(), github);
    let original = value(&catalog, &ext, request.clone(), &policy);
    assert_eq!(original["providers"]["github"], json!([]));
    let id = "apple-test@source-head/macos/aarch64";
    policy
        .assignments
        .insert(id.to_owned(), vec!["github-macos".to_owned()]);
    assert!(resolve(&catalog, &ext.ci, request.clone(), &policy).is_err());
    policy.pools.get_mut("github-macos").unwrap().enabled = true;
    let enabled = value(&catalog, &ext, request, &policy);
    assert_eq!(enabled["providers"]["github"].as_array().unwrap().len(), 1);
    assert_eq!(original["contract_digest"], enabled["contract_digest"]);
}

#[test]
fn absent_conflicting_and_ineligible_owners_cannot_emit_successful_empty_plans() {
    let ext = KitharaExt::load(&root()).unwrap();
    let catalog = Catalog::load(&root(), &ext.ci).unwrap();
    let request = plan_request(&["linux-lint"]);
    let original = policy(&catalog, &request);
    let id = "linux-lint@source-head/linux/x86_64";
    for fault in 0..5 {
        let mut policy = original.clone();
        match fault {
            0 => {
                policy.assignments.remove(id);
            }
            1 => {
                policy
                    .assignments
                    .insert(id.to_owned(), vec!["pool-linux-x86-64".to_owned(); 2]);
            }
            2 => policy.pools.get_mut("pool-linux-x86-64").unwrap().enabled = false,
            3 => {
                policy
                    .pools
                    .get_mut("pool-linux-x86-64")
                    .unwrap()
                    .platform
                    .arch = "aarch64".to_owned();
            }
            _ => policy.mode = PlacementMode::GitlabOnly,
        }
        assert!(resolve(&catalog, &ext.ci, request.clone(), &policy).is_err());
    }
    let mut policy = original;
    policy
        .pools
        .get_mut("pool-linux-x86-64")
        .unwrap()
        .capabilities
        .clear();
    let request = plan_request(&["web-chromium"]);
    assert!(resolve(&catalog, &ext.ci, request, &policy).is_err());
}

#[test]
fn only_explicit_bounded_qualification_can_admit_two_providers() {
    let ext = KitharaExt::load(&root()).unwrap();
    let catalog = Catalog::load(&root(), &ext.ci).unwrap();
    let request = plan_request(&["linux-lint"]);
    let mut policy = policy(&catalog, &request);
    let id = "linux-lint@source-head/linux/x86_64";
    let mut pool = policy.pools["pool-linux-x86-64"].clone();
    pool.provider = Fleet::Gitlab;
    policy.pools.insert("gitlab-linux".to_owned(), pool);
    policy
        .assignments
        .get_mut(id)
        .unwrap()
        .push("gitlab-linux".to_owned());
    assert!(resolve(&catalog, &ext.ci, request.clone(), &policy).is_err());
    policy.mode = PlacementMode::DualQualification;
    policy.qualification.insert(id.to_owned());
    let plan = value(&catalog, &ext, request, &policy);
    assert_eq!(plan["providers"]["github"].as_array().unwrap().len(), 1);
    assert_eq!(plan["providers"]["gitlab"].as_array().unwrap().len(), 1);
}

#[test]
fn identity_cannot_substitute_another_tree_scope_filter_policy_or_report() {
    let ext = KitharaExt::load(&root()).unwrap();
    let mut catalog = Catalog::load(&root(), &ext.ci).unwrap();
    let original = plan_request(&["linux-net-host"]);
    let policy = policy(&catalog, &original);
    let baseline = value(&catalog, &ext, original.clone(), &policy);
    for axis in 0..4 {
        let mut request = original.clone();
        match axis {
            0 => {
                request
                    .identity
                    .expected_trees
                    .insert(Purpose::SourceHead, "e".repeat(40));
            }
            1 => request.narrow = Some("package(xtask)".to_owned()),
            2 => request.identity.head = "e".repeat(40),
            _ => request.identity.base = "e".repeat(40),
        }
        assert_ne!(
            baseline["contract_digest"],
            value(&catalog, &ext, request, &policy)["contract_digest"]
        );
    }
    let mut request = original.clone();
    request.identity.policy_revision = "e".repeat(40);
    assert!(resolve(&catalog, &ext.ci, request, &policy).is_err());
    catalog.checks.get_mut("linux-net-host").unwrap().contract["semantics"]["acceptance"] =
        json!("different-report-policy");
    assert!(resolve(&catalog, &ext.ci, original.clone(), &policy).is_err());
    let mut reviewed = policy;
    reviewed.catalog_digest = catalog.fingerprint().unwrap();
    assert_ne!(
        baseline["contract_digest"],
        value(&catalog, &ext, original, &reviewed)["contract_digest"]
    );
}

#[test]
fn source_and_merge_purposes_keep_distinct_contracts_even_for_the_same_tree() {
    let ext = KitharaExt::load(&root()).unwrap();
    let catalog = Catalog::load(&root(), &ext.ci).unwrap();
    let mut request = plan_request(&["linux-lint"]);
    request
        .identity
        .expected_trees
        .insert(Purpose::Merge, "d".repeat(40));
    let policy = policy(&catalog, &request);
    let plan = value(&catalog, &ext, request, &policy);
    let checks = plan["checks"].as_object().unwrap();
    assert_eq!(checks.len(), 2);
    let mut digests = checks
        .values()
        .map(|check| check["digest"].as_str().unwrap())
        .collect::<Vec<_>>();
    digests.sort();
    digests.dedup();
    assert_eq!(digests.len(), 2);
}

#[test]
fn manual_full_includes_dedicated_checks_but_never_publication_or_provisioning() {
    let ext = KitharaExt::load(&root()).unwrap();
    let catalog = Catalog::load(&root(), &ext.ci).unwrap();
    let mut request = plan_request(&[]);
    request.full = true;
    let mut policy = policy(&catalog, &request);
    let plan = value(&catalog, &ext, request.clone(), &policy);
    let names = plan["checks"]
        .as_object()
        .unwrap()
        .values()
        .map(|check| check["definition"].as_str().unwrap())
        .collect::<BTreeSet<_>>();
    for id in [
        "live-network",
        "stress",
        "test-census",
        "apple-ios-test",
        "release-docs",
    ] {
        assert!(names.contains(id));
    }
    for id in [
        "release-publish",
        "host-provision",
        "release-app",
        "windows-diagnostics",
    ] {
        assert!(!names.contains(id));
        assert!(plan["graph"]["definitions"].get(id).is_some());
    }
    policy.pools.get_mut("pool-macos-aarch64").unwrap().enabled = false;
    assert!(resolve(&catalog, &ext.ci, request, &policy).is_err());
}

#[test]
fn readable_graph_retains_delegation_dependencies_and_non_executing_definitions() {
    let ext = KitharaExt::load(&root()).unwrap();
    let catalog = Catalog::load(&root(), &ext.ci).unwrap();
    let mut request = plan_request(&[]);
    request.full = true;
    let mut placement = policy(&catalog, &request);
    placement.pools.insert(
        "disabled-apple".into(),
        Pool {
            provider: Fleet::Github,
            platform: Platform {
                os: "macos".into(),
                arch: "aarch64".into(),
            },
            enabled: false,
            capabilities: BTreeSet::new(),
        },
    );
    let plan = resolve(&catalog, &ext.ci, request, &placement).unwrap();
    let github = super::graph::render(&catalog, &plan, Fleet::Github);
    let gitlab = super::graph::render(&catalog, &plan, Fleet::Gitlab);
    for (provider, text) in [(Fleet::Github, github), (Fleet::Gitlab, gitlab)] {
        assert!(text.contains(&plan.generation));
        assert!(text.contains("not successful execution"));
        assert!(text.contains(
            "| disabled-apple | Github | macos / aarch64 | Disabled; no jobs admitted |"
        ));
        assert!(text.contains("local:"));
        assert!(text.contains("delegated:"));
        for (id, check) in &plan.checks {
            let row = text
                .lines()
                .find(|line| line.starts_with(&format!("| {id} |")))
                .unwrap();
            assert!(row.contains(&check.expected_tree));
            for need in &check.needs {
                assert!(row.contains(need));
            }
            for (owner, admissions) in &plan.providers {
                for admission in admissions.iter().filter(|admission| &admission.check == id) {
                    let disposition = if provider == *owner {
                        "local"
                    } else {
                        "delegated"
                    };
                    assert!(
                        row.contains(&format!("{disposition}: {owner:?} / {}", admission.pool))
                    );
                }
            }
        }
        for id in catalog.checks.keys() {
            assert!(text.contains(id), "missing definition {id}");
        }
        assert!(text.contains(
            "| release-publish | Separate execution authority; not validation admission |"
        ));
        assert!(text.contains(&format!(
            "/blob/{}/.github/workflows/",
            plan.request.identity.policy_revision
        )));
    }
    let request = plan_request(&["linux-lint"]);
    let placement = policy(&catalog, &request);
    let plan = resolve(&catalog, &ext.ci, request, &placement).unwrap();
    assert!(
        super::graph::render(&catalog, &plan, Fleet::Github)
            .contains("| apple-test | Not selected by this request |")
    );
}

#[test]
fn candidate_request_cannot_carry_placement_or_weaken_full_inventory() {
    let mut raw = serde_json::to_value(plan_request(&["linux-lint"])).unwrap();
    raw["assignments"] = json!({});
    assert!(serde_json::from_value::<PlanRequest>(raw).is_err());
    let mut request = plan_request(&["linux-lint"]);
    request.full = true;
    assert!(request.normalized().is_err());
}

#[test]
fn a_check_digest_binds_draft_versus_ready_harness_selection() {
    let ext = KitharaExt::load(&root()).unwrap();
    let catalog = Catalog::load(&root(), &ext.ci).unwrap();
    let ready = plan_request(&["linux-test-real-clock"]);
    let policy = policy(&catalog, &ready);
    let ready_plan = value(&catalog, &ext, ready.clone(), &policy);
    let mut draft = ready;
    draft.kind = PipelineKind::Branch;
    let draft_plan = value(&catalog, &ext, draft, &policy);
    let id = "linux-test-real-clock@source-head/linux/x86_64";
    assert_ne!(
        ready_plan["checks"][id]["digest"],
        draft_plan["checks"][id]["digest"]
    );
}

#[test]
fn a_digest_does_not_depend_on_serialized_key_order() {
    #[derive(serde::Serialize)]
    struct Declared {
        zeta: u8,
        alpha: u8,
    }
    assert_eq!(
        canonical_digest(&Declared { zeta: 1, alpha: 2 }).unwrap(),
        canonical_digest(&json!({"alpha": 2, "zeta": 1})).unwrap()
    );
}

#[test]
fn draft_scope_uses_the_existing_harness_union_and_manual_lanes_stay_manual() {
    let ext = KitharaExt::load(&root()).unwrap();
    let catalog = Catalog::load(&root(), &ext.ci).unwrap();
    let ready = plan_request(&[]);
    let policy = policy(&catalog, &ready);
    let plan = value(&catalog, &ext, ready.clone(), &policy);
    let names = plan["checks"]
        .as_object()
        .unwrap()
        .values()
        .map(|check| check["definition"].as_str().unwrap())
        .collect::<BTreeSet<_>>();
    assert!(names.contains("apple-net-units"));
    assert!(!names.contains("deep-rtsan"));
    assert!(!names.contains("deep-bench"));
    let mut draft = ready;
    draft.kind = PipelineKind::Branch;
    let plan = value(&catalog, &ext, draft, &policy);
    assert!(
        !plan["checks"]
            .as_object()
            .unwrap()
            .values()
            .any(|check| check["definition"] == "apple-net-units")
    );
    let request = plan_request(&["deep-rtsan"]);
    assert!(resolve(&catalog, &ext.ci, request, &policy).is_ok());
}

#[test]
fn the_live_network_lane_is_never_selected_automatically() {
    let ext = KitharaExt::load(&root()).unwrap();
    let catalog = Catalog::load(&root(), &ext.ci).unwrap();
    for kind in [
        PipelineKind::Main,
        PipelineKind::Nightly,
        PipelineKind::Weekly,
    ] {
        let mut request = plan_request(&[]);
        request.kind = kind;
        let policy = policy(&catalog, &request);
        let plan = value(&catalog, &ext, request, &policy);
        assert!(
            !plan["checks"]
                .as_object()
                .unwrap()
                .values()
                .any(|check| check["definition"] == "live-network")
        );
    }
}

#[test]
fn manual_full_rejects_disconnected_dependency_cycles() {
    let mut ext = KitharaExt::load(&root()).unwrap();
    let mut request = plan_request(&[]);
    request.full = true;
    let catalog = Catalog::load(&root(), &ext.ci).unwrap();
    let baseline_policy = policy(&catalog, &request);
    assert!(resolve(&catalog, &ext.ci, request.clone(), &baseline_policy).is_ok());

    for (id, predecessor) in [("linux-lint", "linux-arch"), ("linux-arch", "linux-lint")] {
        ext.ci.lanes.get_mut(id).unwrap().needs = vec![predecessor.to_owned()];
    }
    let catalog = Catalog::load(&root(), &ext.ci).unwrap();
    for full in [true, false] {
        request.full = full;
        let policy = policy(&catalog, &request);
        assert!(resolve(&catalog, &ext.ci, request.clone(), &policy).is_err());
    }
}

#[test]
fn missing_external_timeout_and_dependency_cycles_fail_before_admission() {
    let ext = KitharaExt::load(&root()).unwrap();
    let mut catalog = Catalog::load(&root(), &ext.ci).unwrap();
    let mut request = plan_request(&[]);
    request.full = true;
    let mut policy = policy(&catalog, &request);
    policy.inherited_timeouts.remove("release-docs");
    assert!(resolve(&catalog, &ext.ci, request, &policy).is_err());
    catalog
        .checks
        .get_mut("linux-lint")
        .unwrap()
        .needs
        .insert("linux-arch".to_owned());
    catalog.checks.get_mut("linux-arch").unwrap().needs =
        BTreeSet::from(["linux-lint".to_owned(), "linux-tooling".to_owned()]);
    policy.catalog_digest = catalog.fingerprint().unwrap();
    let request = plan_request(&["linux-lint", "linux-arch", "linux-tooling"]);
    assert!(resolve(&catalog, &ext.ci, request, &policy).is_err());
}

fn planned_definitions(
    catalog: &Catalog,
    ext: &KitharaExt,
    kind: PipelineKind,
    changed_paths: Option<&[&str]>,
) -> BTreeMap<String, Value> {
    let mut request = plan_request(&[]);
    request.kind = kind;
    request.changed_paths =
        changed_paths.map(|paths| paths.iter().map(|path| (*path).to_owned()).collect());
    let policy = policy(catalog, &request);
    let plan = value(catalog, ext, request, &policy);
    plan["checks"]
        .as_object()
        .unwrap()
        .values()
        .filter_map(|check| {
            check["definition"]
                .as_str()
                .map(|def| (def.to_owned(), check.clone()))
        })
        .collect()
}

#[test]
fn mobile_review_checks_scope_by_closure_and_carry_required_reports() {
    let ext = KitharaExt::load(&root()).unwrap();
    let catalog = Catalog::load(&root(), &ext.ci).unwrap();
    let android_def = &catalog.checks["android-test"];
    let ios_def = &catalog.checks["apple-ios-test"];
    assert_eq!(
        android_def.reports,
        BTreeSet::from(["android-test-junit".to_owned()])
    );
    assert_eq!(
        ios_def.reports,
        BTreeSet::from([
            "apple-ios-test-junit".to_owned(),
            "apple-ios-test-rust-junit".to_owned(),
        ])
    );
    assert_eq!(
        catalog.checks["windows-arm64"].reports,
        BTreeSet::from(["windows-arm64-junit".to_owned()])
    );
    assert_eq!(
        catalog.checks["windows-x64"].reports,
        BTreeSet::from(["windows-x64-junit".to_owned()])
    );
    assert_eq!(
        catalog.checks["windows"].reports,
        BTreeSet::from(["cache-evidence".to_owned()])
    );
    assert!(!android_def.path_globs.is_empty());
    assert!(!ios_def.path_globs.is_empty());
    assert!(
        android_def
            .path_globs
            .iter()
            .chain(&ios_def.path_globs)
            .all(|glob| !glob.ends_with("/**"))
    );

    for kind in [PipelineKind::MergeRequest, PipelineKind::Quarantine] {
        let android_only = planned_definitions(
            &catalog,
            &ext,
            kind,
            Some(&[
                "crates/kithara-android/src/lib.rs",
                "android/lib/src/main/kotlin/com/kithara/Kithara.kt",
            ]),
        );
        assert!(android_only.contains_key("android-test"));
        assert!(!android_only.contains_key("apple-ios-test"));

        let ios_only = planned_definitions(
            &catalog,
            &ext,
            kind,
            Some(&[
                "apple/Sources/Kithara/Player.swift",
                "crates/kithara-apple/src/lib.rs",
            ]),
        );
        assert!(!ios_only.contains_key("android-test"));
        assert!(ios_only.contains_key("apple-ios-test"));

        let shared = planned_definitions(
            &catalog,
            &ext,
            kind,
            Some(&[
                "crates/kithara-ffi/src/lib.rs",
                "crates/kithara-decode/src/lib.rs",
            ]),
        );
        assert!(shared.contains_key("android-test"));
        assert!(shared.contains_key("apple-ios-test"));
        assert_eq!(
            shared["android-test"]["reports"],
            json!(["android-test-junit"])
        );
        assert_eq!(
            shared["apple-ios-test"]["reports"],
            json!(["apple-ios-test-junit", "apple-ios-test-rust-junit"])
        );

        let disjoint = planned_definitions(
            &catalog,
            &ext,
            kind,
            Some(&["docs/README.md", "crates/kithara-cli/src/main.rs"]),
        );
        assert!(!disjoint.contains_key("android-test"));
        assert!(!disjoint.contains_key("apple-ios-test"));
    }

    for kind in [PipelineKind::Platforms, PipelineKind::Main] {
        let full = planned_definitions(&catalog, &ext, kind, Some(&["docs/README.md"]));
        assert!(full.contains_key("android-test"));
        assert!(full.contains_key("apple-ios-test"));
    }
}

#[test]
fn mobile_closure_harness_and_compiled_deps_select_expected_checks() {
    const SHARED_PATHS: &[&str] = &[
        ".gitlab-ci.yml",
        ".gitlab/ci/common.yml",
        ".gitlab/ci/pipeline.yml",
        ".gitlab/ci/verdict.yml",
        ".config/just/ci.just",
        ".config/just/platform.just",
        ".config/just/tooling.just",
        "justfile",
        "tests/bin/test_server.rs",
        "xtask/Cargo.toml",
        "xtask/build.rs",
        "xtask/src/child/mod.rs",
        "xtask/src/ci/lane/direct.rs",
        "xtask/src/ci/run.rs",
        "xtask/src/ci/verdict.rs",
        "xtask/src/lib.rs",
        "xtask/src/main.rs",
        "xtask/src/test_server.rs",
        "crates/kithara-devtools/Cargo.toml",
        "crates/kithara-devtools-test/src/lib.rs",
        "crates/kithara-devtools-trace-format/src/lib.rs",
        "crates/kithara-encode/src/lib.rs",
        "crates/kithara-fdk/src/lib.rs",
        "crates/kithara-fixture-gen/src/lib.rs",
        "crates/kithara-fixture-media/src/lib.rs",
        "crates/kithara-link/src/lib.rs",
        "crates/kithara-record/src/lib.rs",
        "tests/crates/core/src/lib.rs",
    ];
    const ANDROID_ONLY_PATHS: &[&str] = &[
        ".github/workflows/android.yml",
        ".gitlab/ci/android.yml",
        "android/build.gradle.kts",
        "crates/kithara-android/Cargo.toml",
        "tests/crates/host/Cargo.toml",
        "tests/crates/host/src/lib.rs",
        "xtask/src/android/command.rs",
    ];
    const IOS_ONLY_PATHS: &[&str] = &[
        ".config/just/test.just",
        "Package.resolved",
        "Package.swift",
        "apple/project.yml",
        "crates/kithara-apple/Cargo.toml",
        "tests/crates/dylib/src/lib.rs",
        "xtask/src/apple/command.rs",
        "xtask/src/ci/lane/nextest.rs",
        "xtask/src/ci/lane/tools.rs",
        "xtask/src/ci/xcresult.rs",
    ];

    let ext = KitharaExt::load(&root()).unwrap();
    let catalog = Catalog::load(&root(), &ext.ci).unwrap();

    for kind in [PipelineKind::MergeRequest, PipelineKind::Quarantine] {
        for (expect_android, expect_ios, paths) in [
            (true, true, SHARED_PATHS),
            (true, false, ANDROID_ONLY_PATHS),
            (false, true, IOS_ONLY_PATHS),
        ] {
            for path in paths {
                let planned = planned_definitions(&catalog, &ext, kind, Some(&[*path]));
                assert_eq!(
                    planned.contains_key("android-test"),
                    expect_android,
                    "{path} android-test selection mismatch on {kind:?}"
                );
                assert_eq!(
                    planned.contains_key("apple-ios-test"),
                    expect_ios,
                    "{path} apple-ios-test selection mismatch on {kind:?}"
                );
            }
        }
    }
}

#[test]
fn non_canonical_changed_paths_are_rejected() {
    let ext = KitharaExt::load(&root()).unwrap();
    let catalog = Catalog::load(&root(), &ext.ci).unwrap();

    for bad in [
        "",
        ".",
        "..",
        "./crates/kithara-android/src/lib.rs",
        "../crates/kithara-android/src/lib.rs",
        "crates/../crates/kithara-android/src/lib.rs",
        "crates//kithara-android/src/lib.rs",
        "crates/kithara-android/",
        "/crates/kithara-android/src/lib.rs",
        "crates\\kithara-android\\src\\lib.rs",
        "C:crates/kithara-android/src/lib.rs",
        "C:/crates/kithara-android/src/lib.rs",
    ] {
        let mut request = plan_request(&[]);
        request.changed_paths = Some(vec![bad.to_owned()]);
        let rules = policy(&catalog, &request);
        let err = resolve(&catalog, &ext.ci, request, &rules)
            .err()
            .expect("non-canonical path must be rejected");
        assert!(
            err.to_string().contains("canonical repo-relative paths"),
            "{bad}: {err}"
        );
    }

    let mut full_request = plan_request(&[]);
    full_request.full = true;
    full_request.changed_paths = Some(vec!["./crates/kithara-android/src/lib.rs".to_owned()]);
    let full_rules = policy(&catalog, &full_request);
    assert!(resolve(&catalog, &ext.ci, full_request, &full_rules).is_err());

    let mut main_request = plan_request(&[]);
    main_request.kind = PipelineKind::Main;
    main_request.changed_paths = Some(vec!["../crates/kithara-android/src/lib.rs".to_owned()]);
    let main_rules = policy(&catalog, &main_request);
    assert!(resolve(&catalog, &ext.ci, main_request, &main_rules).is_err());
}

#[test]
fn catalog_rejects_invalid_semantics_reports() {
    let mut lane_ext = KitharaExt::load(&root()).unwrap();
    lane_ext
        .ci
        .lanes
        .get_mut("android-test")
        .unwrap()
        .semantics
        .as_mut()
        .unwrap()
        .reports
        .insert("../escape-junit".to_owned());
    let err = Catalog::load(&root(), &lane_ext.ci)
        .err()
        .expect("lane invalid report ID must fail");
    assert!(err.to_string().contains("invalid report ID"), "{err}");

    let mut residual_ext = KitharaExt::load(&root()).unwrap();
    residual_ext
        .ci
        .planning
        .residuals
        .get_mut("apple-ios-test")
        .unwrap()
        .semantics
        .reports
        .insert("dir/report-junit".to_owned());
    let err = Catalog::load(&root(), &residual_ext.ci)
        .err()
        .expect("residual invalid report ID must fail");
    assert!(err.to_string().contains("invalid report ID"), "{err}");
}

#[test]
fn checks_with_path_globs_match_declared_sources_and_existing_targets() {
    let ext = KitharaExt::load(&root()).unwrap();
    let catalog = Catalog::load(&root(), &ext.ci).unwrap();

    for (id, check) in &catalog.checks {
        if check.path_globs.is_empty() {
            continue;
        }
        for glob in &check.path_globs {
            if !glob.contains(['*', '?', '[']) {
                assert!(
                    root().join(glob).exists(),
                    "{id} exact path_globs entry does not exist: {glob}"
                );
            }
            if let Some(prefix) = glob.strip_suffix("/**/*") {
                assert!(
                    root().join(prefix).is_dir(),
                    "{id} recursive path_globs prefix is not a directory: {glob}"
                );
            }
        }
    }

    for (id, extra) in ext
        .ci
        .planning
        .residuals
        .iter()
        .chain(&ext.ci.planning.dedicated)
    {
        let globs = &catalog.checks[id].path_globs;
        if globs.is_empty() {
            continue;
        }
        let patterns: Vec<_> = globs
            .iter()
            .map(|glob| glob::Pattern::new(glob).unwrap())
            .collect();
        for src in &extra.sources {
            assert!(
                patterns
                    .iter()
                    .any(|pattern| pattern.matches_path(Path::new(src))),
                "{id} path_globs does not match declared source `{src}`"
            );
        }
        if root().join(&extra.owner).is_file() {
            assert!(
                patterns
                    .iter()
                    .any(|pattern| pattern.matches_path(Path::new(&extra.owner))),
                "{id} path_globs does not match file owner `{}`",
                extra.owner
            );
        }
    }
}

#[test]
fn frontend_projections_retain_the_plan_and_only_admit_assigned_checks() {
    let ext = KitharaExt::load(&root()).unwrap();
    let catalog = Catalog::load(&root(), &ext.ci).unwrap();
    let request = plan_request(&["linux-lint"]);
    let policy = policy(&catalog, &request);
    let plan = resolve(&catalog, &ext.ci, request, &policy).unwrap();
    let github = super::frontend::project(
        &catalog,
        &ext.ci,
        &plan,
        Fleet::Github,
        None,
        Some("gate"),
        false,
    )
    .unwrap();
    let gitlab =
        super::frontend::project(&catalog, &ext.ci, &plan, Fleet::Gitlab, None, None, false)
            .unwrap();
    assert_eq!(github["plan"], gitlab["plan"]);
    let mut forged = github.clone();
    for admitted in forged["admission"].as_object_mut().unwrap().values_mut() {
        *admitted = false.into();
    }
    assert!(super::frontend::verify_projection(&github, &forged).is_err());
    forged["plan"]["generation"] = "f".repeat(64).into();
    assert!(super::frontend::verify_projection(&github, &forged).is_err());
    assert!(super::frontend::verify_projection(&github, &github).is_ok());
    assert_eq!(github["matrix"].as_array().unwrap().len(), 1);
    assert!(gitlab["matrix"].as_array().unwrap().is_empty());
    assert_eq!(gitlab["variables"]["KITHARA_ADMIT_LINUX_LINT"], "0");
    assert_eq!(github["matrix"][0]["tree"], "d".repeat(40));
    assert_eq!(github["matrix"][0]["kind"], "merge-request");
    assert!(
        super::frontend::project(
            &catalog,
            &ext.ci,
            &plan,
            Fleet::Github,
            Some("not-an-entrypoint"),
            None,
            false
        )
        .is_err()
    );
}

#[test]
fn frozen_plan_runner_priority_preserves_main_and_default_placement() {
    let ext = KitharaExt::load(&root()).unwrap();
    let catalog = Catalog::load(&root(), &ext.ci).unwrap();
    for kind in [PipelineKind::MergeRequest, PipelineKind::Main] {
        let mut request = plan_request(&[
            "linux-test-simulated-clock",
            "linux-test-real-clock",
            "linux-arch",
            "linux-doc",
        ]);
        request.kind = kind;
        let policy = policy(&catalog, &request);
        let plan = resolve(&catalog, &ext.ci, request, &policy).unwrap();
        for priority in [false, true] {
            let projection = super::frontend::project(
                &catalog,
                &ext.ci,
                &plan,
                Fleet::Github,
                None,
                Some("gate"),
                priority,
            )
            .unwrap();
            let matrix = projection["matrix"].as_array().unwrap();
            let runner =
                |name| matrix.iter().find(|row| row["lane"] == name).unwrap()["runner"].clone();
            let simulated = if kind == PipelineKind::Main {
                "kithara-trusted-snapshot"
            } else if priority {
                "kithara-priority"
            } else {
                "kithara-test-simulated"
            };
            assert_eq!(
                runner("linux-test-simulated-clock"),
                simulated,
                "priority={priority}"
            );
            assert_eq!(runner("linux-test-real-clock"), "kithara-test-real");
            assert_eq!(runner("linux-arch"), "kithara-light");
            assert!(runner("linux-doc").is_null());
            assert_eq!(projection["plan"], serde_json::to_value(&plan).unwrap());
        }
    }
}

#[test]
fn dedicated_native_bindings_preserve_frozen_parameters_and_source_contracts() {
    let ext = KitharaExt::load(&root()).unwrap();
    let catalog = Catalog::load(&root(), &ext.ci).unwrap();
    let mut request = plan_request(&["stress"]);
    request.parameters.insert(
        "stress".to_owned(),
        BTreeMap::from([("tier".to_owned(), "monthly".to_owned())]),
    );
    let policy = policy(&catalog, &request);
    let plan = resolve(&catalog, &ext.ci, request, &policy).unwrap();
    let projection = super::frontend::project(
        &catalog,
        &ext.ci,
        &plan,
        Fleet::Github,
        Some(".github/workflows/stress.yml::execute"),
        None,
        false,
    )
    .unwrap();
    assert_eq!(projection["execute"], true);
    let jobs = projection["entrypoints"][".github/workflows/stress.yml::execute"]
        .as_array()
        .unwrap();
    assert!(
        jobs.iter()
            .all(|job| job["contract"]["contract"]["parameters"]["tier"] == "monthly")
    );
    assert!(projection["matrix"].as_array().unwrap().is_empty());
    assert!(
        projection["plan"]["checks"]
            .as_object()
            .unwrap()
            .values()
            .all(|check| check["definition"] == "stress")
    );
}

#[test]
fn native_gitlab_projection_rejects_assigned_unavailable_checks() {
    let ext = KitharaExt::load(&root()).unwrap();
    let catalog = Catalog::load(&root(), &ext.ci).unwrap();
    let request = plan_request(&["windows-arm64"]);
    let mut placement = policy(&catalog, &request);
    let plan = resolve(&catalog, &ext.ci, request.clone(), &placement).unwrap();
    assert!(ext.ci.lanes["windows-arm64"].gitlab.unavailable.is_some());
    assert!(
        super::frontend::project(&catalog, &ext.ci, &plan, Fleet::Gitlab, None, None, false)
            .is_err()
    );
    for pool in placement.pools.values_mut() {
        pool.provider = Fleet::Github;
    }
    let plan = resolve(&catalog, &ext.ci, request, &placement).unwrap();
    assert!(
        super::frontend::project(&catalog, &ext.ci, &plan, Fleet::Github, None, None, false)
            .is_ok()
    );
    assert!(
        super::frontend::project(&catalog, &ext.ci, &plan, Fleet::Gitlab, None, None, false)
            .is_ok()
    );
}

#[test]
fn compact_github_dispatch_projection_stays_well_under_workflow_dispatch_limit() {
    let ext = KitharaExt::load(&root()).unwrap();
    let catalog = Catalog::load(&root(), &ext.ci).unwrap();
    let mut request = plan_request(&[]);
    request.full = true;
    let placement = policy(&catalog, &request);
    let plan = resolve(&catalog, &ext.ci, request.clone(), &placement).unwrap();
    let github =
        super::frontend::project(&catalog, &ext.ci, &plan, Fleet::Github, None, None, false)
            .unwrap();
    let compact = super::frontend::compact_projection(&github).unwrap();

    let compact_bytes = serde_json::to_string(&compact).unwrap().len();
    let request_bytes = serde_json::to_string(&request).unwrap().len();
    let policy_bytes = serde_json::to_string(&placement).unwrap().len();
    // GitHub workflow_dispatch caps total input payload at 65,535 characters.
    assert!(
        compact_bytes < 16_384,
        "compact dispatch projection too large: {compact_bytes} bytes"
    );
    assert!(
        compact_bytes + request_bytes + policy_bytes < 55_000,
        "combined workflow_dispatch inputs approach 65,535-byte limit: compact={compact_bytes}, request={request_bytes}, policy={policy_bytes}"
    );
    assert!(super::frontend::verify_projection(&github, &compact).is_ok());

    let mut tampered = compact.clone();
    tampered["admission"][".github/workflows/dispatch.yml::gate"] = false.into();
    assert!(super::frontend::verify_projection(&github, &tampered).is_err());

    let mut forged_generation = compact;
    forged_generation["plan"]["generation"] = "f".repeat(64).into();
    assert!(super::frontend::verify_projection(&github, &forged_generation).is_err());
}

#[test]
fn gitlab_env_verification_rejects_forged_admission_flags_and_emits_verified_dotenv() {
    let ext = KitharaExt::load(&root()).unwrap();
    let catalog = Catalog::load(&root(), &ext.ci).unwrap();
    let request = plan_request(&["linux-lint"]);
    let placement = policy(&catalog, &request);
    let plan = resolve(&catalog, &ext.ci, request, &placement).unwrap();
    let gitlab =
        super::frontend::project(&catalog, &ext.ci, &plan, Fleet::Gitlab, None, None, false)
            .unwrap();

    let matching: BTreeMap<String, String> = gitlab["variables"]
        .as_object()
        .unwrap()
        .iter()
        .map(|(key, value)| (key.clone(), value.as_str().unwrap().to_owned()))
        .collect();
    assert!(super::frontend::verify_gitlab_vars(&gitlab, &matching).is_ok());

    let mut missing_flag = matching.clone();
    missing_flag.remove("KITHARA_ADMIT_LINUX_LINT");
    assert!(super::frontend::verify_gitlab_vars(&gitlab, &missing_flag).is_err());

    let mut forged_flag = matching.clone();
    forged_flag.insert("KITHARA_ADMIT_LINUX_LINT".to_owned(), "1".to_owned());
    assert!(super::frontend::verify_gitlab_vars(&gitlab, &forged_flag).is_err());

    let mut unknown_flag = matching.clone();
    unknown_flag.insert("KITHARA_ADMIT_NONEXISTENT".to_owned(), "1".to_owned());
    assert!(super::frontend::verify_gitlab_vars(&gitlab, &unknown_flag).is_err());

    let mut forged_kind = matching.clone();
    forged_kind.insert("KITHARA_PIPELINE_KIND".to_owned(), "main".to_owned());
    assert!(super::frontend::verify_gitlab_vars(&gitlab, &forged_kind).is_err());

    let mut tampered_pr_tests = matching;
    tampered_pr_tests.insert(
        "KITHARA_PR_TESTS".to_owned(),
        r#"filter = "all()""#.to_owned(),
    );
    assert!(super::frontend::verify_gitlab_vars(&gitlab, &tampered_pr_tests).is_err());

    let dotenv = super::frontend::gitlab_dotenv(&gitlab).unwrap();
    assert!(dotenv.starts_with("KITHARA_PLAN_VERIFIED=1\n"));
    assert!(dotenv.contains(&format!("KITHARA_PLAN_GENERATION={}\n", plan.generation)));
    assert!(dotenv.contains("KITHARA_ADMIT_LINUX_LINT=0\n"));
    assert!(dotenv.contains("KITHARA_PR_TESTS=\n"));

    let mut draft_request = plan_request(&["linux-lint"]);
    draft_request.kind = PipelineKind::Branch;
    draft_request.draft_tests = Some(r#"filter = "all()""#.to_owned());
    let draft_policy = policy(&catalog, &draft_request);
    let draft_plan = resolve(&catalog, &ext.ci, draft_request, &draft_policy).unwrap();
    let draft_gitlab = super::frontend::project(
        &catalog,
        &ext.ci,
        &draft_plan,
        Fleet::Gitlab,
        None,
        None,
        false,
    )
    .unwrap();
    let draft_matching: BTreeMap<String, String> = draft_gitlab["variables"]
        .as_object()
        .unwrap()
        .iter()
        .map(|(key, value)| (key.clone(), value.as_str().unwrap().to_owned()))
        .collect();
    assert!(super::frontend::verify_gitlab_vars(&draft_gitlab, &draft_matching).is_ok());

    let mut missing_draft_tests = draft_matching.clone();
    missing_draft_tests.remove("KITHARA_PR_TESTS");
    assert!(super::frontend::verify_gitlab_vars(&draft_gitlab, &missing_draft_tests).is_err());

    let mut forged_draft_tests = draft_matching;
    forged_draft_tests.insert(
        "KITHARA_PR_TESTS".to_owned(),
        r#"filter = "none()""#.to_owned(),
    );
    assert!(super::frontend::verify_gitlab_vars(&draft_gitlab, &forged_draft_tests).is_err());

    let draft_dotenv = super::frontend::gitlab_dotenv(&draft_gitlab).unwrap();
    assert!(draft_dotenv.contains("KITHARA_PR_TESTS=filter = \"all()\"\n"));

    let mut multiline_request = plan_request(&["linux-lint"]);
    multiline_request.kind = PipelineKind::Branch;
    multiline_request.draft_tests =
        Some("packages = [\"kithara-net\"]\nfilter = \"all()\"".to_owned());
    let multiline_policy = policy(&catalog, &multiline_request);
    let multiline_plan = resolve(&catalog, &ext.ci, multiline_request, &multiline_policy).unwrap();
    let multiline_gitlab = super::frontend::project(
        &catalog,
        &ext.ci,
        &multiline_plan,
        Fleet::Gitlab,
        None,
        None,
        false,
    )
    .unwrap();
    let multiline_matching: BTreeMap<String, String> = multiline_gitlab["variables"]
        .as_object()
        .unwrap()
        .iter()
        .map(|(key, value)| (key.clone(), value.as_str().unwrap().to_owned()))
        .collect();
    assert!(super::frontend::verify_gitlab_vars(&multiline_gitlab, &multiline_matching).is_ok());
    let multiline_dotenv = super::frontend::gitlab_dotenv(&multiline_gitlab).unwrap();
    assert!(multiline_dotenv.starts_with("KITHARA_PLAN_VERIFIED=1\n"));
    assert!(!multiline_dotenv.contains("KITHARA_PR_TESTS="));
}
