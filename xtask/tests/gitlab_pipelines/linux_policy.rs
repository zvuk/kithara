//! Expanded Linux provider jobs, as the runner sees them after `extends`.
//!
//! The literals below are the contract. They are not read back out of the
//! hidden templates, so a template edit cannot move the expectation with the
//! source. Identical artifact classes already live on `.linux-*-artifacts`.
//! Jobs that only look alike keep their own budget, upload set, or manual
//! offer. Catalog `timeout_minutes` is the lane budget this provider uses.
//! `path_globs` are left untouched: scheduling still reads the legacy lane
//! globs, while the comparison catalog prefers `semantics.path_globs`.

use std::collections::{BTreeMap, BTreeSet};

use serde_yaml_ng::Value;

use super::{GitlabConfig, effective_rule_decision, lane_catalog, mapping, workspace_root, yaml};

const CACHE_JSON: &str = ".ci-artifacts/cache/gitlab-$CI_JOB_ID-*.json";
const CACHE_PATHS: &[&str] = &[CACHE_JSON];
const HANG_PATHS: &[&str] = &[".ci-artifacts/hang/", CACHE_JSON];
const MUTANT_PATHS: &[&str] = &[CACHE_JSON, "target/mutants-ci"];
const RTSAN_PATHS: &[&str] = &[CACHE_JSON, "target/nextest/rtsan/junit.xml"];
const WEB_CHROMIUM_PATHS: &[&str] = &[CACHE_JSON, ".ci-artifacts/web-chromium/"];
const WEB_SIZE_PATHS: &[&str] = &[CACHE_JSON, "target/wasm-slim-result.json"];
const MIRI_PATHS: &[&str] = &[CACHE_JSON, "target/nextest/miri/junit.xml"];
const FUZZ_PATHS: &[&str] = &[CACHE_JSON, "tests/fuzz/artifacts"];
const QUALITY_ASSESS_PATHS: &[&str] = &[
    CACHE_JSON,
    "target/quality-assessment/",
    "target/quality-report/",
    "target/quality-lab/",
];
const QUALITY_SIMILARITY_PATHS: &[&str] = &[CACHE_JSON, "target/similarity"];
const QUALITY_ARCHITECTURE_PATHS: &[&str] = &[CACHE_JSON, "target/architecture"];
const QUALITY_COVERAGE_PATHS: &[&str] = &[CACHE_JSON, "target/quality-lab/", "coverage/"];
const QUALITY_HEALTH_PATHS: &[&str] =
    &[CACHE_JSON, "target/health-report.md", "target/health-logs/"];
const QUALITY_REPORT_PATHS: &[&str] = &[CACHE_JSON, "target/consolidated-quality-report.md"];
const AFFECTED_PATHS: &[&str] = &[
    CACHE_JSON,
    ".ci-artifacts/affected/",
    ".ci-artifacts/affected/hang/",
];
const LINUX_TAG: &[&str] = &["kithara-cloud-linux"];
const GPU_TAG: &[&str] = &["kithara-cloud-gpu"];
const MAC_TAG: &[&str] = &["kithara-macos"];
const LINUX_IMAGE: &str = "kithara-ci:linux-latest";
const QUALITY_REPORT_NEEDS: &[(&str, bool)] = &[
    ("linux:quality-assess", true),
    ("linux:quality-similarity", true),
    ("linux:quality-architecture", true),
    ("linux:quality-coverage-risk", true),
    ("linux:quality-health", true),
];
const PR_TESTS_SCRIPT: &[&str] = &["just ci pr-tests"];
const POOL_OFF_SCRIPT: &[&str] = &[
    "echo \"KITHARA_CI_PROFILE=gitlab-only cannot run with KITHARA_LINUX_POOL=off; enable the Linux pool or switch KITHARA_CI_PROFILE to split/github-only\" >&2; exit 1",
];
const GPU_OFF_SCRIPT: &[&str] = &[
    "echo \"GitLab has no online GPU runner pool for deep-ui (KITHARA_GPU_POOL=${KITHARA_GPU_POOL:-off}); provision kithara-cloud-gpu or run deep-ui on GitHub Actions\" >&2; exit 1",
];

