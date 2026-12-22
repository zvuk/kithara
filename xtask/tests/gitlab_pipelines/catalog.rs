use std::collections::BTreeMap;

use serde_yaml::Value;

use super::{
    GitlabConfig, effective_rule_decision, flatten_job_rules, lane_catalog, workspace_root,
};

#[test]
fn census_jobs_require_an_explicit_request_and_block_on_failure() {
    let config = GitlabConfig::load(&workspace_root());
    for (job, lane) in [
        ("deep:flash-census-linux", "flash-census-linux"),
        ("deep:flash-census-apple", "flash-census-apple"),
    ] {
        let mut variables = BTreeMap::from([
            ("KITHARA_PIPELINE_KIND", "platforms"),
            ("KITHARA_ONLY", "all"),
        ]);
        assert!(effective_rule_decision(&config, job, &variables, None).is_none());
        variables.insert("KITHARA_ONLY", lane);
        let decision = effective_rule_decision(&config, job, &variables, None)
            .expect("explicit census request");
        assert_ne!(decision.when.as_deref(), Some("manual"));
        assert_eq!(decision.allow_failure, Some(false));
    }
}

#[test]
fn manual_scope_runs_named_checks_and_does_not_inherit_draft_reuse() {
    let config = GitlabConfig::load(&workspace_root());
    let variables = BTreeMap::from([
        ("KITHARA_PIPELINE_KIND", "platforms"),
        ("KITHARA_ONLY", "linux-lint apple-lint"),
        ("KITHARA_QUARANTINE_REUSED", "1"),
    ]);
    for job in ["linux:lint", "apple:lint"] {
        let decision = effective_rule_decision(&config, job, &variables, Some(&[])).unwrap();
        assert_ne!(decision.when.as_deref(), Some("manual"));
        assert_eq!(decision.allow_failure, Some(false));
    }
    for job in [
        "apple:test",
        "linux:tooling",
        "host:provision",
        "release:publish",
        "release:app",
    ] {
        assert!(
            effective_rule_decision(&config, job, &variables, None).is_none(),
            "{job}"
        );
    }
    let mut disabled = variables;
    disabled.insert("KITHARA_LINUX_POOL", "off");
    assert!(effective_rule_decision(&config, "linux:lint", &disabled, None).is_none());
}

#[test]
fn frozen_plan_admission_precedes_ordinary_kind_rules() {
    let config = GitlabConfig::load(&workspace_root());
    let unverified = BTreeMap::from([
        ("KITHARA_PIPELINE_KIND", "merge-request"),
        ("KITHARA_PLAN_GENERATION", "generation"),
        ("KITHARA_ADMIT_LINUX_LINT", "1"),
    ]);
    assert!(
        effective_rule_decision(&config, "linux:lint", &unverified, None).is_none(),
        "unverified frozen admission flags must be rejected"
    );

    let mut variables = BTreeMap::from([
        ("KITHARA_PIPELINE_KIND", "merge-request"),
        ("KITHARA_PLAN_VERIFIED", "1"),
        ("KITHARA_PLAN_GENERATION", "generation"),
        ("KITHARA_ADMIT_LINUX_LINT", "0"),
    ]);
    assert!(effective_rule_decision(&config, "linux:lint", &variables, None).is_none());
    variables.insert("KITHARA_ADMIT_LINUX_LINT", "1");
    assert_eq!(
        effective_rule_decision(&config, "linux:lint", &variables, None)
            .unwrap()
            .interruptible,
        Some(true)
    );
    variables.insert("KITHARA_LINUX_POOL", "off");
    assert!(effective_rule_decision(&config, "linux:lint", &variables, None).is_none());

    let dispatch = super::yaml(workspace_root().join(".gitlab-ci.yml"));
    let stages: Vec<&str> = dispatch["stages"]
        .as_sequence()
        .unwrap()
        .iter()
        .filter_map(serde_yaml_ng::Value::as_str)
        .collect();
    assert_eq!(stages, ["verify", "dispatch"]);
    assert_eq!(dispatch["verify:plan"]["stage"].as_str(), Some("verify"));
    let verify_script = dispatch["verify:plan"]["script"][0].as_str().unwrap();
    assert!(verify_script.contains("--verify-gitlab-env"));
    assert!(verify_script.contains("--write-gitlab-dotenv"));
    assert!(verify_script.contains("--write-graph .ci-artifacts/plan/graph.md"));
    let artifacts = &dispatch["verify:plan"]["artifacts"];
    assert_eq!(
        artifacts["expose_as"].as_str(),
        Some("Complete validation graph")
    );
    assert!(
        artifacts["paths"]
            .as_sequence()
            .unwrap()
            .iter()
            .any(|path| path.as_str() == Some(".ci-artifacts/plan/graph.md"))
    );
    let dispatch_needs = dispatch[".dispatch"]["needs"].as_sequence().unwrap();
    assert!(
        dispatch_needs
            .iter()
            .any(|need| need["job"].as_str() == Some("verify:plan")
                && need["optional"].as_bool() == Some(true))
    );
}

