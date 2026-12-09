use std::{
    collections::BTreeMap,
    fs, io,
    path::Path,
    process::Command,
    sync::Mutex,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};
use kithara_devtools_context::common::project::{ProjectConfig, TestCommandConfig, TestRunner};
use serde_json::{Value, json};

use super::{
    NextestAction,
    draft::DraftScope,
    inventory::TestId,
    package_build::admit,
    package_build_tests::workspace,
    request::TestRequest,
    resolve::ResolvedLane,
    unit_graph::{UnitGraph, pinned_cargo},
};

/// What the Draft admission logged for the lane being qualified.
static ADMISSION_LOG: Mutex<Vec<u8>> = Mutex::new(Vec::new());

/// Appends formatted admission events to [`ADMISSION_LOG`].
struct AdmissionLog;

impl io::Write for AdmissionLog {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        ADMISSION_LOG.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

struct Pins {
    nightly: String,
    stable: String,
}

fn pins(root: &Path) -> Pins {
    let table: toml::Table = fs::read_to_string(root.join(".config/ci-pins.toml"))
        .unwrap()
        .parse()
        .unwrap();
    let pin = |key: &str| table[key].as_str().unwrap().to_owned();
    Pins {
        nightly: pin("nightly_toolchain"),
        stable: pin("stable_toolchain"),
    }
}

fn seconds(duration: Duration) -> f64 {
    duration.as_secs_f64()
}

/// The native test artifacts the lane compiles, and how long that took.
fn native_artifacts(lane: &ResolvedLane, root: &Path) -> Result<(Vec<u8>, Duration)> {
    let started = Instant::now();
    let output = Command::new("cargo")
        .args(["test", "--no-run", "--locked", "--message-format=json"])
        .args(lane.cargo_args("--profile", false))
        .envs(&lane.env)
        .current_dir(root)
        .output()
        .context("compile native test artifacts")?;
    ensure!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok((output.stdout, started.elapsed()))
}

/// The cases the lane's Draft selection lists, each with its ignored flag.
fn selected(
    lane: &ResolvedLane,
    scope: &DraftScope,
    root: &Path,
) -> Result<BTreeMap<TestId, bool>> {
    let args = ["--message-format=json", "--run-ignored=all"].map(str::to_owned);
    let output = lane
        .clone()
        .filtered(scope.filterset())?
        .command(NextestAction::List, &args)?
        .current_dir(root)
        .output()
        .context("list the Draft selection")?;
    ensure!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let listed: Value = serde_json::from_slice(&output.stdout)?;
    let suites = listed["rust-suites"]
        .as_object()
        .context("Nextest listed no Rust suites")?;
    let mut cases = BTreeMap::new();
    for (binary, suite) in suites {
        let Some(tests) = suite["testcases"].as_object() else {
            continue;
        };
        for (name, case) in tests {
            if case["filter-match"]["status"] == "matches" {
                let ignored = case["ignored"]
                    .as_bool()
                    .context("Nextest case without an ignored flag")?;
                cases.insert((binary.clone(), name.clone()), ignored);
            }
        }
    }
    Ok(cases)
}

/// Admits the lane's Draft package build, returning what it logged.
fn admission(
    lane: &ResolvedLane,
    scope: &DraftScope,
    request: &TestRequest,
    root: &Path,
) -> Result<(ResolvedLane, String, Duration)> {
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(|| AdmissionLog)
        .finish();
    ADMISSION_LOG.lock().unwrap().clear();
    let started = Instant::now();
    let candidate = tracing::subscriber::with_default(subscriber, || {
        admit(lane.clone(), scope, request, root)
    })?;
    let log = String::from_utf8_lossy(&ADMISSION_LOG.lock().unwrap()).into_owned();
    Ok((candidate, log, started.elapsed()))
}

/// Qualifies one lane: a retained full build is reported with its reason, an
/// admitted package build is compared with the full build it replaces.
fn qualify(
    test: &TestCommandConfig,
    name: &str,
    scope: &DraftScope,
    request: &TestRequest,
    root: &Path,
    work: &Path,
    pins: &Pins,
) -> Result<Value> {
    let mut full = super::command::requested_lane(test, name, request)?;
    if !matches!(full.runner, TestRunner::Nextest(_)) {
        return Ok(json!({"lane": name, "status": "native Cargo runner keeps the full build"}));
    }
    full.env
        .insert("RUSTUP_TOOLCHAIN".to_owned(), pins.stable.clone());
    full.env
        .insert("KITHARA_NIGHTLY_TOOLCHAIN".to_owned(), pins.nightly.clone());
    let mut draft = full.clone();
    draft.env.insert(
        "CARGO_TARGET_DIR".to_owned(),
        work.join(format!("{name}-draft")).display().to_string(),
    );
    let (candidate, log, admit_time) = admission(&draft, scope, request, root)?;
    if candidate == draft {
        return Ok(json!({
            "lane": name,
            "status": "retained full",
            "reason": log.lines().filter(|line| line.contains("Draft retains")).collect::<Vec<_>>(),
        }));
    }
    full.env.insert(
        "CARGO_TARGET_DIR".to_owned(),
        work.join(format!("{name}-full")).display().to_string(),
    );
    let nightly = pinned_cargo(&pins.nightly, &full.env)?;
    let graph_started = Instant::now();
    let graph = UnitGraph::load(&full, root, &nightly)?;
    let graph_time = graph_started.elapsed();
    let (artifacts, full_build) = native_artifacts(&full, root)?;
    graph
        .verify_artifacts(&artifacts)
        .context("full nightly graph differs from native artifacts")?;
    let before = selected(&full, scope, root)?;
    let after = selected(&candidate, scope, root)?;
    ensure!(
        before == after,
        "selected test identities or ignored flags changed"
    );
    ensure!(!after.is_empty(), "the admitted selection lists no tests");
    let ignored = after.values().filter(|ignored| **ignored).count();
    for suffix in ["full", "draft"] {
        let _ = fs::remove_dir_all(work.join(format!("{name}-{suffix}")));
    }
    Ok(json!({
        "lane": name,
        "status": "admitted",
        "packages": candidate.cargo.packages,
        "features": candidate.features,
        "profile": candidate.cargo.profile,
        "cases": after.len(),
        "ignored": ignored,
        "full_graph_seconds": seconds(graph_time),
        "full_build_seconds": seconds(full_build),
        "admission_seconds_including_graphs_and_package_build": seconds(admit_time),
    }))
}

#[test]
#[ignore = "manual: just test run --lane=affected-native-parity -- --ignored --exact"]
fn real_workspace_draft_admissions_match_native_builds_and_inventories() {
    let root = super::repository_tests::root();
    let project = ProjectConfig::load(&root).unwrap();
    let pins = pins(&root);
    let request = TestRequest::parse(&["--draft".to_owned()]).unwrap();
    let scope = DraftScope::load(&project.test, &root, None).unwrap();
    let work = tempfile::tempdir().unwrap();
    let mut receipts = Vec::new();
    let mut failures = Vec::new();
    for name in project.test.lanes.keys() {
        let receipt = qualify(
            &project.test,
            name,
            &scope,
            &request,
            &root,
            work.path(),
            &pins,
        );
        match receipt {
            Ok(receipt) => {
                eprintln!("{receipt}");
                receipts.push(receipt);
            }
            Err(error) => {
                eprintln!("{name}: {error:#}");
                failures.push(format!("{name}: {error:#}"));
            }
        }
    }
    let directory = root.join(".ci-artifacts/affected");
    fs::create_dir_all(&directory).unwrap();
    fs::write(
        directory.join("draft-package-parity.json"),
        serde_json::to_vec_pretty(&json!({
            "head": std::env::var("GITHUB_SHA").ok(),
            "run": std::env::var("GITHUB_RUN_ID").ok(),
            "attempt": std::env::var("GITHUB_RUN_ATTEMPT").ok(),
            "stable_toolchain": pins.stable,
            "nightly_toolchain": pins.nightly,
            "lanes": receipts,
            "failures": failures,
        }))
        .unwrap(),
    )
    .unwrap();
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn an_admitted_lane_compares_only_its_draft_selection() {
    let (temporary, mut ctx) =
        workspace("#[test]\nfn optional_contract_is_outside_the_draft() {}\n");
    let root = temporary.path();
    fs::write(
        root.join("required/src/lib.rs"),
        "#[test]\nfn required_contract_executes() {}\n#[test]\n#[ignore]\nfn ignored_contract_stays_ignored() {}\n#[test]\nfn lane_filter_excludes_this_case() {}\n",
    )
    .unwrap();
    let lane = ctx.config.test.lanes.get_mut("workspace").unwrap();
    let TestRunner::Nextest(nextest) = &mut lane.runner else {
        panic!("the fixture lane runs Nextest");
    };
    nextest.filter = Some("not test(=lane_filter_excludes_this_case)".to_owned());
    let test = &ctx.config.test;
    let request = TestRequest::parse(&["--draft".to_owned()]).unwrap();
    let scope = DraftScope::load(test, root, None).unwrap();
    let work = tempfile::tempdir().unwrap();
    let pins = pins(&super::repository_tests::root());
    let receipt = qualify(
        test,
        "workspace",
        &scope,
        &request,
        root,
        work.path(),
        &pins,
    )
    .unwrap();
    assert_eq!(receipt["status"], "admitted", "{receipt}");
    assert_eq!(receipt["packages"], json!(["required"]));
    assert_eq!(receipt["cases"], 2);
    assert_eq!(receipt["ignored"], 1);
}