/// One character per [`SCENARIOS`] entry.
///
/// `-` the job is not created, `a` automatic and interruptible, `m` manual
/// with `allow_failure`, `s` explicit `on_success` (skills on `main`).
const OFFERS: &[(&str, &str)] = &[
    ("verify", "--aaaaaaaaaa-a"),
    ("verify_reuse", "--aaaaaaa-aa-a"),
    ("skills", "---mmmmss-mm-m"),
    ("main_nightly", "--ammmma-mmm-m"),
    ("branch_main_mr", "---maaaa-mam-m"),
    ("nightly_only", "--ammmm--mmm-m"),
    ("coverage", "m-ammmm--mmm-m"),
    ("doc", "--ammaaa-mam-m"),
    ("review_nightly", "--amaaaa-mam-m"),
    ("weekly", "a--mmmm--mmm-m"),
    ("nightly_weekly", "a-ammmm--mmm-m"),
    ("quality_report", "a-a-----------"),
    ("affected", "--mmmmm--mmm-m"),
    ("deep_ui", "----------am--"),
    ("deep_ui_off", "---mmmm--m---m"),
    ("pr_tests", "-------------a"),
    ("pool_unavailable", "------------a-"),
];

const SCENARIOS: &[Scenario] = &[
    Scenario {
        kind: "weekly",
        profile: Some("gitlab-only"),
        pool: None,
        gpu: None,
        reused: false,
        pr_tests: false,
    },
    Scenario {
        kind: "weekly",
        profile: Some("split"),
        pool: None,
        gpu: None,
        reused: false,
        pr_tests: false,
    },
    Scenario {
        kind: "nightly",
        profile: Some("gitlab-only"),
        pool: None,
        gpu: None,
        reused: false,
        pr_tests: false,
    },
    Scenario {
        kind: "branch",
        profile: Some("split"),
        pool: None,
        gpu: None,
        reused: false,
        pr_tests: false,
    },
    Scenario {
        kind: "branch",
        profile: Some("gitlab-only"),
        pool: None,
        gpu: None,
        reused: false,
        pr_tests: false,
    },
    Scenario {
        kind: "merge-request",
        profile: Some("split"),
        pool: None,
        gpu: None,
        reused: false,
        pr_tests: false,
    },
    Scenario {
        kind: "merge-request",
        profile: Some("gitlab-only"),
        pool: None,
        gpu: None,
        reused: false,
        pr_tests: false,
    },
    Scenario {
        kind: "main",
        profile: Some("gitlab-only"),
        pool: None,
        gpu: None,
        reused: false,
        pr_tests: false,
    },
    Scenario {
        kind: "main",
        profile: Some("split"),
        pool: None,
        gpu: None,
        reused: false,
        pr_tests: false,
    },
    Scenario {
        kind: "branch",
        profile: Some("split"),
        pool: None,
        gpu: None,
        reused: true,
        pr_tests: false,
    },
    Scenario {
        kind: "merge-request",
        profile: Some("split"),
        pool: None,
        gpu: Some("on"),
        reused: false,
        pr_tests: false,
    },
    Scenario {
        kind: "branch",
        profile: Some("split"),
        pool: None,
        gpu: Some("on"),
        reused: false,
        pr_tests: false,
    },
    Scenario {
        kind: "nightly",
        profile: Some("gitlab-only"),
        pool: Some("off"),
        gpu: None,
        reused: false,
        pr_tests: false,
    },
    Scenario {
        kind: "branch",
        profile: Some("split"),
        pool: None,
        gpu: None,
        reused: false,
        pr_tests: true,
    },
];

#[derive(Clone, Copy)]
struct Scenario {
    kind: &'static str,
    profile: Option<&'static str>,
    pool: Option<&'static str>,
    gpu: Option<&'static str>,
    reused: bool,
    pr_tests: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Upload {
    /// No `artifacts` key after `extends`. The pipeline default is separate.
    Unset,
    Cache,
    Hang,
    Mutants,
    Rtsan,
    Custom(&'static [&'static str]),
}

#[derive(Clone, Copy)]
struct LinuxJob {
    name: &'static str,
    lane: Option<&'static str>,
    minutes: i64,
    pattern: &'static str,
    tags: &'static [&'static str],
    image: Option<&'static str>,
    upload: Upload,
    needs: &'static [(&'static str, bool)],
    script: Option<&'static [&'static str]>,
}