#[test]
fn manual_all_matches_the_catalog_without_external_mutations_or_missing_hardware() {
    let config = GitlabConfig::load(&workspace_root());
    let variables = BTreeMap::from([
        ("KITHARA_ONLY", "all"),
        ("KITHARA_PIPELINE_KIND", "platforms"),
    ]);
    let lanes = lane_catalog(&workspace_root());
    for (job, name) in config.lane_jobs() {
        let Some(lane) = lanes.get(&name) else {
            continue;
        };
        let kind = lane["semantics"]["kind"].as_str().unwrap();
        let absent = lane["gitlab"].get("unavailable").is_some();
        if absent || !matches!(kind, "validation" | "package-validation") {
            assert!(
                effective_rule_decision(&config, &job, &variables, None).is_none(),
                "{job}"
            );
        }
    }
}

#[test]
fn scheduled_devices_wait_for_shared_mac_work_and_run_in_sequence() {
    let config = GitlabConfig::load(&workspace_root());
    for job in ["apple:ios", "apple:ios-test-build", "apple:ios-test"] {
        let owner = config.rules_owner(job).unwrap();
        let rules = flatten_job_rules(&config, &owner, &mut Vec::new());
        let scheduled = rules
            .iter()
            .find(|rule| rule.get("variables").is_some())
            .unwrap();
        assert_eq!(
            scheduled["variables"]["KITHARA_MACOS_TAG"].as_str(),
            Some("kithara-macos-2")
        );
        let needs = scheduled["needs"].as_sequence().unwrap();
        for shared in [
            "apple:test",
            "apple:lint",
            "deep:rtsan",
            "release:xcframework",
        ] {
            assert!(
                needs
                    .iter()
                    .any(|need| need["job"].as_str() == Some(shared)),
                "{job} misses {shared}"
            );
        }
        assert!(
            !needs
                .iter()
                .any(|need| need["job"].as_str() == Some("release:framework-snapshot"))
        );
        if job == "apple:ios-test-build" {
            assert!(
                needs
                    .iter()
                    .any(|need| need["job"].as_str() == Some("apple:ios"))
            );
        }
        if job == "apple:ios-test" {
            let producer_needs: Vec<_> = needs
                .iter()
                .filter(|need| need["job"].as_str() == Some("apple:ios-test-build"))
                .collect();
            assert_eq!(producer_needs.len(), 1);
            assert_eq!(producer_needs[0]["artifacts"].as_bool(), Some(true));
        }
        let expected_group = (job == "apple:ios-test").then_some("kithara-mac-measured");
        assert_eq!(
            config
                .effective_value(job, "resource_group")
                .as_ref()
                .and_then(Value::as_str),
            expected_group,
            "{job}"
        );
    }
}

#[test]
fn full_manual_rules_accept_the_same_normalized_scope_as_the_selector() {
    let config = GitlabConfig::load(&workspace_root());
    for only in ["all", " all ", "\tall\n", "all all"] {
        let env = BTreeMap::from([
            ("KITHARA_ONLY", only),
            ("KITHARA_PIPELINE_KIND", "platforms"),
        ]);
        for job in ["linux:lint", "apple:lint", "apple:test"] {
            let decision = effective_rule_decision(&config, job, &env, None).unwrap();
            assert_ne!(decision.when.as_deref(), Some("manual"));
            assert_eq!(decision.allow_failure, Some(false));
        }
    }
}

