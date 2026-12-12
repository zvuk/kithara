use std::{
    collections::{BTreeMap, BTreeSet},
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
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }

    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        ADMISSION_LOG.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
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

/// The work a build's artifacts represent: how many the build produced and
/// how many bytes they occupy, which no compiler cache state can change.
fn artifact_work(output: &[u8]) -> Result<(usize, u64)> {
    let mut files = BTreeSet::new();
    let mut artifacts = 0;
    for line in output
        .split(|byte| *byte == b'\n')
        .filter(|line| !line.is_empty())
    {
        let message: Value = serde_json::from_slice(line).context("parse native Cargo artifact")?;
        if message["reason"] != "compiler-artifact" {
            continue;
        }
        artifacts += 1;
        for file in message["filenames"].as_array().into_iter().flatten() {
            if let Some(path) = file.as_str() {
                files.insert(path.to_owned());
            }
        }
    }
    let bytes = files
        .iter()
        .map(|file| fs::metadata(file).map_or(0, |meta| meta.len()))
        .sum();
    Ok((artifacts, bytes))
}

/// The nextest profile a measured Draft execution runs under.
///
/// The lane resolves to `flash`, whose one-second timeout kills the stress
/// suites the Draft selection names, and how many it kills depends on the
/// host's load rather than on the build. A measurement runs the selection
/// under the repository's real-clock profile, so a run that ends is a workload
/// that ran.
const MEASURED_PROFILE: &str = "fast";

/// The receipt field that reports a Draft execution, and the value it carries
/// when that execution did not run to the end in both builds.
const EXECUTION_FIELD: &str = "execution";
const EXECUTION_INCOMPLETE: &str = "incomplete";

/// What two Draft executions mean for the qualification.
#[derive(Debug, Eq, PartialEq)]
enum ExecutionVerdict {
    /// Both builds ran the selection to the end.
    Complete,
    /// Which builds failed to run their selection.
    Incomplete { full: bool, narrowed: bool },
}

/// A Draft execution counts only when both builds ran the selection to the
/// end: two runs that both failed say nothing about the builds.
fn execution_verdict(full_passed: bool, narrowed_passed: bool) -> ExecutionVerdict {
    if full_passed && narrowed_passed {
        return ExecutionVerdict::Complete;
    }
    ExecutionVerdict::Incomplete {
        full: full_passed,
        narrowed: narrowed_passed,
    }
}

/// How long the lane's Draft selection takes to execute in the build it has,
/// and whether it ran to the end.
fn draft_execution(
    lane: &ResolvedLane,
    scope: &DraftScope,
    root: &Path,
) -> Result<(Duration, bool)> {
    let started = Instant::now();
    let mut lane = lane.clone();
    lane.env
        .insert("NEXTEST_PROFILE".to_owned(), MEASURED_PROFILE.to_owned());
    let status = lane
        .filtered(scope.filterset())?
        .command(NextestAction::Run, &["--no-tests=pass".to_owned()])?
        .current_dir(root)
        .status()
        .context("run the Draft selection")?;
    Ok((started.elapsed(), status.success()))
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

/// Everything one lane's qualification is measured against.
struct Qualification<'a> {
    test: &'a TestCommandConfig,
    scope: &'a DraftScope,
    request: &'a TestRequest,
    root: &'a Path,
    work: &'a Path,
    pins: &'a Pins,
}

/// Records one lane's receipt: an execution that did not run to the end in
/// both builds keeps its measured costs and still fails the qualification, and
/// the next admitted configuration then carries the controlled pair.
fn record(name: &str, receipt: &Value, failures: &mut Vec<String>, measured_execution: &mut bool) {
    if receipt[EXECUTION_FIELD] == EXECUTION_INCOMPLETE {
        failures.push(format!(
            "{name}: the Draft selection did not run to the end in both builds"
        ));
    } else {
        *measured_execution |= receipt["status"] == "admitted";
    }
}

/// Qualifies one lane, and takes its build directories away afterwards
/// whatever the lane's own verdict was: one lane's build must not fill the
/// qualification host's temporary directory for the next one.
fn qualify(
    qualification: &Qualification<'_>,
    name: &str,
    measure_execution: bool,
) -> Result<Value> {
    let receipt = qualify_lane(qualification, name, measure_execution);
    for suffix in ["draft", "warm", "narrowed", "full"] {
        let _ = fs::remove_dir_all(qualification.work.join(format!("{name}-{suffix}")));
    }
    receipt
}