const fn pool(
    name: &'static str,
    lane_name: &'static str,
    minutes: i64,
    pattern: &'static str,
    upload: Upload,
) -> LinuxJob {
    LinuxJob {
        name,
        lane: Some(lane_name),
        minutes,
        pattern,
        tags: LINUX_TAG,
        image: Some(LINUX_IMAGE),
        upload,
        needs: &[],
        script: None,
    }
}

const fn guard(
    name: &'static str,
    minutes: i64,
    pattern: &'static str,
    tags: &'static [&'static str],
    image: Option<&'static str>,
    script: &'static [&'static str],
) -> LinuxJob {
    LinuxJob {
        name,
        lane: None,
        minutes,
        pattern,
        tags,
        image,
        upload: Upload::Unset,
        needs: &[],
        script: Some(script),
    }
}

const JOBS: &[LinuxJob] = &[
    guard(
        "linux:pr-tests",
        10,
        "pr_tests",
        LINUX_TAG,
        Some(LINUX_IMAGE),
        PR_TESTS_SCRIPT,
    ),
    guard(
        "linux:pool-unavailable",
        5,
        "pool_unavailable",
        MAC_TAG,
        None,
        POOL_OFF_SCRIPT,
    ),
    pool(
        "linux:lint",
        "linux-lint",
        60,
        "verify_reuse",
        Upload::Unset,
    ),
    pool("linux:skills", "skills", 15, "skills", Upload::Unset),
    pool(
        "linux:tooling",
        "linux-tooling",
        180,
        "verify",
        Upload::Hang,
    ),
    pool(
        "linux:deps-features-workspace",
        "deps-features-workspace",
        60,
        "main_nightly",
        Upload::Cache,
    ),
    pool(
        "linux:deps-features-invariants",
        "deps-features-invariants",
        60,
        "main_nightly",
        Upload::Cache,
    ),
    pool(
        "linux:deps-features-invariants-rest",
        "deps-features-invariants-rest",
        60,
        "main_nightly",
        Upload::Cache,
    ),
    pool(
        "linux:web-chromium",
        "web-chromium",
        60,
        "branch_main_mr",
        Upload::Custom(WEB_CHROMIUM_PATHS),
    ),
    pool(
        "linux:web-firefox",
        "web-firefox",
        60,
        "nightly_only",
        Upload::Cache,
    ),
    pool(
        "linux:web-size",
        "web-size",
        30,
        "branch_main_mr",
        Upload::Custom(WEB_SIZE_PATHS),
    ),
    pool(
        "linux:deep-rtsan-fast",
        "deep-rtsan-fast",
        120,
        "review_nightly",
        Upload::Rtsan,
    ),
    pool(
        "linux:deep-rtsan-file",
        "deep-rtsan-file",
        120,
        "review_nightly",
        Upload::Rtsan,
    ),
    pool(
        "linux:deep-rtsan-hls",
        "deep-rtsan-hls",
        120,
        "review_nightly",
        Upload::Rtsan,
    ),
    pool(
        "linux:deep-miri",
        "deep-miri",
        60,
        "weekly",
        Upload::Custom(MIRI_PATHS),
    ),
    pool(
        "linux:deep-fuzz",
        "deep-fuzz",
        90,
        "nightly_weekly",
        Upload::Custom(FUZZ_PATHS),
    ),
    pool(
        "linux:deep-mutants-stream",
        "deep-mutants-stream",
        60,
        "weekly",
        Upload::Mutants,
    ),
    pool(
        "linux:deep-mutants-playback",
        "deep-mutants-playback",
        90,
        "weekly",
        Upload::Mutants,
    ),
    pool(
        "linux:deep-mutants-analysis",
        "deep-mutants-analysis",
        60,
        "weekly",
        Upload::Mutants,
    ),
    pool(
        "linux:deep-mutants-ui",
        "deep-mutants-ui",
        360,
        "weekly",
        Upload::Mutants,
    ),
    pool(
        "linux:secrets",
        "linux-secrets",
        15,
        "main_nightly",
        Upload::Cache,
    ),
    pool(
        "linux:check",
        "linux-check",
        60,
        "main_nightly",
        Upload::Cache,
    ),
    pool(
        "linux:wasm",
        "linux-wasm",
        60,
        "branch_main_mr",
        Upload::Cache,
    ),
    pool(
        "linux:test-simulated-clock",
        "linux-test-simulated-clock",
        120,
        "branch_main_mr",
        Upload::Hang,
    ),
    pool("linux:doc", "linux-doc", 180, "doc", Upload::Hang),
    pool(
        "linux:loom",
        "linux-loom",
        180,
        "nightly_only",
        Upload::Hang,
    ),
    pool(
        "linux:harness",
        "linux-harness",
        180,
        "review_nightly",
        Upload::Hang,
    ),
    pool(
        "linux:fixtures",
        "linux-fixtures",
        180,
        "review_nightly",
        Upload::Hang,
    ),
    pool(
        "linux:broadcast",
        "linux-broadcast",
        180,
        "review_nightly",
        Upload::Hang,
    ),
    pool(
        "linux:net-host",
        "linux-net-host",
        60,
        "branch_main_mr",
        Upload::Hang,
    ),
    pool(
        "linux:integration-regressions",
        "linux-integration-regressions",
        180,
        "nightly_only",
        Upload::Hang,
    ),
    pool(
        "linux:selenium-firefox",
        "linux-selenium-firefox",
        180,
        "nightly_only",
        Upload::Hang,
    ),
    pool(
        "linux:coverage",
        "linux-coverage",
        120,
        "coverage",
        Upload::Cache,
    ),
    pool(
        "linux:arch",
        "linux-arch",
        30,
        "branch_main_mr",
        Upload::Cache,
    ),
    pool(
        "linux:msrv",
        "linux-msrv",
        60,
        "branch_main_mr",
        Upload::Cache,
    ),
    pool(
        "linux:perf-memory",
        "linux-perf-memory",
        60,
        "branch_main_mr",
        Upload::Cache,
    ),
    pool(
        "linux:test-real-clock",
        "linux-test-real-clock",
        120,
        "branch_main_mr",
        Upload::Hang,
    ),
    pool(
        "linux:usdt",
        "linux-usdt",
        60,
        "branch_main_mr",
        Upload::Hang,
    ),
    pool(
        "linux:quality-assess",
        "quality-assess",
        360,
        "nightly_weekly",
        Upload::Custom(QUALITY_ASSESS_PATHS),
    ),
    pool(
        "linux:quality-similarity",
        "quality-similarity",
        120,
        "nightly_weekly",
        Upload::Custom(QUALITY_SIMILARITY_PATHS),
    ),
    pool(
        "linux:quality-architecture",
        "quality-architecture",
        120,
        "nightly_weekly",
        Upload::Custom(QUALITY_ARCHITECTURE_PATHS),
    ),
    pool(
        "linux:quality-coverage-risk",
        "quality-coverage-risk",
        240,
        "nightly_weekly",
        Upload::Custom(QUALITY_COVERAGE_PATHS),
    ),
    pool(
        "linux:quality-health",
        "quality-health",
        120,
        "nightly_weekly",
        Upload::Custom(QUALITY_HEALTH_PATHS),
    ),
    LinuxJob {
        name: "linux:quality-report",
        lane: Some("quality-report"),
        minutes: 30,
        pattern: "quality_report",
        tags: LINUX_TAG,
        image: Some(LINUX_IMAGE),
        upload: Upload::Custom(QUALITY_REPORT_PATHS),
        needs: QUALITY_REPORT_NEEDS,
        script: None,
    },
    pool(
        "linux:deep-affected-parity",
        "deep-affected-parity",
        180,
        "affected",
        Upload::Custom(AFFECTED_PATHS),
    ),
    LinuxJob {
        name: "linux:deep-ui",
        lane: Some("deep-ui"),
        minutes: 120,
        pattern: "deep_ui",
        tags: GPU_TAG,
        image: Some(LINUX_IMAGE),
        upload: Upload::Cache,
        needs: &[],
        script: None,
    },
    guard(
        "linux:deep-ui-unavailable",
        5,
        "deep_ui_off",
        LINUX_TAG,
        Some(LINUX_IMAGE),
        GPU_OFF_SCRIPT,
    ),
];

