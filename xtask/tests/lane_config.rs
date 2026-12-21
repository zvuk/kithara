use std::{fs, path::PathBuf};

fn workspace_root() -> PathBuf {
    PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").expect("Cargo test package directory"))
        .parent()
        .expect("xtask has a workspace root")
        .to_path_buf()
}

#[test]
fn lanes_leave_cargo_build_jobs_to_the_runner() {
    let config = xtask_config();
    for (name, lane) in config["ext"]["ci"]["lanes"].as_table().unwrap() {
        assert!(
            lane.get("env")
                .and_then(|env| env.get("CARGO_BUILD_JOBS"))
                .is_none(),
            "{name}"
        );
        for step in lane
            .get("steps")
            .and_then(toml::Value::as_array)
            .into_iter()
            .flatten()
        {
            assert!(
                step.get("env")
                    .and_then(|env| env.get("CARGO_BUILD_JOBS"))
                    .is_none(),
                "{name}"
            );
        }
    }
    for (name, lane) in config["test"]["lanes"].as_table().unwrap() {
        assert!(
            lane.get("env")
                .and_then(|env| env.get("CARGO_BUILD_JOBS"))
                .is_none(),
            "{name}"
        );
    }
}

#[test]
fn github_runner_tiers_follow_lane_budgets() {
    let config = xtask_config();
    let lanes = config["ext"]["ci"]["lanes"].as_table().unwrap();
    for (runner, names) in [
        ("kithara", "linux-wasm"),
        (
            "kithara-light",
            "deep-rtsan-fast deep-rtsan-hls deep-rtsan-file linux-net-host web-size linux-harness linux-perf-memory linux-msrv linux-arch linux-secrets linux-check deps-features-invariants deps-features-invariants-rest deps-features-workspace quality-architecture quality-assess quality-coverage-risk quality-health quality-report quality-similarity",
        ),
        (
            "kithara-priority",
            "linux-coverage deep-miri deep-fuzz deep-perf",
        ),
    ] {
        for name in names.split_whitespace() {
            let lane = &lanes[name];
            assert_eq!(lane["os"].as_str(), Some("linux"), "{name}");
            assert_eq!(
                lane.get("github_runner").and_then(toml::Value::as_str),
                Some(runner),
                "{name}"
            );
        }
    }
    let simulated = &lanes["linux-test-simulated-clock"];
    for (field, runner) in [
        ("github_runner", "kithara-test-simulated"),
        ("github_runner_main", "kithara-trusted-snapshot"),
        ("github_runner_priority", "kithara-priority"),
    ] {
        assert_eq!(
            simulated.get(field).and_then(toml::Value::as_str),
            Some(runner)
        );
    }
    assert_eq!(
        lanes["linux-test-real-clock"]["github_runner"].as_str(),
        Some("kithara-test-real")
    );
    for name in "crates-publish linux-usdt linux-doc linux-fixtures linux-broadcast web-chromium linux-lint linux-loom linux-integration-regressions web-firefox".split_whitespace().chain(lanes.keys().filter(|name| name.starts_with("deep-mutants-")).map(String::as_str)) {
        assert!(lanes[name].get("github_runner").is_none(), "{name}");
    }
    for (name, lane) in lanes {
        for (field, value) in lane.as_table().unwrap() {
            if field.starts_with("github_runner") {
                assert!(
                    value.as_str().is_some_and(|value| !value.trim().is_empty()),
                    "{name}.{field}"
                );
            }
        }
    }
}

#[test]
fn linux_fixtures_keeps_full_suites_and_real_clock_contract_backstop() {
    let config = xtask_config();
    let lane = &config["ext"]["ci"]["lanes"]["linux-fixtures"];
    let steps = lane["steps"].as_array().unwrap();
    assert_eq!(steps.len(), 2);
    assert_eq!(
        strings(&steps[0]["args"]),
        ["test", "run", "--lane=fixtures"]
    );
    assert_eq!(
        strings(&steps[1]["args"]),
        [
            "test",
            "run",
            "--profile=fast",
            "-p",
            "kithara-test-fixtures",
            "-p",
            "kithara-sync-tests",
            "-E",
            "package(kithara-test-fixtures) | test(sync_fixture_census)",
        ]
    );
    for step in steps {
        assert!(
            step.get("args_by_kind").is_none(),
            "fixture timing and coverage must not change for Ready review"
        );
    }
}

#[test]
fn broadcast_lanes_keep_flash_with_the_fast_process_backstop() {
    let config = xtask_config();
    for name in ["broadcast", "engine-broadcast"] {
        let lane = &config["test"]["lanes"][name];
        assert_eq!(lane["default_flash"].as_bool(), Some(true), "{name}");
        assert_eq!(
            lane["env"]["NEXTEST_PROFILE"].as_str(),
            Some("fast"),
            "{name}"
        );
    }
}