/// A retained full build is reported with its reason. An admitted package
/// build is measured beside the full build it replaces, one twin at a time:
/// the admission's own build is taken away as soon as it has been proved, so
/// the host never holds two cold builds of a lane at once.
fn qualify_lane(
    qualification: &Qualification<'_>,
    name: &str,
    measure_execution: bool,
) -> Result<Value> {
    let Qualification {
        test,
        scope,
        request,
        root,
        work,
        pins,
    } = *qualification;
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
    let _ = fs::remove_dir_all(work.join(format!("{name}-draft")));
    if candidate == draft {
        return Ok(json!({
            "lane": name,
            "status": "retained full",
            "reason": log.lines().filter(|line| line.contains("Draft retains")).collect::<Vec<_>>(),
        }));
    }
    let nightly = pinned_cargo(&pins.nightly, &full.env)?;
    // Both twins share the host's compiler cache, so the first build of a lane
    // would pay for work the second one finds cached. The whole lane is built
    // once and thrown away first, so the two twins start from the same state.
    let mut warm = full.clone();
    warm.env.insert(
        "CARGO_TARGET_DIR".to_owned(),
        work.join(format!("{name}-warm")).display().to_string(),
    );
    native_artifacts(&warm, root)?;
    let _ = fs::remove_dir_all(work.join(format!("{name}-warm")));

    let mut narrowed = candidate;
    narrowed.env.insert(
        "CARGO_TARGET_DIR".to_owned(),
        work.join(format!("{name}-narrowed")).display().to_string(),
    );
    let narrowed_graph_started = Instant::now();
    let narrowed_graph = UnitGraph::load(&narrowed, root, &nightly)?;
    let narrowed_graph_time = narrowed_graph_started.elapsed();
    let (narrowed_artifacts, narrowed_build) = native_artifacts(&narrowed, root)?;
    narrowed_graph
        .verify_artifacts(&narrowed_artifacts)
        .context("narrowed nightly graph differs from native artifacts")?;
    let (narrowed_units, narrowed_bytes) = artifact_work(&narrowed_artifacts)?;
    let after = selected(&narrowed, scope, root)?;
    let narrowed_run = measure_execution
        .then(|| draft_execution(&narrowed, scope, root))
        .transpose()?;
    let _ = fs::remove_dir_all(work.join(format!("{name}-narrowed")));

    full.env.insert(
        "CARGO_TARGET_DIR".to_owned(),
        work.join(format!("{name}-full")).display().to_string(),
    );
    let graph_started = Instant::now();
    let graph = UnitGraph::load(&full, root, &nightly)?;
    let graph_time = graph_started.elapsed();
    let (artifacts, full_build) = native_artifacts(&full, root)?;
    graph
        .verify_artifacts(&artifacts)
        .context("full nightly graph differs from native artifacts")?;
    let (full_units, full_bytes) = artifact_work(&artifacts)?;
    let before = selected(&full, scope, root)?;
    let full_run = measure_execution
        .then(|| draft_execution(&full, scope, root))
        .transpose()?;
    let _ = fs::remove_dir_all(work.join(format!("{name}-full")));

    ensure!(
        before == after,
        "selected test identities or ignored flags changed"
    );
    ensure!(!after.is_empty(), "the admitted selection lists no tests");
    let ignored = after.values().filter(|ignored| **ignored).count();
    let mut receipt = json!({
        "lane": name,
        "status": "admitted",
        "packages": narrowed.cargo.packages,
        "features": narrowed.features,
        "profile": narrowed.cargo.profile,
        "nextest_profile": narrowed.env.get("NEXTEST_PROFILE"),
        "cases": after.len(),
        "ignored": ignored,
        "full_graph_seconds": seconds(graph_time),
        "full_build_seconds": seconds(full_build),
        "full_artifacts": full_units,
        "full_artifact_bytes": full_bytes,
        "narrowed_graph_seconds": seconds(narrowed_graph_time),
        "narrowed_build_seconds": seconds(narrowed_build),
        "narrowed_artifacts": narrowed_units,
        "narrowed_artifact_bytes": narrowed_bytes,
        "admission_seconds_including_graphs_and_package_build": seconds(admit_time),
        "admission": log.lines().filter(|line| line.contains("admitted")).collect::<Vec<_>>(),
    });
    if let (Some((full_run, full_passed)), Some((narrowed_run, narrowed_passed))) =
        (full_run, narrowed_run)
    {
        receipt["full_run_seconds"] = json!(seconds(full_run));
        receipt["narrowed_run_seconds"] = json!(seconds(narrowed_run));
        receipt["full_run_passed"] = json!(full_passed);
        receipt["narrowed_run_passed"] = json!(narrowed_passed);
        receipt["execution_profile"] = json!(MEASURED_PROFILE);
        // Two runs that both failed say nothing about the builds, so an
        // execution only counts when both ran the selection to the end.
        if execution_verdict(full_passed, narrowed_passed) != ExecutionVerdict::Complete {
            receipt[EXECUTION_FIELD] = json!(EXECUTION_INCOMPLETE);
        }
    }
    Ok(receipt)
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
    // The first admitted configuration is the controlled pair whose execution
    // cost is measured beside its retained-full twin; every admitted
    // configuration reports its graph and build cost.
    let mut measured_execution = false;
    let qualification = Qualification {
        test: &project.test,
        scope: &scope,
        request: &request,
        root: &root,
        work: work.path(),
        pins: &pins,
    };
    for name in project.test.lanes.keys() {
        let receipt = qualify(&qualification, name, !measured_execution);
        match receipt {
            Ok(receipt) => {
                record(name, &receipt, &mut failures, &mut measured_execution);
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
    let qualification = Qualification {
        test,
        scope: &scope,
        request: &request,
        root,
        work: work.path(),
        pins: &pins,
    };
    let receipt = qualify(&qualification, "workspace", true).unwrap();
    assert_eq!(receipt["status"], "admitted", "{receipt}");
    assert_eq!(receipt["packages"], json!(["required"]));
    assert_eq!(receipt["cases"], 2);
    assert_eq!(receipt["ignored"], 1);
    assert!(receipt["narrowed_build_seconds"].is_number(), "{receipt}");
    assert!(receipt["full_run_seconds"].is_number(), "{receipt}");
    assert!(receipt["narrowed_run_seconds"].is_number(), "{receipt}");
    assert_eq!(receipt["full_run_passed"], json!(true), "{receipt}");
    assert_eq!(receipt["narrowed_run_passed"], json!(true), "{receipt}");
    assert_ne!(receipt[EXECUTION_FIELD], EXECUTION_INCOMPLETE, "{receipt}");
}

/// A Draft execution only counts when both builds ran the selection to the
/// end, so two failed runs can never be reported as a measurement.
#[test]
fn an_execution_counts_only_when_both_builds_ran_the_selection() {
    assert_eq!(execution_verdict(true, true), ExecutionVerdict::Complete);
    assert_eq!(
        execution_verdict(true, false),
        ExecutionVerdict::Incomplete {
            full: true,
            narrowed: false
        }
    );
    assert_eq!(
        execution_verdict(false, true),
        ExecutionVerdict::Incomplete {
            full: false,
            narrowed: true
        }
    );
    assert_eq!(
        execution_verdict(false, false),
        ExecutionVerdict::Incomplete {
            full: false,
            narrowed: false
        }
    );
}

/// A receipt whose Draft execution did not run to the end in both builds still
/// fails the qualification, keeps its measured costs, and leaves the controlled
/// pair to the next admitted configuration.
#[test]
fn an_incomplete_execution_fails_the_qualification_and_keeps_its_receipt() {
    for (full, narrowed) in [(true, false), (false, true), (false, false)] {
        let mut receipt = json!({"lane": "workspace", "status": "admitted"});
        if execution_verdict(full, narrowed) != ExecutionVerdict::Complete {
            receipt[EXECUTION_FIELD] = json!(EXECUTION_INCOMPLETE);
        }
        let mut failures = Vec::new();
        let mut measured_execution = false;
        record(
            "workspace",
            &receipt,
            &mut failures,
            &mut measured_execution,
        );
        assert_eq!(failures.len(), 1, "{full} {narrowed}");
        assert!(!measured_execution, "{full} {narrowed}");
        assert_eq!(receipt["status"], "admitted", "{full} {narrowed}");
    }

    let complete = json!({"lane": "workspace", "status": "admitted"});
    let mut failures = Vec::new();
    let mut measured_execution = false;
    record(
        "workspace",
        &complete,
        &mut failures,
        &mut measured_execution,
    );
    assert!(failures.is_empty());
    assert!(measured_execution);
}
