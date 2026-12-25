use std::collections::{BTreeMap, BTreeSet};

use serde_yaml_ng::Value;

use super::{
    EffectiveRuleDecision, GitlabConfig, POOL_TAG, assert_automatic_when, declared_kinds,
    effective_rule_decision, lane_catalog, mapping, rule_kinds, workspace_root, yaml,
};

pub(super) const REVIEW_KINDS: [&str; 3] = ["branch", "merge-request", "quarantine"];
const MAC_TAG_PREFIX: &str = "kithara-macos";
const REUSE_RULES: &str = ".reused-from-draft";
const REPEAT_RULES: &str = ".repeated-jobs";

/// Every job a pipeline file defines: a visible name with a script.
pub(super) fn jobs(config: &GitlabConfig) -> Vec<&str> {
    config
        .documents
        .iter()
        .flat_map(|document| mapping(document, "a GitLab pipeline file"))
        .filter_map(|(name, job)| {
            let name = name.as_str()?;
            let runs = job.as_mapping()?.contains_key("script");
            (runs && !name.starts_with('.')).then_some(name)
        })
        .collect()
}

fn tags(config: &GitlabConfig, job: &str) -> Vec<String> {
    config
        .effective_value(job, "tags")
        .and_then(|tags| tags.as_sequence().cloned())
        .unwrap_or_default()
        .iter()
        .map(|tag| match tag.as_str().expect("a runner tag") {
            "$KITHARA_MACOS_TAG" => "kithara-macos".to_owned(),
            tag => tag.to_owned(),
        })
        .collect()
}

fn on_mac(config: &GitlabConfig, job: &str) -> bool {
    tags(config, job)
        .iter()
        .any(|tag| tag.starts_with(MAC_TAG_PREFIX) || tag == "kithara-apple-device")
}

fn in_review(config: &GitlabConfig, job: &str) -> bool {
    let kinds = config.admitted_kinds(job);
    REVIEW_KINDS.iter().any(|kind| kinds.contains(*kind))
}

fn automatic(config: &GitlabConfig, job: &str) -> bool {
    config
        .effective_value(job, "when")
        .as_ref()
        .and_then(Value::as_str)
        != Some("manual")
}

pub(super) fn needs(config: &GitlabConfig, job: &str) -> Vec<Value> {
    config
        .effective_value(job, "needs")
        .and_then(|needs| needs.as_sequence().cloned())
        .unwrap_or_default()
}

pub(super) fn needed_job(need: &Value) -> &str {
    need.as_str()
        .or_else(|| need.get("job").and_then(Value::as_str))
        .expect("a need names a job")
}

/// Whether a job's rules, or any rules they reference, carry `owner`'s.
fn references_rules(config: &GitlabConfig, rules_owner: &str, owner: &str) -> bool {
    config.definition(rules_owner)["rules"]
        .as_sequence()
        .expect("rules are a sequence")
        .iter()
        .any(|rule| match rule {
            Value::Tagged(reference) => {
                let target = reference.value[0]
                    .as_str()
                    .expect("GitLab reference owner is a string");
                target == owner || references_rules(config, target, owner)
            }
            _ => false,
        })
}

#[test]
fn review_mac_jobs_wait_only_for_data() {
    let config = GitlabConfig::load(&workspace_root());
    let mut checked = 0;
    for job in jobs(&config) {
        if !on_mac(&config, job) || !in_review(&config, job) || !automatic(&config, job) {
            continue;
        }
        checked += 1;
        for need in needs(&config, job) {
            let downloads = need.get("artifacts").and_then(Value::as_bool) == Some(true);
            assert!(
                downloads || needed_job(&need) == "catalog:manual",
                "`{job}` waits for `{}` without downloading its artifacts",
                needed_job(&need)
            );
        }
    }
    assert!(checked > 0, "no review Mac job was checked");
}

#[test]
fn no_linux_job_waits_for_a_mac_job() {
    let config = GitlabConfig::load(&workspace_root());
    for job in jobs(&config) {
        // `verdict` runs on the Linux pool precisely to keep verdict aggregation
        // off the Mac slots; it must wait for the Apple JUnit reports it judges.
        if job == "verdict" || !tags(&config, job).iter().any(|tag| tag == POOL_TAG) {
            continue;
        }
        for need in needs(&config, job) {
            let needed = needed_job(&need);
            assert!(
                !on_mac(&config, needed),
                "Linux job `{job}` waits for Mac job `{needed}`"
            );
        }
    }
}