#[test]
fn publication_is_a_verified_gate_for_review_main_and_dispatch() {
    let config = xtask_config();
    let lane = &config["ext"]["ci"]["lanes"]["crates-publish"];
    assert_eq!(lane["role"].as_str(), Some("gate"));
    assert_eq!(lane["program"].as_str(), Some("just"));
    assert_eq!(lane["cache_group"].as_str(), Some("host"));
    let os: Vec<_> = lane["os"]
        .as_array()
        .expect("both publication executors")
        .iter()
        .map(|entry| entry.as_str().unwrap())
        .collect();
    assert_eq!(os, ["macos", "linux"]);
    let kinds = lane["kinds_github"]
        .as_array()
        .expect("GitHub publication kinds");
    for kind in ["branch", "merge-request", "main", "nightly"] {
        assert!(
            kinds.iter().any(|entry| entry.as_str() == Some(kind)),
            "{kind}"
        );
    }
    assert_eq!(strings(&lane["kinds_gitlab"]), ["merge-request", "weekly"]);
    let steps = lane["steps"].as_array().expect("publication steps");
    assert_eq!(steps.len(), 1);
    let args: Vec<_> = steps[0]["args"]
        .as_array()
        .unwrap()
        .iter()
        .map(|arg| arg.as_str().unwrap())
        .collect();
    assert_eq!(args, ["release", "crates", "--dry-run"]);
}

#[test]
fn deep_bench_keeps_one_executor_for_both_hosts() {
    let config = xtask_config();
    let lane = &config["ext"]["ci"]["lanes"]["deep-bench"];
    assert_eq!(strings(&lane["os"]), ["linux", "macos"]);
    assert_eq!(lane["cache_group"].as_str(), Some("host"));
    assert_eq!(lane["timeout_minutes"].as_integer(), Some(120));
    assert_eq!(strings(&lane["steps"][0]["args"]), ["perf", "bench", "ci"]);
}

#[test]
fn config_reads_follow_the_running_checkout() {
    if std::env::var_os("KITHARA_LANE_CONFIG_RELOCATION_TEST").is_some() {
        assert_eq!(xtask_config()["relocated"].as_bool(), Some(true));
        return;
    }
    let checkout = tempfile::tempdir().expect("relocated checkout");
    let package = checkout.path().join("xtask");
    fs::create_dir(&package).expect("relocated package");
    fs::create_dir(checkout.path().join(".config")).expect("relocated configuration");
    fs::write(
        checkout.path().join(".config/xtask.toml"),
        "relocated = true\n",
    )
    .expect("relocated configuration content");
    let output = std::process::Command::new(std::env::current_exe().expect("current test binary"))
        .args([
            "--exact",
            "config_reads_follow_the_running_checkout",
            "--nocapture",
        ])
        .env("CARGO_MANIFEST_DIR", package)
        .env("KITHARA_LANE_CONFIG_RELOCATION_TEST", "1")
        .output()
        .expect("run the same binary with the relocated package context");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stdout.contains("running 1 test"),
        "child did not execute: {stdout} {stderr}"
    );
    assert!(
        output.status.success(),
        "relocated configuration read failed: {stdout} {stderr}"
    );
}

/// Every test package (integration-tests root and `tests/crates/`) uses
/// `opt-level = 1` under `test-release`. Release test runs optimise the
/// product, not the test bodies.
#[test]
fn every_test_package_keeps_its_code_at_opt_level_one_under_test_release() {
    let root = workspace_root();
    let manifest: toml::Value = toml::from_str(
        &fs::read_to_string(root.join("Cargo.toml")).expect("workspace manifest is readable"),
    )
    .expect("workspace manifest is valid TOML");
    let overrides = manifest["profile"]["test-release"]["package"]
        .as_table()
        .expect("test-release has package overrides");
    let packages = fs::read_dir(root.join("tests/crates"))
        .expect("read test packages")
        .map(|entry| entry.expect("read test package").path().join("Cargo.toml"))
        .filter(|manifest| manifest.is_file())
        .chain([root.join("tests/Cargo.toml")]);
    for manifest in packages {
        let package: toml::Value = toml::from_str(
            &fs::read_to_string(&manifest).expect("test package manifest is readable"),
        )
        .expect("test package manifest is valid TOML");
        let name = package["package"]["name"]
            .as_str()
            .expect("test package has a name");
        assert_eq!(
            overrides
                .get(name)
                .and_then(|package| package.get("opt-level"))
                .and_then(toml::Value::as_integer),
            Some(1),
            "{name} must keep test code out of opt-level 3"
        );
    }
}

// A browser lane's name is a promise about what ran. The harness reads
// `KITHARA_SELENIUM_BROWSER` and falls back to chrome when nothing sets it, so
// the lane that names a browser has to name it in its own configuration -
// otherwise `--lane=selenium-firefox` reports Firefox and runs Chrome.
#[test]
fn a_selenium_lane_names_its_browser_in_its_own_environment() {
    let root = workspace_root();
    let config: toml::Value = toml::from_str(
        &fs::read_to_string(root.join(".config/xtask.toml")).expect("xtask config is readable"),
    )
    .expect("xtask config is valid TOML");
    let lanes = config["test"]["lanes"]
        .as_table()
        .expect("test lanes are a table");

    let mut checked = 0;
    for (name, lane) in lanes {
        let Some(browser) = name.strip_prefix("selenium-") else {
            continue;
        };
        let named = lane
            .get("env")
            .and_then(|env| env.get("KITHARA_SELENIUM_BROWSER"))
            .and_then(toml::Value::as_str);
        assert_eq!(
            named,
            Some(browser),
            "lane `{name}` must name its browser: KITHARA_SELENIUM_BROWSER"
        );
        checked += 1;
    }

    assert!(checked > 0, "no selenium lane is configured to check");
}