#[test]
fn linux_pool_jobs_keep_distinct_budgets_manual_offers_and_artifact_classes() {
    for (_, offers) in OFFERS {
        assert_eq!(offers.len(), SCENARIOS.len(), "{offers}");
    }
    let patterns: BTreeSet<&str> = OFFERS.iter().map(|(name, _)| *name).collect();
    assert_eq!(patterns.len(), OFFERS.len(), "offer patterns are unique");

    let root = workspace_root();
    let config = GitlabConfig::load(&root);
    let lanes = lane_catalog(&root);
    let document = yaml(root.join(".gitlab/ci/linux.yml"));
    let declared: BTreeSet<&str> = mapping(&document, "linux provider jobs")
        .keys()
        .filter_map(Value::as_str)
        .filter(|name| !name.starts_with('.'))
        .collect();
    let expected: BTreeSet<&str> = JOBS.iter().map(|job| job.name).collect();
    assert_eq!(
        declared, expected,
        "linux.yml jobs and the expanded contract diverged"
    );

    let mut mutant_minutes = Vec::new();
    for job in JOBS {
        assert_expanded(&config, &lanes, job);
        assert_offers(&config, job);
        if job.upload == Upload::Mutants {
            mutant_minutes.push(job.minutes);
        }
    }
    assert_eq!(
        mutant_minutes,
        [60, 90, 60, 360],
        "mutant lanes share one artifact class and keep separate budgets"
    );

    let merge_request = SCENARIOS
        .iter()
        .find(|scenario| {
            scenario.kind == "merge-request"
                && scenario.profile == Some("split")
                && scenario.gpu.is_none()
                && !scenario.reused
                && !scenario.pr_tests
        })
        .expect("merge-request review scenario");
    let touched = scenario_env(merge_request);
    let skills = effective_rule_decision(
        &config,
        "linux:skills",
        &touched,
        Some(&["docs/skills/commit/SKILL.md"]),
    )
    .expect("a skills change on a merge request runs the lane");
    assert_eq!(skills.when, None);
    assert_eq!(skills.allow_failure, None);
    assert_eq!(skills.interruptible, Some(true));
}