#[test]
fn review_mac_jobs_are_defined_longest_chain_first() {
    let order = [
        "apple:net-units",
        "apple:xcframework",
        "apple:ios-test-build",
        "apple:ios-test",
        "apple:ios",
        "apple:test",
        "apple:lint",
    ];
    let apple = yaml(workspace_root().join(".gitlab/ci/apple.yml"));
    let defined: Vec<&str> = mapping(&apple, "the Apple pipeline file")
        .keys()
        .filter_map(Value::as_str)
        .filter(|name| order.contains(name))
        .collect();
    assert_eq!(defined, order);
}

/// Every job that downloads another's artifacts in a run of `kind`, by the
/// job it downloads them from.
fn artifact_producers(config: &GitlabConfig, kind: &str) -> BTreeSet<String> {
    jobs(config)
        .into_iter()
        .filter(|job| config.admitted_kinds_alone(job).contains(kind))
        .flat_map(|job| needs(config, job))
        .filter(|need| {
            need.get("artifacts").and_then(Value::as_bool) == Some(true)
                && need.get("optional").and_then(Value::as_bool) != Some(true)
        })
        .map(|need| needed_job(&need).to_owned())
        .collect()
}

/// Whether `owner`'s rules, or any they reference, leave a run of `kind` to
/// start the job by hand.
fn manual_in(config: &GitlabConfig, owner: &str, kind: &str) -> bool {
    config.definition(owner)["rules"]
        .as_sequence()
        .expect("rules are a sequence")
        .iter()
        .any(|rule| match rule {
            Value::Tagged(reference) => manual_in(
                config,
                reference.value[0]
                    .as_str()
                    .expect("GitLab reference owner is a string"),
                kind,
            ),
            Value::Mapping(rule) => {
                rule.get("when").and_then(Value::as_str) == Some("manual")
                    && rule_kinds(
                        rule.get("if").and_then(Value::as_str).unwrap_or_default(),
                        true,
                    )
                    .contains(&kind)
            }
            _ => false,
        })
}

/// Whether `owner`'s rules reach `target`'s before any rule that admits a run
/// of `kind`: a refusal placed after an admission never fires.
fn refuses_first(config: &GitlabConfig, owner: &str, target: &str, kind: &str) -> Option<bool> {
    for rule in config.definition(owner)["rules"]
        .as_sequence()
        .expect("rules are a sequence")
    {
        match rule {
            Value::Tagged(reference) => {
                let referenced = reference.value[0]
                    .as_str()
                    .expect("GitLab reference owner is a string");
                if referenced == target {
                    return Some(true);
                }
                if let Some(first) = refuses_first(config, referenced, target, kind) {
                    return Some(first);
                }
            }
            Value::Mapping(rule) => {
                let admits = rule.get("when").and_then(Value::as_str) != Some("never")
                    && rule_kinds(
                        rule.get("if").and_then(Value::as_str).unwrap_or_default(),
                        true,
                    )
                    .contains(&kind);
                if admits {
                    return Some(false);
                }
            }
            _ => panic!("`{owner}` has an invalid rule"),
        }
    }
    None
}

fn carries_reuse(config: &GitlabConfig, job: &str) -> bool {
    config
        .rules_owner(job)
        .is_some_and(|owner| references_rules(config, &owner, REUSE_RULES))
}

fn jobs_carrying_reuse(config: &GitlabConfig) -> BTreeSet<String> {
    jobs(config)
        .into_iter()
        .filter(|job| carries_reuse(config, job))
        .map(str::to_owned)
        .collect()
}