#[test]
fn frozen_scheduled_devices_keep_their_device_binding_and_needs() {
    let config = GitlabConfig::load(&workspace_root());
    for (job, admit) in [
        ("apple:ios", "KITHARA_ADMIT_APPLE_IOS"),
        ("apple:ios-test-build", "KITHARA_ADMIT_APPLE_IOS_TEST"),
        ("apple:ios-test", "KITHARA_ADMIT_APPLE_IOS_TEST"),
    ] {
        let unverified = BTreeMap::from([
            ("KITHARA_PIPELINE_KIND", "nightly"),
            ("KITHARA_PLAN_GENERATION", "generation"),
            ("KITHARA_SHARED_MACOS_TAG", "kithara-macos-1"),
            (admit, "1"),
        ]);
        assert!(
            effective_rule_decision(&config, job, &unverified, None).is_none(),
            "{job} must reject unverified frozen nightly admission"
        );
        let mut env = BTreeMap::from([
            ("KITHARA_PIPELINE_KIND", "nightly"),
            ("KITHARA_PLAN_VERIFIED", "1"),
            ("KITHARA_PLAN_GENERATION", "generation"),
            ("KITHARA_SHARED_MACOS_TAG", "kithara-macos-1"),
            (admit, "1"),
        ]);
        let owner = config.rules_owner(job).unwrap();
        let rules = flatten_job_rules(&config, &owner, &mut Vec::new());
        let selected = rules
            .iter()
            .find(|rule| super::eval_gitlab_if(rule["if"].as_str().unwrap(), &env))
            .unwrap();
        assert_eq!(
            selected["variables"]["KITHARA_MACOS_TAG"].as_str(),
            Some("kithara-macos-2")
        );
        assert!(selected["needs"].as_sequence().is_some());
        assert_eq!(selected["interruptible"].as_bool(), Some(true));
        env.insert(admit, "0");
        assert!(effective_rule_decision(&config, job, &env, None).is_none());
    }
    let dispatch = super::yaml(workspace_root().join(".gitlab-ci.yml"));
    assert!(
        dispatch["dispatch:nightly"]["variables"]
            .get("KITHARA_MACOS_TAG")
            .is_none()
    );
    assert_eq!(
        dispatch["dispatch:nightly"]["variables"]["KITHARA_SHARED_MACOS_TAG"].as_str(),
        Some("kithara-macos-1")
    );
    let pipeline = super::yaml(workspace_root().join(".gitlab/ci/pipeline.yml"));
    assert_eq!(
        pipeline["variables"]["KITHARA_MACOS_TAG"].as_str(),
        Some("kithara-macos"),
        "job tags do not expand nested variables; KITHARA_MACOS_TAG must stay literal"
    );
    assert!(
        pipeline["workflow"]["rules"]
            .as_sequence()
            .unwrap()
            .iter()
            .any(|rule| {
                rule["if"].as_str() == Some("$KITHARA_SHARED_MACOS_TAG == \"kithara-macos-1\"")
                    && rule["variables"]["KITHARA_MACOS_TAG"].as_str() == Some("kithara-macos-1")
            }),
        "scheduled pipelines must map KITHARA_SHARED_MACOS_TAG to a literal KITHARA_MACOS_TAG in workflow rules"
    );
}

#[test]
fn frozen_validation_cannot_admit_signing_even_with_a_forwarded_signing_flag() {
    let config = GitlabConfig::load(&workspace_root());
    for kind in ["platforms", "branch", "nightly", "release"] {
        let env = BTreeMap::from([
            ("KITHARA_PIPELINE_KIND", kind),
            ("KITHARA_PLAN_VERIFIED", "1"),
            ("KITHARA_PLAN_GENERATION", "generation"),
            ("KITHARA_ADMIT_RELEASE_APP", "1"),
            ("KITHARA_VERIFY_RELEASE_LANES", "1"),
            ("CI_COMMIT_REF_PROTECTED", "true"),
        ]);
        assert!(effective_rule_decision(&config, "release:app", &env, None).is_none());
    }
    let nightly = BTreeMap::from([("KITHARA_PIPELINE_KIND", "nightly")]);
    assert_eq!(
        effective_rule_decision(&config, "release:app", &nightly, None)
            .unwrap()
            .interruptible,
        Some(false)
    );
}

#[test]
fn review_coverage_precedence_preserves_gpu_mr_android_manual_and_ios_repeats() {
    let config = GitlabConfig::load(&workspace_root());

    // 1. Android build manual offer precedes .platform-android exclusion on review kinds.
    for kind in ["branch", "merge-request", "quarantine"] {
        let env = BTreeMap::from([("KITHARA_PIPELINE_KIND", kind)]);
        let decision = effective_rule_decision(&config, "android:build", &env, None)
            .unwrap_or_else(|| panic!("android:build must be offered manually on {kind}"));
        assert_eq!(decision.when.as_deref(), Some("manual"));
        assert_eq!(decision.allow_failure, Some(true));
        assert_eq!(decision.interruptible, Some(true));
    }

    // 2. Residual iOS consumer honors repeated-jobs filtering while its producer survives.
    let unrelated_repeat = BTreeMap::from([
        ("KITHARA_PIPELINE_KIND", "quarantine"),
        ("KITHARA_QUARANTINE_JOBS", "^(linux:lint)$"),
    ]);
    assert!(
        effective_rule_decision(&config, "apple:ios-test", &unrelated_repeat, None).is_none(),
        "apple:ios-test consumer must not run on unrelated repeats"
    );
    assert!(
        effective_rule_decision(&config, "apple:ios-test-build", &unrelated_repeat, None).is_some(),
        "apple:ios-test-build producer stays available for dependent repeats"
    );
    let ios_repeat = BTreeMap::from([
        ("KITHARA_PIPELINE_KIND", "quarantine"),
        ("KITHARA_QUARANTINE_JOBS", "^(apple:ios-test)$"),
    ]);
    assert!(effective_rule_decision(&config, "apple:ios-test", &ios_repeat, None).is_some());
    assert!(effective_rule_decision(&config, "apple:ios-test-build", &ios_repeat, None).is_some());
}