#[test]
fn provider_job_graph_keeps_splits_the_catalog_does_not_execute() {
    let root = workspace_root();
    let config = GitlabConfig::load(&root);
    let lanes = lane_catalog(&root);

    assert_eq!(
        string_list(&lanes["quality-assess"]["needs"]),
        ["linux-coverage"]
    );
    assert!(
        resolved_needs(&config, "linux:quality-assess").is_empty(),
        "quality-assess does not wait for linux:coverage in this provider"
    );
    assert_eq!(
        string_list(&lanes["quality-report"]["needs"]),
        [
            "quality-assess",
            "quality-similarity",
            "quality-architecture",
            "quality-coverage-risk",
            "quality-health",
        ]
    );
    assert_eq!(
        resolved_needs(&config, "linux:quality-report"),
        QUALITY_REPORT_NEEDS
            .iter()
            .map(|&(name, artifacts)| (name.to_owned(), artifacts))
            .collect::<Vec<_>>()
    );

    assert_eq!(
        lanes["linux-coverage"]["artifact"]["path"].as_str(),
        Some("coverage/lcov.info\ncoverage/cobertura.xml")
    );
    assert_eq!(resolved_paths(&config, "linux:coverage"), CACHE_PATHS);

    for job in JOBS.iter().filter(|job| job.upload == Upload::Hang) {
        let lane = job.lane.expect("hang upload belongs to a lane");
        let artifact = &lanes[lane]["artifact"];
        assert_eq!(artifact["path"].as_str(), Some(".ci-artifacts/hang"));
        assert_eq!(artifact["when"].as_str(), Some("failure"));
        assert_eq!(resolved_paths(&config, job.name), HANG_PATHS);
        assert_eq!(resolved_when(&config, job.name), "always");
    }

    for job in JOBS.iter().filter(|job| job.upload == Upload::Mutants) {
        let lane = job.lane.expect("mutant upload belongs to a lane");
        let artifact = &lanes[lane]["artifact"];
        assert_eq!(artifact["path"].as_str(), Some("target/mutants-ci"));
        assert!(
            artifact.get("when").is_none(),
            "{lane} catalog artifact has no when; the job uploads always"
        );
        assert_eq!(resolved_when(&config, job.name), "always");
    }
}