// The coverage bar gates a report that nothing else gates, so it has to be
// enforced where it is declared, and declared once. Two copies is what let the
// lane pass 80 while the recipe defaulted to 80: agreeing by accident, and one
// edit away from gating a local run and CI at different bars. The bar is above
// what the workspace holds today on purpose - the UI surface gets its own tests
// - so this also fixes the number a green lane may not be bought with.
#[test]
fn the_coverage_bar_is_declared_once_and_enforced_where_it_is_declared() {
    let root = workspace_root();
    let recipe = fs::read_to_string(root.join(".config/just/test.just"))
        .expect("the test recipes are readable");

    assert!(
        recipe.contains(r#"COVERAGE_MIN="${COVERAGE_MIN:-80}""#),
        "the coverage bar is declared in .config/just/test.just"
    );
    assert!(
        recipe.contains(r#"--fail-under-lines "$COVERAGE_MIN""#),
        "the declared bar is the one the report is failed under"
    );

    let config: toml::Value = toml::from_str(
        &fs::read_to_string(root.join(".config/xtask.toml")).expect("xtask config is readable"),
    )
    .expect("xtask config is valid TOML");
    let lanes = config["ext"]["ci"]["lanes"]
        .as_table()
        .expect("CI lanes are a table");

    let mut runs_the_recipe = 0;
    for (name, lane) in lanes {
        let steps = lane
            .get("steps")
            .and_then(toml::Value::as_array)
            .map_or(&[][..], Vec::as_slice);
        for step in steps {
            assert!(
                step.get("env")
                    .and_then(|env| env.get("COVERAGE_MIN"))
                    .is_none(),
                "lane `{name}` keeps a second copy of the bar instead of inheriting it"
            );
            let args: Vec<&str> = step
                .get("args")
                .and_then(toml::Value::as_array)
                .map_or(&[][..], Vec::as_slice)
                .iter()
                .filter_map(toml::Value::as_str)
                .collect();
            if args == ["test", "coverage"] {
                runs_the_recipe += 1;
            }
        }
    }

    assert_eq!(
        runs_the_recipe, 1,
        "exactly one lane runs the coverage recipe that carries the bar"
    );
}

// A scheduled run builds the instrumented suite once, in `linux-coverage`, and
// the consumers read its artifact instead of building again. The coupling has
// three ends that drift apart silently: the producer's artifact shape, the
// lanes that wait for it, and the path the recipe reads the evidence from. The
// download of exactly one artifact lands at the download root (download
// artifact), which is what makes `$KITHARA_LANE_DOWNLOAD/lcov.info` the file -
// a second producer would move it, so the consumers name one producer only.
// The recipe's consumer route guards the evidence and `exec`s the analysis on
// it: a missing or empty artifact fails the lane, and nothing after `exec`
// can reach the instrumented build behind it.
#[test]
fn the_scheduled_coverage_consumers_read_the_producers_evidence() {
    let root = workspace_root();
    let config: toml::Value = toml::from_str(
        &fs::read_to_string(root.join(".config/xtask.toml")).expect("xtask config is readable"),
    )
    .expect("xtask config is valid TOML");
    let lanes = config["ext"]["ci"]["lanes"]
        .as_table()
        .expect("CI lanes are a table");

    let producer = lanes
        .get("linux-coverage")
        .expect("the coverage producer is declared");
    let artifact = producer
        .get("artifact")
        .expect("the producer uploads its evidence");
    assert_eq!(
        artifact.get("name").and_then(toml::Value::as_str),
        Some("coverage-evidence"),
        "the evidence artifact keeps the name the consumers read"
    );
    let path = artifact
        .get("path")
        .and_then(toml::Value::as_str)
        .expect("the evidence artifact names its files");
    for file in ["coverage/lcov.info", "coverage/cobertura.xml"] {
        assert!(path.contains(file), "the evidence artifact carries {file}");
    }

    for consumer in ["quality-coverage-risk", "quality-assess"] {
        let needs: Vec<&str> = lanes[consumer]["needs"]
            .as_array()
            .unwrap_or_else(|| panic!("`{consumer}` names its producer"))
            .iter()
            .filter_map(toml::Value::as_str)
            .collect();
        assert_eq!(
            needs,
            ["linux-coverage"],
            "`{consumer}` reads one producer's artifact"
        );
    }

    let recipe = fs::read_to_string(root.join(".config/just/quality.just"))
        .expect("the quality recipes are readable");
    for clause in [
        r#"if [[ -n "${KITHARA_LANE_DOWNLOAD:-}" ]]; then"#,
        r#"EVIDENCE="$KITHARA_LANE_DOWNLOAD/lcov.info""#,
        r#"if [[ ! -s "$EVIDENCE" ]]; then"#,
        r#"exec just quality lab run coverage --lcov "$LCOV" "$@""#,
    ] {
        assert!(
            recipe.contains(clause),
            "the consumer route keeps its clause: {clause}"
        );
    }
    let guard = recipe
        .find(r#"if [[ ! -s "$EVIDENCE" ]]; then"#)
        .expect("the evidence guard is in the recipe");
    let analysis = recipe
        .find(r#"exec just quality lab run coverage --lcov "$LCOV" "$@""#)
        .expect("the analysis is in the recipe");
    let build = recipe
        .find("just test coverage")
        .expect("the standalone build route is in the recipe");
    assert!(
        guard < analysis && analysis < build,
        "the consumer route refuses missing evidence and executes before the build route"
    );
}

// The catalog validates pipeline kinds by name, the way it already validates
// cache groups by name. Two lists that must agree are one edit away from
// disagreeing silently, so the enum the executor reads and the names the
// catalog accepts are checked against each other here.
#[test]
fn the_catalog_accepts_exactly_the_pipeline_kinds_the_executor_knows() {
    let listed: Vec<String> = xtask_pipeline_kind_names();
    assert_eq!(
        listed,
        vec![
            "bench",
            "branch",
            "platforms",
            "merge-request",
            "quarantine",
            "main",
            "nightly",
            "weekly",
            "release",
        ],
        "PIPELINE_KINDS and PipelineKind must name the same kinds"
    );
}

fn xtask_pipeline_kind_names() -> Vec<String> {
    let root = workspace_root();
    let source = fs::read_to_string(root.join("xtask/src/consts.rs"))
        .expect("the xtask constants source is readable");
    let start = source
        .find("pub(crate) const PIPELINE_KINDS")
        .expect("PIPELINE_KINDS is declared");
    let body = &source[start..];
    // Skip past the type annotation first, so the brackets found
    // below are the array literal's, not the type's.
    let assigned = body.find('=').expect("PIPELINE_KINDS is assigned a value");
    let body = &body[assigned..];
    let open = body.find('[').expect("PIPELINE_KINDS is an array");
    let close = body.find(']').expect("PIPELINE_KINDS array is closed");
    body[open + 1..close]
        .split(',')
        .map(|entry| entry.trim().trim_matches('"').to_owned())
        .filter(|entry| !entry.is_empty())
        .collect()
}

fn xtask_lane_role_names() -> Vec<String> {
    let root = workspace_root();
    let source = fs::read_to_string(root.join("xtask/src/consts.rs"))
        .expect("the xtask constants source is readable");
    let start = source
        .find("pub(crate) const LANE_ROLES")
        .expect("LANE_ROLES is declared");
    let body = &source[start..];
    // Skip past the `: [&str; 5]` type annotation first, so the brackets found
    // below are the array literal's, not the type's.
    let assigned = body.find('=').expect("LANE_ROLES is assigned a value");
    let body = &body[assigned..];
    let open = body.find('[').expect("LANE_ROLES is an array");
    let close = body.find(']').expect("LANE_ROLES array is closed");
    body[open + 1..close]
        .split(',')
        .map(|entry| entry.trim().trim_matches('"').to_owned())
        .filter(|entry| !entry.is_empty())
        .collect()
}

// Every command a GitHub workflow runs has to exist as a lane before the
// workflows can stop restating them. This names the lanes that must be there.
#[test]
fn the_catalog_declares_every_lane_the_github_workflows_will_ask_for() {
    let root = workspace_root();
    let config: toml::Value = toml::from_str(
        &fs::read_to_string(root.join(".config/xtask.toml")).expect("xtask config is readable"),
    )
    .expect("xtask config is valid TOML");
    let lanes = config["ext"]["ci"]["lanes"]
        .as_table()
        .expect("CI lanes are a table");

    for name in [
        "linux-lint",
        "linux-arch",
        "linux-msrv",
        "linux-perf-memory",
        "linux-test-real-clock",
        "linux-tooling",
        "linux-harness",
        "linux-fixtures",
        "linux-net-host",
        "linux-broadcast",
        "deep-rtsan-fast",
        "deep-rtsan-file",
        "deep-rtsan-hls",
        "deep-ui",
        "deep-miri",
        "deep-fuzz",
        "quality-assess",
        "quality-similarity",
        "quality-architecture",
        "quality-coverage-risk",
        "quality-health",
        "quality-report",
    ] {
        assert!(lanes.contains_key(name), "lane `{name}` must be declared");
    }
}

// The rtsan lanes exist to run the instrumented allocator under load; a lane
// that silently falls back to the harness's default backend would still be
// green while checking nothing new. `quality-report`'s `--artifacts` value is
// the one place a downstream dispatcher agrees with this catalog on where
// artifacts land - drift there is silent, because `ci_report.rs` treats a
// missing directory as "nothing to report" rather than an error.
#[test]
fn every_deep_rtsan_lane_names_its_backend_and_quality_report_names_its_artifacts_path() {
    let root = workspace_root();
    let config: toml::Value = toml::from_str(
        &fs::read_to_string(root.join(".config/xtask.toml")).expect("xtask config is readable"),
    )
    .expect("xtask config is valid TOML");
    let lanes = config["ext"]["ci"]["lanes"]
        .as_table()
        .expect("CI lanes are a table");

    let mut checked = 0;
    for (name, lane) in lanes {
        if !name.starts_with("deep-rtsan-") {
            continue;
        }
        let steps = lane
            .get("steps")
            .and_then(toml::Value::as_array)
            .map_or(&[][..], Vec::as_slice);
        for step in steps {
            let backend = step
                .get("env")
                .and_then(|env| env.get("KITHARA_RTSAN_BACKEND"))
                .and_then(toml::Value::as_str);
            assert!(
                backend.is_some(),
                "lane `{name}` must name its backend: KITHARA_RTSAN_BACKEND"
            );
        }
        checked += 1;
    }
    assert!(checked > 0, "no deep-rtsan-* lane is configured to check");

    let report = lanes
        .get("quality-report")
        .expect("quality-report lane is declared");
    let steps = report
        .get("steps")
        .and_then(toml::Value::as_array)
        .expect("quality-report has steps");
    let mut found = false;
    for step in steps {
        let args: Vec<&str> = step
            .get("args")
            .and_then(toml::Value::as_array)
            .map_or(&[][..], Vec::as_slice)
            .iter()
            .filter_map(toml::Value::as_str)
            .collect();
        let Some(position) = args.iter().position(|arg| *arg == "--artifacts") else {
            continue;
        };
        assert_eq!(
            args.get(position + 1),
            Some(&"{root}/artifacts"),
            "quality-report's --artifacts must be {{root}}/artifacts"
        );
        found = true;
    }
    assert!(found, "quality-report must pass --artifacts to a step");
}

// A lane naming a kind that no pipeline can be is a lane that never runs, and
// nothing else would say so.
#[test]
fn every_declared_lane_names_a_known_role_and_known_kinds() {
    let root = workspace_root();
    let config: toml::Value = toml::from_str(
        &fs::read_to_string(root.join(".config/xtask.toml")).expect("xtask config is readable"),
    )
    .expect("xtask config is valid TOML");
    let lanes = config["ext"]["ci"]["lanes"]
        .as_table()
        .expect("CI lanes are a table");
    let kinds = xtask_pipeline_kind_names();
    let roles = xtask_lane_role_names();

    for (name, lane) in lanes {
        let role = lane
            .get("role")
            .and_then(toml::Value::as_str)
            .unwrap_or_else(|| panic!("lane `{name}` must name a role"));
        assert!(
            roles.contains(&role.to_owned()),
            "lane `{name}` has unknown role `{role}`"
        );
        for field in ["kinds_gitlab", "kinds_github"] {
            let Some(listed) = lane.get(field).and_then(toml::Value::as_array) else {
                continue;
            };
            for kind in listed {
                let kind = kind.as_str().expect("a kind is a string");
                assert!(
                    kinds.contains(&kind.to_owned()),
                    "lane `{name}`.{field} names unknown kind `{kind}`"
                );
            }
        }
    }
}

/// The kinds a lane enters the GitHub fan-out under. GitHub reads its own
/// list alone; a missing list is an empty one.
fn github_membership(lane: &toml::Value) -> Vec<&str> {
    lane.get("kinds_github").map_or_else(Vec::new, strings)
}

fn strings(value: &toml::Value) -> Vec<&str> {
    match value {
        toml::Value::String(one) => vec![one.as_str()],
        toml::Value::Array(many) => many.iter().filter_map(toml::Value::as_str).collect(),
        _ => Vec::new(),
    }
}

fn ci_lanes(config: &toml::Value) -> &toml::Table {
    config["ext"]["ci"]["lanes"]
        .as_table()
        .expect("the catalog declares lanes")
}

fn xtask_config() -> toml::Value {
    toml::from_str(
        &fs::read_to_string(workspace_root().join(".config/xtask.toml"))
            .expect("xtask config is readable"),
    )
    .expect("xtask config is valid TOML")
}

#[test]
fn heavy_lanes_restore_builds_after_local_eviction() {
    let config = xtask_config();
    for name in [
        "apple-lint",
        "linux-lint",
        "deep-ui",
        "deep-rtsan-fast",
        "deep-rtsan-hls",
        "deep-rtsan-file",
        "linux-test-real-clock",
        "linux-test-simulated-clock",
        "linux-fixtures",
        "linux-usdt",
        "web-chromium",
        "linux-wasm",
        "apple-test",
        "linux-tooling",
    ] {
        assert_eq!(
            ci_lanes(&config)[name]
                .get("target_snapshot")
                .and_then(toml::Value::as_str),
            Some(name),
            "{name} must restore build-script output as well as compiler entries"
        );
    }
}

/// On GitHub, a ready PR push is `merge-request`; other pushes are `branch`.
/// They differ in suite scope, never in which lanes run. Running
/// default-branch suites on ready PRs would delay every review.
#[test]
fn a_ready_pull_request_schedules_exactly_the_lanes_a_branch_push_does() {
    let config = xtask_config();
    for (name, lane) in ci_lanes(&config) {
        let ready_only = lane
            .get("ready_only")
            .and_then(toml::Value::as_bool)
            .unwrap_or(false);
        let kinds = github_membership(lane);
        if ready_only {
            assert!(
                kinds.contains(&"merge-request") && !kinds.contains(&"branch"),
                "lane `{name}` marks ready_only so it must run on `merge-request` and stay off `branch`: {kinds:?}"
            );
        } else {
            assert_eq!(
                kinds.contains(&"branch"),
                kinds.contains(&"merge-request"),
                "lane `{name}` runs on GitHub for one of a branch push and a ready pull request but not the other: {kinds:?}"
            );
        }
    }
}

#[test]
fn linux_doc_is_a_gate_in_full_scope_and_absent_from_branch() {
    let config = xtask_config();
    let lane = &ci_lanes(&config)["linux-doc"];
    assert_eq!(lane["role"].as_str(), Some("gate"));
    assert_eq!(
        lane.get("ready_only").and_then(toml::Value::as_bool),
        Some(true)
    );
    let kinds = github_membership(lane);
    assert_eq!(kinds, vec!["main", "merge-request", "nightly"]);
    assert!(
        !kinds.contains(&"branch"),
        "linux-doc must stay off draft branch pushes"
    );
    let steps = lane["steps"].as_array().expect("documentation steps");
    assert_eq!(strings(&steps[0]["args"]), ["test", "run", "--lane=doc"]);
    assert_eq!(
        strings(&steps[1]["args"]),
        ["test", "run", "--lane=binary-doc"]
    );
    let binary = &config["test"]["lanes"]["binary-doc"];
    assert_eq!(strings(&binary["cargo"]["packages"]), ["kithara-fuzz"]);
    assert_eq!(binary["runner"]["cargo"]["doc"].as_bool(), Some(true));
}

/// The product suite is what a `test run` naming no lane runs. Every lane a
/// branch push schedules for it runs one command, apart from the toggles it
/// asks for. Apple review kinds select the Apple lane, and branch runs name
/// the selection a branch verdict reads.
#[test]
fn the_product_suite_lanes_differ_only_in_their_toggles_and_run_one_command_on_every_kind() {
    let config = xtask_config();
    let mut recipes = Vec::new();
    for (name, lane) in ci_lanes(&config) {
        if !github_membership(lane).contains(&"branch") {
            continue;
        }
        let steps = lane
            .get("steps")
            .and_then(toml::Value::as_array)
            .map_or(&[][..], Vec::as_slice);
        for step in steps {
            let args = step.get("args").map_or_else(Vec::new, strings);
            if !matches!(args.as_slice(), ["test", "run", ..])
                || args
                    .iter()
                    .any(|arg| arg.starts_with("--lane") || *arg == "-E")
            {
                continue;
            }
            let by_kind = step
                .get("args_by_kind")
                .and_then(toml::Value::as_table)
                .cloned()
                .unwrap_or_default();
            if name == "apple-test" {
                let mut branch = args.clone();
                branch.insert(2, "--lane=apple");
                branch.insert(
                    3,
                    "--selection-output=.ci-artifacts/junit/apple-test.selection.json",
                );
                assert_eq!(
                    by_kind.keys().map(String::as_str).collect::<Vec<_>>(),
                    ["branch", "merge-request", "quarantine"],
                    "the Apple gate narrows review kinds"
                );
                let mut review = args.clone();
                review.insert(2, "--lane=apple");
                for kind in ["merge-request", "quarantine"] {
                    assert_eq!(strings(&by_kind[kind]), review);
                }
                assert_eq!(
                    strings(&by_kind["branch"]),
                    branch,
                    "the Apple gate runs a different command on a branch push"
                );
            } else {
                assert!(
                    by_kind.is_empty(),
                    "lane `{name}` runs a different command on some kind"
                );
            }
            let command: Vec<&str> = args
                .iter()
                .copied()
                .filter(|arg| !arg.starts_with("--flash=") && !arg.starts_with("--no-block="))
                .collect();
            let env = step
                .get("env")
                .and_then(toml::Value::as_table)
                .cloned()
                .unwrap_or_default();
            let tools = lane.get("tools").map_or_else(Vec::new, strings);
            let history = lane
                .get("history")
                .and_then(toml::Value::as_bool)
                .unwrap_or(false);
            recipes.push((name, (command, env, tools, history)));
        }
    }
    let Some(((first, recipe), rest)) = recipes.split_first() else {
        panic!("no lane a branch push schedules runs the product suite");
    };
    assert!(
        !rest.is_empty(),
        "the product suite runs under one clock only"
    );
    for (name, other) in rest {
        assert_eq!(
            other, recipe,
            "lanes `{first}` and `{name}` build or run the product suite differently"
        );
    }
}

/// Suites outside `just test` run under their own configuration in dedicated
/// lanes. Ready PRs and default branch run them whole; branch pushes run draft
/// scope. Either provider can run them.
#[test]
fn every_own_configuration_suite_is_a_lane_of_every_reviewed_kind() {
    let config = xtask_config();
    for suite in ["tooling", "harness", "fixtures", "net-host", "broadcast"] {
        let flag = format!("--lane={suite}");
        let lanes: Vec<(&String, &toml::Value)> = ci_lanes(&config)
            .iter()
            .filter(|(_, lane)| {
                lane.get("steps")
                    .and_then(toml::Value::as_array)
                    .is_some_and(|steps| {
                        steps.iter().any(|step| {
                            step.get("args")
                                .is_some_and(|args| strings(args).contains(&flag.as_str()))
                        })
                    })
            })
            .collect();
        let [(name, lane)] = lanes.as_slice() else {
            panic!("suite `{suite}` runs in {} lanes, not one", lanes.len());
        };
        for step in lane["steps"].as_array().expect("steps") {
            if !step
                .get("args")
                .is_some_and(|args| strings(args).contains(&flag.as_str()))
            {
                continue;
            }
            assert_eq!(
                step.get("args").map(strings),
                Some(vec!["test", "run", flag.as_str()]),
                "lane `{name}` runs `{suite}` with a selection of its own"
            );
            assert!(
                step.get("args_by_kind").is_none(),
                "lane `{name}` runs `{suite}` differently on some kind"
            );
        }
        let mut kinds = github_membership(lane);
        kinds.extend(lane.get("kinds_gitlab").map_or_else(Vec::new, strings));
        for kind in ["branch", "merge-request", "main"] {
            assert!(
                kinds.contains(&kind),
                "lane `{name}` does not run `{suite}` on `{kind}`"
            );
        }
    }
}

#[test]
fn apple_test_lane_matches_target_dependencies() {
    let metadata = cargo_metadata::MetadataCommand::new()
        .current_dir(workspace_root())
        .no_deps()
        .exec()
        .expect("workspace metadata loads");
    let config = xtask_config();
    let apple = &config["test"]["lanes"]["apple"];
    let actual: std::collections::BTreeSet<_> =
        strings(&apple["cargo"]["packages"]).into_iter().collect();
    let expected: std::collections::BTreeSet<_> = metadata
        .workspace_packages()
        .into_iter()
        .filter(|package| {
            package.dependencies.iter().any(|dependency| {
                dependency.target.as_ref().is_some_and(|target| {
                    let cfg = target.to_string();
                    ["apple", "macos", "ios"]
                        .iter()
                        .any(|name| cfg.contains(name))
                })
            })
        })
        .map(|package| package.name.as_str())
        .collect();
    assert_eq!(
        actual, expected,
        "Apple lane differs from target dependencies"
    );
    let workspace = &config["test"]["lanes"]["workspace"];
    assert_eq!(
        strings(&apple["default_features"]),
        [
            "kithara-ffi/apple",
            "kithara-analysis/analysis-energy",
            "kithara-analysis/analysis-loudness",
        ]
    );
    assert_eq!(apple["cargo"]["profile"], workspace["cargo"]["profile"]);
}

/// The deep-fuzz lane keeps its custody envelope through the existing artifact
/// contract. The catalog declares the directory, GitHub uploads it, and
/// GitLab mirrors it. All three must agree for evidence to outlive the worker.
#[test]
fn deep_fuzz_artifact_declaration_matrix() {
    let config = xtask_config();
    let lanes = ci_lanes(&config);
    let artifact = lanes["deep-fuzz"]["artifact"]
        .as_table()
        .expect("deep-fuzz declares what it leaves behind");
    assert_eq!(artifact["name"].as_str(), Some("fuzz-custody"));
    assert_eq!(artifact["path"].as_str(), Some("tests/fuzz/artifacts"));
    assert_eq!(
        artifact["when"].as_str(),
        Some("always"),
        "collection runs on the failure path too"
    );

    for (name, lane) in lanes {
        if name == "deep-fuzz" {
            continue;
        }
        let other = lane
            .get("artifact")
            .and_then(toml::Value::as_table)
            .and_then(|entry| entry.get("name"))
            .and_then(toml::Value::as_str);
        assert_ne!(
            other,
            Some("fuzz-custody"),
            "`{name}` would overwrite the fuzz custody artifact"
        );
    }

    let pipeline: serde_yaml_ng::Value = serde_yaml_ng::from_str(
        &fs::read_to_string(workspace_root().join(".gitlab/ci/linux.yml"))
            .expect("the Linux pipeline is readable"),
    )
    .expect("the Linux pipeline is valid YAML");
    let artifacts = &pipeline["linux:deep-fuzz"]["artifacts"];
    assert_eq!(artifacts["when"].as_str(), Some("always"));
    assert_eq!(artifacts["expire_in"].as_str(), Some("30 days"));
    let paths: Vec<&str> = artifacts["paths"]
        .as_sequence()
        .expect("the job names its artifact paths")
        .iter()
        .filter_map(serde_yaml_ng::Value::as_str)
        .collect();
    assert!(
        paths.contains(&"tests/fuzz/artifacts"),
        "the job retains the directory the catalog declares: {paths:?}"
    );
    assert!(
        paths.contains(&".ci-artifacts/cache/gitlab-$CI_JOB_ID-*.json"),
        "the job keeps its own cache evidence: {paths:?}"
    );

    let ignored = fs::read_to_string(workspace_root().join(".gitignore")).expect("gitignore");
    assert!(
        ignored
            .lines()
            .any(|line| line.trim() == "tests/fuzz/artifacts"),
        "retained evidence never enters a commit"
    );
}

/// The indented body of a top-level justfile recipe, without its header.
fn recipe_body<'a>(text: &'a str, name: &str) -> &'a str {
    let header = format!("{name}:");
    let mut offset = 0;
    let mut body_start = None;
    for line in text.split_inclusive('\n') {
        if let Some(start) = body_start {
            let content = line.trim_end_matches(['\n', '\r']);
            if !content.is_empty() && !content.starts_with(char::is_whitespace) {
                return &text[start..offset];
            }
        } else if line.trim_end() == header {
            body_start = Some(offset + line.len());
        }
        offset += line.len();
    }
    body_start.map_or_else(
        || panic!("recipe `{name}` is declared"),
        |start| &text[start..],
    )
}

#[test]
fn the_static_lint_chain_holds_every_scan_and_full_adds_only_the_tooling_tests() {
    let text = fs::read_to_string(workspace_root().join(".config/just/lint.just"))
        .expect("the lint recipes are readable");

    let static_body = recipe_body(&text, "static");
    for scan in [
        "just lint _shared",
        "just quality unimock-check",
        "just quality rstest-audit",
        "just quality trait-mock-audit",
        "just quality trait-mock-exceptions",
        "just lint idioms",
        "just lint similarity --gate",
    ] {
        assert!(static_body.contains(scan), "the static chain lost `{scan}`");
    }
    assert!(
        !static_body.contains("test run"),
        "the CI static chain must not execute tests"
    );

    let full_body = recipe_body(&text, "full");
    assert!(full_body.contains("just lint static"));
    assert_eq!(
        full_body.matches("test run --lane=tooling").count(),
        1,
        "`full` runs the tooling test phase exactly once"
    );

    let gate_body = recipe_body(&text, "gate");
    assert!(gate_body.contains("just lint fast"));
    assert_eq!(
        gate_body.matches("test run --lane=tooling").count(),
        1,
        "`gate` stays a complete standalone entrypoint"
    );
}

#[test]
fn the_lint_lane_runs_static_scans_while_the_tooling_lane_owns_its_tests() {
    let config = xtask_config();
    let lanes = ci_lanes(&config);

    let lint = &lanes["linux-lint"];
    let steps = lint["steps"].as_array().expect("linux-lint steps");
    assert_eq!(steps.len(), 1);
    assert_eq!(strings(&steps[0]["args"]), ["lint", "static"]);
    assert!(github_membership(lint).contains(&"main"));
    assert_eq!(lint["publishes_sources"].as_bool(), Some(true));
    let mut lint_kinds = strings(&lint["kinds_gitlab"]);
    lint_kinds.sort_unstable();
    assert_eq!(
        lint_kinds,
        [
            "branch",
            "main",
            "merge-request",
            "nightly",
            "platforms",
            "quarantine",
            "release",
        ]
    );

    let tooling = &lanes["linux-tooling"];
    let steps = tooling["steps"].as_array().expect("linux-tooling steps");
    assert_eq!(
        steps
            .iter()
            .filter(|step| {
                step.get("program").and_then(toml::Value::as_str) == Some("cargo")
                    && strings(&step["args"]).starts_with(&[
                        "check",
                        "--locked",
                        "-p",
                        "kithara-devtools",
                    ])
            })
            .count(),
        2,
        "both facade checks stay with the tooling lane"
    );
    assert!(
        steps
            .iter()
            .any(|step| strings(&step["args"]).contains(&"--lane=tooling")),
        "linux-tooling owns the tooling test execution"
    );
    assert!(
        github_membership(tooling).contains(&"main"),
        "GitHub main keeps the tooling tests after linux-lint stops running them"
    );
    let mut tooling_kinds = strings(&tooling["kinds_gitlab"]);
    tooling_kinds.sort_unstable();
    assert_eq!(
        tooling_kinds,
        [
            "branch",
            "main",
            "merge-request",
            "nightly",
            "platforms",
            "quarantine",
            "release",
        ]
    );

    for (name, lane) in lanes {
        for step in lane["steps"].as_array().into_iter().flatten() {
            assert!(
                !matches!(
                    strings(&step["args"]).as_slice(),
                    ["lint", "full"] | ["lint", "gate"]
                ),
                "`{name}` runs a local lint chain that also executes the tooling tests"
            );
        }
    }
}
