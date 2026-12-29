use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
};

use kithara_devtools::common::project::ProjectConfig;
use serde_json::{Value, json};

use super::{
    catalog::{Catalog, CheckDefinition, canonical_digest},
    request::{
        PlacementMode, PlanRequest, PlanningPolicy, Platform, Pool, Purpose, VerificationIdentity,
    },
    resolve::resolve,
};
use crate::{
    ci::{lane::select::Fleet, run::PipelineKind},
    config::{CiCheckKind, CiProjectConfig, KitharaExt},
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
        portable: BTreeMap::new(),
        ready_narrow: None,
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

fn review_catalog(lane: &str) -> Catalog {
    let mut catalog = Catalog {
        root: PathBuf::new(),
        project: ProjectConfig::default(),
        checks: BTreeMap::new(),
        bindings: BTreeMap::new(),
        build_and_test: Value::Null,
        pins: Value::Null,
    };
    let linux = BTreeSet::from(["linux".into()]);
    let macos = BTreeSet::from(["macos".into()]);
    for (name, platforms, reports) in [
        ("audit", &linux | &macos, BTreeSet::new()),
        (lane, linux, BTreeSet::new()),
        ("sample", macos, BTreeSet::from(["sample-junit".into()])),
    ] {
        let check = CheckDefinition {
            kind: CiCheckKind::Validation,
            platforms,
            kinds: BTreeSet::from([PipelineKind::MergeRequest.name().into()]),
            capabilities: BTreeSet::new(),
            reports,
            needs: BTreeSet::new(),
            parameters: BTreeSet::new(),
            timeout_minutes: Some(5),
            path_globs: Vec::new(),
            contract: json!({"semantics":{"acceptance":"native-exit"}}),
        };
        catalog.checks.insert(name.into(), check);
        let job = format!(".gitlab/fixture.yml::verify:{name}");
        catalog.bindings.insert(job, BTreeSet::from([name.into()]));
    }
    catalog
}

pub(in crate::ci) fn ready_placement() -> super::bridge::FrozenPlan {
    use super::bridge::{NativePool, Routes, freeze_catalog};

    let catalog = review_catalog("probe");
    let ci = CiProjectConfig::default();
    let mut request = plan_request(&[]);
    request.identity.repository = "fork/kithara".into();
    request.identity.expected_trees = BTreeMap::from([(Purpose::Merge, "c".repeat(40))]);
    request.identity.policy_revision = request.identity.base.clone();
    let mut policy = policy(&catalog, &request);
    policy.mode = PlacementMode::GitlabOnly;
    let linux = policy.pools["pool-linux-x86-64"].platform.clone();
    policy.portable.insert("audit".into(), linux);
    let mut routes = Routes::new();
    for (index, (id, pool)) in policy.pools.iter_mut().enumerate() {
        pool.provider = Fleet::Gitlab;
        let route = NativePool {
            provider: pool.provider,
            platform: pool.platform.clone(),
            runners: BTreeSet::from([index as u64 + 1]),
        };
        routes.insert(id.clone(), route);
    }
    let plan = freeze_catalog(&catalog, &ci, request, &policy, &routes, false).unwrap();
    let frozen_policy: PlanningPolicy = serde_json::from_str(&plan.policy).unwrap();
    assert_eq!(frozen_policy.ready_narrow, Some(BTreeMap::new()));
    assert_eq!(plan.gitlab["KITHARA_PLAN_GENERATION"], plan.generation);
    assert_eq!(plan.gitlab["KITHARA_ADMIT_PROBE"], "1");
    assert_eq!(plan.gitlab["KITHARA_REQUIRED_CHECKS"], "sample");
    assert!(plan.github.is_none());
    let assignment = &plan.checks["probe@merge/linux/x86_64"];
    assert_eq!(assignment.jobs, BTreeSet::from(["verify:probe".to_owned()]));
    assert_eq!(assignment.acceptance, "native-exit");
    assert!(plan.checks.contains_key("audit@merge/linux/x86_64"));
    assert!(!plan.checks.contains_key("audit@merge/macos/aarch64"));
    assert!(plan.checks.contains_key("sample@merge/macos/aarch64"));
    plan
}

#[test]
fn frozen_ready_selection_preserves_full_and_filtered_coverage() {
    let lane = *crate::consts::READY_CLOCK_LANES.first().unwrap();
    let catalog = review_catalog(lane);
    let ci = CiProjectConfig::default();
    let mut request = plan_request(&[lane]);
    request.changed_paths = Some(vec!["src/fixture.rs".into()]);
    let bind = |policy: &PlanningPolicy| {
        let mut plan = resolve(&catalog, &ci, request.clone(), policy).unwrap();
        super::resolve::bind_ready_narrow(&catalog, &ci, policy, &mut plan).unwrap();
        plan
    };
    let filtered = BTreeMap::from([(lane.to_owned(), "all()".to_owned())]);
    for filters in [BTreeMap::new(), filtered] {
        let mut policy = policy(&catalog, &request);
        policy.ready_narrow = Some(filters.clone());
        let plan = bind(&policy);
        let encoded = serde_json::to_string(&policy).unwrap();
        let worker = bind(&serde_json::from_str(&encoded).unwrap());
        assert_eq!(plan.generation, worker.generation);
        assert_eq!(plan.contract_digest, worker.contract_digest);
        for check in worker.checks.values() {
            assert_eq!(check.narrow.as_ref(), filters.get(&check.definition));
        }
    }
}

#[test]
fn android_and_ffi_changes_require_the_android_build_in_review() {
    let ext = KitharaExt::load(&root()).unwrap();
    let catalog = Catalog::load(&root(), &ext.ci).unwrap();
    let mut request = plan_request(&[]);
    let policy = policy(&catalog, &request);
    for (path, expected) in [
        ("android/settings.gradle.kts", true),
        ("crates/kithara-ffi/src/lib.rs", true),
        ("crates/kithara-audio/src/lib.rs", false),
    ] {
        request.changed_paths = Some(vec![path.to_owned()]);
        let plan = resolve(&catalog, &ext.ci, request.clone(), &policy).unwrap();
        let gitlab =
            super::frontend::project(&catalog, &ext.ci, &plan, Fleet::Gitlab, None, None, false)
                .unwrap();
        assert_eq!(
            gitlab["admission"][".gitlab/ci/android.yml::android:build"], expected,
            "{path}"
        );
        assert_eq!(gitlab["variables"]["KITHARA_ADMIT_APPLE_LINT"], "1");
    }
}

#[test]
fn merge_request_paths_project_android_and_ios_simulator_entrypoints() {
    let ext = KitharaExt::load(&root()).unwrap();
    let catalog = Catalog::load(&root(), &ext.ci).unwrap();
    let mut request = plan_request(&[]);
    let policy = policy(&catalog, &request);
    for (path, android, ios) in [
        ("android/settings.gradle.kts", true, false),
        ("apple/Sources/Kithara/KitharaPlayer.swift", false, true),
        ("crates/kithara-ffi/src/lib.rs", true, true),
        ("docs/README.md", false, false),
    ] {
        request.changed_paths = Some(vec![path.to_owned()]);
        let plan = resolve(&catalog, &ext.ci, request.clone(), &policy).unwrap();
        let gitlab =
            super::frontend::project(&catalog, &ext.ci, &plan, Fleet::Gitlab, None, None, false)
                .unwrap();
        let admit = |selected: bool| if selected { "1" } else { "0" };
        assert_eq!(
            gitlab["admission"][".gitlab/ci/android.yml::android:build"], android,
            "{path}"
        );
        assert_eq!(
            gitlab["admission"][".gitlab/ci/android.yml::android:test"], android,
            "{path}"
        );
        assert_eq!(
            gitlab["variables"]["KITHARA_ADMIT_ANDROID_BUILD"],
            admit(android),
            "{path}"
        );
        assert_eq!(
            gitlab["variables"]["KITHARA_ADMIT_ANDROID_TEST"],
            admit(android),
            "{path}"
        );
        assert_eq!(
            gitlab["admission"][".gitlab/ci/apple.yml::apple:ios-test-build"], ios,
            "{path}"
        );
        assert_eq!(
            gitlab["admission"][".gitlab/ci/apple.yml::apple:ios-test"], ios,
            "{path}"
        );
        assert_eq!(
            gitlab["variables"]["KITHARA_ADMIT_APPLE_IOS_TEST"],
            admit(ios),
            "{path}"
        );
    }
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