fn assert_expanded(config: &GitlabConfig, lanes: &toml::Table, job: &LinuxJob) {
    assert_eq!(
        resolved_text(config, job.name, "stage").as_deref(),
        Some("linux"),
        "{}",
        job.name
    );
    assert_eq!(
        resolved_text(config, job.name, "timeout").as_deref(),
        Some(timeout_label(job.minutes).as_str()),
        "{}",
        job.name
    );
    assert_eq!(
        resolved_bool(config, job.name, "interruptible"),
        Some(true),
        "{}",
        job.name
    );
    assert!(
        config.effective_value(job.name, "allow_failure").is_none(),
        "{} keeps allow_failure on the matching rule",
        job.name
    );
    assert_eq!(resolved_tags(config, job.name), job.tags, "{}", job.name);
    assert_eq!(
        resolved_text(config, job.name, "image").as_deref(),
        job.image,
        "{}",
        job.name
    );
    assert_eq!(
        resolved_needs(config, job.name),
        job.needs
            .iter()
            .map(|&(name, artifacts)| (name.to_owned(), artifacts))
            .collect::<Vec<_>>(),
        "{}",
        job.name
    );
    assert_eq!(
        resolved_script(config, job.name),
        expected_script(job),
        "{}",
        job.name
    );
    match job.upload {
        Upload::Unset => assert!(
            config.effective_value(job.name, "artifacts").is_none(),
            "{} declares no artifacts of its own",
            job.name
        ),
        upload => {
            assert_eq!(resolved_when(config, job.name), "always", "{}", job.name);
            assert_eq!(
                config
                    .effective_value(job.name, "artifacts")
                    .and_then(|artifacts| {
                        artifacts
                            .get("expire_in")
                            .and_then(Value::as_str)
                            .map(str::to_owned)
                    }),
                Some("30 days".to_owned()),
                "{}",
                job.name
            );
            assert_eq!(
                resolved_paths(config, job.name),
                upload_paths(upload),
                "{}",
                job.name
            );
        }
    }

    let Some(lane_name) = job.lane else {
        assert!(
            job.script.is_some(),
            "{} is a guard with its own script",
            job.name
        );
        return;
    };
    assert!(
        job.script.is_none(),
        "{lane_name} keeps the lane invocation"
    );
    let lane = lanes
        .get(lane_name)
        .unwrap_or_else(|| panic!("catalog has no lane `{lane_name}`"));
    assert_eq!(
        lane["timeout_minutes"].as_integer(),
        Some(job.minutes),
        "{lane_name}"
    );
}

fn assert_offers(config: &GitlabConfig, job: &LinuxJob) {
    let offers = OFFERS
        .iter()
        .find_map(|(name, offers)| (*name == job.pattern).then_some(*offers))
        .unwrap_or_else(|| panic!("{} uses unknown offer `{}`", job.name, job.pattern));
    for (scenario, code) in SCENARIOS.iter().zip(offers.bytes()) {
        let env = scenario_env(scenario);
        let actual = effective_rule_decision(config, job.name, &env, Some(&["README.md"]));
        let actual = actual.as_ref().map(|decision| {
            (
                decision.when.as_deref(),
                decision.allow_failure,
                decision.interruptible,
            )
        });
        assert_eq!(
            actual,
            expected_offer(code),
            "{} on {} profile {:?} pool {:?} gpu {:?} reused {} pr_tests {}",
            job.name,
            scenario.kind,
            scenario.profile,
            scenario.pool,
            scenario.gpu,
            scenario.reused,
            scenario.pr_tests,
        );
    }
}