#[test]
fn manual_ios_admits_its_framework_producer() {
    let config = GitlabConfig::load(&workspace_root());
    let env = BTreeMap::from([
        ("KITHARA_ONLY", "apple-ios"),
        ("KITHARA_PIPELINE_KIND", "platforms"),
    ]);
    for job in ["apple:ios", "apple:xcframework"] {
        let decision = effective_rule_decision(&config, job, &env, None).unwrap();
        assert_ne!(decision.when.as_deref(), Some("manual"));
        assert_eq!(decision.allow_failure, Some(false));
    }
}

#[test]
fn release_build_verification_requires_both_opt_in_and_a_protected_ref() {
    let config = GitlabConfig::load(&workspace_root());
    for (enabled, protected, admitted) in [
        ("1", "true", true),
        ("0", "true", false),
        ("1", "false", false),
    ] {
        let env = BTreeMap::from([
            ("KITHARA_PIPELINE_KIND", "platforms"),
            ("KITHARA_VERIFY_RELEASE_LANES", enabled),
            ("CI_COMMIT_REF_PROTECTED", protected),
        ]);
        for job in [
            "release:xcframework",
            "release:docs",
            "release:wasm",
            "release:android",
        ] {
            assert_eq!(
                effective_rule_decision(&config, job, &env, None).is_some(),
                admitted,
                "{job}"
            );
        }
    }
}

#[test]
fn needs_never_reference_a_later_stage() {
    let root = workspace_root();
    let pipeline = super::yaml(root.join(".gitlab/ci/pipeline.yml"));
    let stage_index: BTreeMap<String, usize> = pipeline["stages"]
        .as_sequence()
        .expect("pipeline.yml declares stages")
        .iter()
        .enumerate()
        .map(|(index, stage)| {
            (
                stage.as_str().expect("stage name is a string").to_owned(),
                index,
            )
        })
        .collect();

    let config = GitlabConfig::load(&root);
    let mut checked_edges = 0usize;

    for job in config.mapping_names() {
        if job.starts_with('.') {
            continue;
        }
        let Some(job_stage) = config
            .effective_value(job, "stage")
            .and_then(|value| value.as_str().map(str::to_owned))
        else {
            continue;
        };
        let job_stage_index = *stage_index
            .get(&job_stage)
            .unwrap_or_else(|| panic!("`{job}` uses unknown stage `{job_stage}`"));

        let mut need_lists: Vec<Vec<serde_yaml_ng::Value>> = Vec::new();
        if let Some(needs) = config
            .effective_value(job, "needs")
            .and_then(|value| value.as_sequence().cloned())
        {
            need_lists.push(needs);
        }
        if let Some(owner) = config.rules_owner(job) {
            for rule in flatten_job_rules(&config, &owner, &mut Vec::new()) {
                if let Some(needs) = rule
                    .get("needs")
                    .and_then(serde_yaml_ng::Value::as_sequence)
                {
                    need_lists.push(needs.clone());
                }
            }
        }

        for needs in need_lists {
            for need in needs {
                let dep = need
                    .as_str()
                    .or_else(|| need.get("job").and_then(serde_yaml_ng::Value::as_str))
                    .unwrap_or_else(|| panic!("`{job}` has malformed need: {need:?}"));
                let dep_stage = config
                    .effective_value(dep, "stage")
                    .and_then(|value| value.as_str().map(str::to_owned))
                    .unwrap_or_else(|| panic!("`{job}` needs `{dep}` which has no stage"));
                let dep_stage_index = *stage_index
                    .get(&dep_stage)
                    .unwrap_or_else(|| panic!("`{dep}` uses unknown stage `{dep_stage}`"));
                assert!(
                    dep_stage_index <= job_stage_index,
                    "`{job}` (stage `{job_stage}`) cannot depend on `{dep}` in later stage `{dep_stage}`"
                );
                checked_edges += 1;
            }
        }
    }

    assert!(checked_edges > 0, "no GitLab needs edges were validated");
}