/// Jobs a draft already answered. They are automatic in `branch` and
/// `quarantine`, use the same args, skip draft narrowing, and expose no
/// downstream artifacts.
fn jobs_the_draft_answered(
    config: &GitlabConfig,
    catalog: &toml::Table,
    gitlab_only: bool,
) -> BTreeSet<String> {
    let producers = artifact_producers(config, "quarantine");
    let mut answered = BTreeSet::new();
    for (job, lane) in config.lane_jobs() {
        let Some(entry) = catalog.get(lane.as_str()) else {
            continue;
        };
        let admitted = if gitlab_only {
            config.admitted_kinds_alone(&job)
        } else {
            config.admitted_kinds(&job)
        };
        let mut placed = declared_kinds(entry);
        if gitlab_only {
            placed.extend(
                entry
                    .get("kinds_github")
                    .and_then(toml::Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(toml::Value::as_str)
                    .map(str::to_owned),
            );
            if placed.contains("merge-request") {
                placed.insert("quarantine".to_owned());
            }
        }
        let in_both = ["branch", "quarantine"]
            .iter()
            .all(|kind| admitted.contains(*kind) && placed.contains(*kind));
        let owner = config.rules_owner(&job).expect("an admitted job has rules");
        let manual = ["branch", "quarantine"]
            .iter()
            .any(|kind| manual_in(config, &owner, kind));
        if !in_both || manual || producers.contains(&job) {
            continue;
        }
        let steps = entry["steps"].as_array().expect("lane steps are an array");
        let same_plan = steps.iter().all(|step| {
            let args = |kind: &str| {
                step.get("args_by_kind")
                    .and_then(|by_kind| by_kind.get(kind))
                    .unwrap_or_else(|| &step["args"])
                    .clone()
            };
            let program = step
                .get("program")
                .or_else(|| entry.get("program"))
                .and_then(toml::Value::as_str)
                .unwrap_or_default();
            let ready = args("quarantine");
            let suite = program == "just"
                && ready.as_array().is_some_and(|args| {
                    matches!(args.as_slice(), [test, run, ..]
                        if test.as_str() == Some("test") && run.as_str() == Some("run"))
                });
            args("branch") == ready && !suite
        });
        if same_plan {
            answered.insert(job);
        }
    }
    answered
}

fn quarantine_env(reused: bool) -> BTreeMap<&'static str, &'static str> {
    let mut env = BTreeMap::from([
        ("KITHARA_PIPELINE_KIND", "quarantine"),
        ("KITHARA_QUARANTINE_SHA", "head"),
        ("KITHARA_QUARANTINE_BASE_SHA", "base"),
    ]);
    if reused {
        env.insert("KITHARA_QUARANTINE_REUSED", "1");
    }
    env
}

fn draft_jobs_pattern(jobs: &BTreeSet<String>) -> String {
    format!(
        "/^({})$/",
        jobs.iter().cloned().collect::<Vec<_>>().join("|")
    )
}

fn scheduled(
    config: &GitlabConfig,
    job: &str,
    env: &BTreeMap<&str, &str>,
) -> Option<EffectiveRuleDecision> {
    effective_rule_decision(config, job, env, Some(&["README.md"]))
}

fn assert_blocking(decision: &EffectiveRuleDecision, job: &str) {
    assert_automatic_when(decision.when.as_deref(), job);
    assert_ne!(
        decision.allow_failure,
        Some(true),
        "`{job}` must keep blocking the ready run"
    );
}

/// A ready run skips the jobs its draft already ran on the same merge tree.
/// Those jobs are admitted in both kinds with matching args, no draft
/// narrowing, and no downstream artifacts.
#[test]
fn a_ready_run_skips_exactly_the_jobs_its_draft_answered_for() {
    let root = workspace_root();
    let config = GitlabConfig::load(&root);
    let catalog = lane_catalog(&root);
    let reused = jobs_carrying_reuse(&config);
    let split = jobs_the_draft_answered(&config, &catalog, false);
    let gitlab_only = jobs_the_draft_answered(&config, &catalog, true);

    assert!(!split.is_empty(), "the split profile has no reusable jobs");
    assert!(
        !gitlab_only.is_empty(),
        "the GitLab-only profile has no reusable jobs"
    );
    let eligible = split.union(&gitlab_only).cloned().collect::<BTreeSet<_>>();
    assert_eq!(
        reused, eligible,
        "reuse rules must match exact eligibility across both profiles"
    );
}

/// A same-head green draft becoming ready sets `KITHARA_QUARANTINE_REUSED`.
/// Jobs the draft answered are not created. The iOS jobs stay: a draft never
/// runs them, so reuse must not drop that ready delta or stop it blocking.
#[test]
fn a_same_head_ready_run_reuses_draft_answered_jobs_and_still_runs_ios() {
    let root = workspace_root();
    let config = GitlabConfig::load(&root);
    let catalog = lane_catalog(&root);
    let fresh = quarantine_env(false);
    let answered = jobs_the_draft_answered(&config, &catalog, false);
    let draft_jobs = draft_jobs_pattern(&answered);
    let mut reused = quarantine_env(true);
    reused.insert("KITHARA_QUARANTINE_DRAFT_JOBS", draft_jobs.as_str());

    for job in &answered {
        assert!(
            scheduled(&config, job, &reused).is_none(),
            "a same-head ready run reuses `{job}`"
        );
        let mut missing = quarantine_env(true);
        assert!(
            scheduled(&config, job, &missing).is_some(),
            "missing draft job evidence must create `{job}`"
        );
        missing.insert("KITHARA_QUARANTINE_DRAFT_JOBS", "");
        assert!(
            scheduled(&config, job, &missing).is_some(),
            "empty draft job evidence must create `{job}`"
        );
    }

    for job in ["apple:ios", "apple:ios-test", "apple:ios-test-build"] {
        let decision = scheduled(&config, job, &reused)
            .unwrap_or_else(|| panic!("reuse must not drop `{job}`"));
        assert_blocking(&decision, job);
        assert_eq!(
            scheduled(&config, job, &fresh),
            Some(decision),
            "reuse must not change `{job}`"
        );
    }
}

/// A repeat of a rejected run creates only the jobs it names. Ready-run jobs
/// refuse unnamed repeats unless another job reads their artifacts.
#[test]
fn a_repeat_creates_only_the_jobs_it_names_and_what_they_read() {
    let config = GitlabConfig::load(&workspace_root());
    let producers = artifact_producers(&config, "quarantine");
    let mut checked = 0;
    for job in jobs(&config) {
        if !config.admitted_kinds_alone(job).contains("quarantine") {
            continue;
        }
        checked += 1;
        let owner = config
            .rules_owner(job)
            .unwrap_or_else(|| panic!("`{job}` has no rules"));
        assert_eq!(
            refuses_first(&config, &owner, REPEAT_RULES, "quarantine") == Some(true),
            !producers.contains(job),
            "`{job}`"
        );
    }
    assert!(checked > 0, "no ready-run job was checked");
}

#[test]
fn simulator_work_uses_the_general_mac_pool() {
    let config = GitlabConfig::load(&workspace_root());
    let device: BTreeSet<&str> = jobs(&config)
        .into_iter()
        .filter(|job| {
            tags(&config, job)
                .iter()
                .any(|tag| tag == "kithara-apple-device")
        })
        .collect();
    assert!(
        device.is_empty(),
        "simulator jobs must use the general pool"
    );
    for job in [
        "apple:ios",
        "apple:ios-test",
        "apple:ios-test-build",
        "apple:swift-test",
        "release:xcframework",
        "release:docs",
        "release:wasm",
        "release:framework-snapshot",
    ] {
        assert_eq!(tags(&config, job), ["kithara-macos"]);
    }
}

#[test]
fn drafts_schedule_no_apple_jobs_and_ready_runs_require_full_apple_work() {
    let config = GitlabConfig::load(&workspace_root());
    let draft = BTreeMap::from([
        ("KITHARA_PIPELINE_KIND", "branch"),
        ("KITHARA_QUARANTINE_DRAFT", "1"),
        (
            "CI_COMMIT_REF_NAME",
            "quarantine/gh/head-base/draft-attempt-1",
        ),
        ("KITHARA_PR_TESTS", "filter = \"all()\""),
    ]);
    for job in jobs(&config)
        .into_iter()
        .filter(|job| job.starts_with("apple:") || *job == "verdict")
    {
        assert!(
            scheduled(&config, job, &draft).is_none(),
            "draft schedules {job}"
        );
    }
    let reused = quarantine_env(true);
    for job in [
        "apple:lint",
        "apple:test",
        "apple:net-units",
        "apple:xcframework",
        "apple:ios-test-build",
        "apple:ios-test",
        "verdict",
    ] {
        assert!(
            scheduled(&config, job, &reused).is_some(),
            "ready reuse drops {job}"
        );
    }
}

#[test]
fn normal_main_ci_is_interruptible_and_publication_keeps_its_protection() {
    let config = GitlabConfig::load(&workspace_root());
    let env = BTreeMap::from([
        ("KITHARA_PIPELINE_KIND", "main"),
        ("KITHARA_MAIN_BEFORE_SHA", "base"),
    ]);
    for job in jobs(&config) {
        if let Some(decision) = scheduled(&config, job, &env) {
            assert_eq!(
                decision.interruptible,
                Some(job != "host:replace-binary"),
                "main job {job}"
            );
        }
    }
    for job in [
        "release:publish",
        "release:app",
        "host:provision",
        "host:replace-binary",
    ] {
        assert_eq!(
            config.effective_value(job, "interruptible"),
            Some(Value::Bool(false)),
            "{job}"
        );
    }
}

#[test]
fn draft_identity_excludes_verdict_and_full_verification_keeps_it() {
    let config = GitlabConfig::load(&workspace_root());
    for identity in [
        ("KITHARA_QUARANTINE_DRAFT", "1"),
        (
            "CI_COMMIT_REF_NAME",
            "quarantine/gh/head-base/draft-attempt-1",
        ),
    ] {
        let env = BTreeMap::from([("KITHARA_PIPELINE_KIND", "quarantine"), identity]);
        assert!(scheduled(&config, "verdict", &env).is_none());
    }
    for kind in ["quarantine", "merge-request", "main"] {
        let env = BTreeMap::from([("KITHARA_PIPELINE_KIND", kind)]);
        let decision = scheduled(&config, "verdict", &env).expect("full verdict");
        assert_eq!(decision.when.as_deref(), Some("always"), "{kind}");
        assert_ne!(decision.allow_failure, Some(true), "{kind}");
    }
}