type OfferOutcome = Option<(Option<&'static str>, Option<bool>, Option<bool>)>;

fn expected_offer(code: u8) -> OfferOutcome {
    match code {
        b'-' => None,
        b'a' => Some((None, None, Some(true))),
        b'm' => Some((Some("manual"), Some(true), Some(true))),
        b's' => Some((Some("on_success"), None, Some(true))),
        _ => panic!("unknown offer code {}", code as char),
    }
}

fn scenario_env(scenario: &Scenario) -> BTreeMap<&'static str, &'static str> {
    let mut env = BTreeMap::from([
        ("KITHARA_PIPELINE_KIND", scenario.kind),
        ("KITHARA_MERGE_REQUEST_BASE_SHA", "base"),
        ("KITHARA_QUARANTINE_BASE_SHA", "base"),
    ]);
    if let Some(profile) = scenario.profile {
        env.insert("KITHARA_CI_PROFILE", profile);
    }
    if let Some(pool) = scenario.pool {
        env.insert("KITHARA_LINUX_POOL", pool);
    }
    if let Some(gpu) = scenario.gpu {
        env.insert("KITHARA_GPU_POOL", gpu);
    }
    if scenario.reused {
        env.insert("KITHARA_QUARANTINE_REUSED", "1");
    }
    if scenario.pr_tests {
        env.insert("KITHARA_PR_TESTS", "wasm");
    }
    env
}

fn expected_script(job: &LinuxJob) -> Vec<String> {
    job.script.map_or_else(
        || {
            let lane = job.lane.expect("a lane job names its lane");
            vec![format!(
                "just ci lane {lane} --kind \"$KITHARA_PIPELINE_KIND\""
            )]
        },
        |lines| lines.iter().map(|line| (*line).to_owned()).collect(),
    )
}

fn timeout_label(minutes: i64) -> String {
    format!("{minutes} minutes")
}

fn resolved_text(config: &GitlabConfig, job: &str, key: &str) -> Option<String> {
    config
        .effective_value(job, key)
        .as_ref()
        .and_then(Value::as_str)
        .map(str::to_owned)
}

fn resolved_bool(config: &GitlabConfig, job: &str, key: &str) -> Option<bool> {
    config
        .effective_value(job, key)
        .and_then(|value| value.as_bool())
}

fn upload_paths(upload: Upload) -> &'static [&'static str] {
    match upload {
        Upload::Unset => &[],
        Upload::Cache => CACHE_PATHS,
        Upload::Hang => HANG_PATHS,
        Upload::Mutants => MUTANT_PATHS,
        Upload::Rtsan => RTSAN_PATHS,
        Upload::Custom(paths) => paths,
    }
}

fn resolved_tags(config: &GitlabConfig, job: &str) -> Vec<String> {
    config
        .effective_value(job, "tags")
        .and_then(|tags| tags.as_sequence().cloned())
        .unwrap_or_default()
        .iter()
        .map(|tag| tag.as_str().expect("a runner tag").to_owned())
        .collect()
}

fn resolved_needs(config: &GitlabConfig, job: &str) -> Vec<(String, bool)> {
    config
        .effective_value(job, "needs")
        .and_then(|needs| needs.as_sequence().cloned())
        .unwrap_or_default()
        .iter()
        .map(|need| {
            let name = need
                .as_str()
                .or_else(|| need.get("job").and_then(Value::as_str))
                .expect("a need names a job")
                .to_owned();
            let artifacts = need
                .get("artifacts")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            (name, artifacts)
        })
        .collect()
}

fn resolved_script(config: &GitlabConfig, job: &str) -> Vec<String> {
    config
        .effective_value(job, "script")
        .and_then(|script| script.as_sequence().cloned())
        .unwrap_or_default()
        .iter()
        .map(|line| line.as_str().expect("a script line").to_owned())
        .collect()
}

fn resolved_paths(config: &GitlabConfig, job: &str) -> Vec<String> {
    config
        .effective_value(job, "artifacts")
        .and_then(|artifacts| artifacts.get("paths").and_then(Value::as_sequence).cloned())
        .unwrap_or_default()
        .iter()
        .map(|path| path.as_str().expect("an artifact path").to_owned())
        .collect()
}

fn resolved_when(config: &GitlabConfig, job: &str) -> String {
    config
        .effective_value(job, "artifacts")
        .and_then(|artifacts| {
            artifacts
                .get("when")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .unwrap_or_else(|| panic!("{job} uploads without when"))
}

fn string_list(value: &toml::Value) -> Vec<&str> {
    value
        .as_array()
        .expect("a string list")
        .iter()
        .map(|item| item.as_str().expect("a string"))
        .collect()
}
