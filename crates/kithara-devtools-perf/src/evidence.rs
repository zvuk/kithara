use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Component, Path},
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, ensure};
use kithara_devtools_context::{
    common::project::StressRenderBudgets, consts::MAX_MANIFEST_BYTES, io::read_bounded_utf8,
    junit::CaseTiming,
};
use kithara_devtools_stress::report::{parse_timestamp_ms, read_primary_evidence};
use kithara_devtools_test::ResolvedLane;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use sha2::{Digest, Sha256};

use super::{clock_inventory, lanes::RunPaths};

pub(super) type LaneCases = (
    String,
    Vec<CaseTiming>,
    BTreeMap<kithara_devtools_test::TestId, clock_inventory::ClockDeclaration>,
);

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct MatrixPlan {
    pub(super) format_version: u32,
    pub(super) run_id: String,
    pub(super) commit: String,
    pub(super) host: String,
    pub(super) platform: String,
    pub(super) architecture: String,
    pub(super) toolchain: String,
    pub(super) nextest: String,
    pub(super) nextest_config_sha256: String,
    pub(super) primary_lane: String,
    pub(super) repeats: u32,
    pub(super) lanes: Vec<PlannedLane>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct PlannedLane {
    pub(super) name: String,
    pub(super) flash: bool,
    pub(super) runner: ResolvedLane,
    pub(super) arguments: Vec<String>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RepeatMeta {
    pub(super) exit_code: Option<i32>,
    pub(super) commit: String,
    pub(super) lane: String,
    pub(super) run_id: String,
    pub(super) features: Vec<String>,
    pub(super) duration_secs: f64,
    pub(super) preparation_secs: f64,
    pub(super) repeat: u32,
    pub(super) started_unix_ms: u64,
    pub(super) finished_unix_ms: u64,
    pub(super) inventory_sha256: String,
    pub(super) junit_sha256: Option<String>,
    pub(super) nextest_run_id: Option<String>,
    pub(super) nextest_config_sha256: String,
}

pub(super) fn component(value: &str) -> Result<()> {
    let mut parts = Path::new(value).components();
    ensure!(
        matches!(parts.next(), Some(Component::Normal(_))) && parts.next().is_none(),
        "measurement name must be one normal path component: {value}"
    );
    Ok(())
}

pub(super) fn write_json(path: &Path, value: &impl Serialize) -> Result<()> {
    fs::write(
        path,
        serde_json::to_vec_pretty(value).context("serialize measurement metadata")?,
    )
    .with_context(|| format!("write measurement metadata {}", path.display()))
}

pub(super) fn digest(path: &Path, limit: u64, label: &str) -> Result<String> {
    let text = read_bounded_utf8(path, limit, label)?;
    Ok(hex::encode(Sha256::digest(text.as_bytes())))
}

pub(super) fn unix_ms() -> Result<u64> {
    let elapsed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .context("clock before epoch")?;
    u64::try_from(elapsed.as_millis()).context("measurement timestamp overflows")
}

fn read_json<T: DeserializeOwned>(path: &Path) -> Result<T> {
    let limit = u64::try_from(MAX_MANIFEST_BYTES).context("metadata limit")?;
    let text = read_bounded_utf8(path, limit, "matrix metadata")?;
    serde_json::from_str(&text).with_context(|| format!("parse matrix metadata {}", path.display()))
}

pub(super) fn validate_plan(plan: &MatrixPlan, run_id: &str) -> Result<()> {
    component(run_id)?;
    ensure!(
        plan.format_version == 1,
        "unsupported matrix evidence format"
    );
    ensure!(plan.run_id == run_id, "matrix plan run identity mismatch");
    ensure!(plan.repeats > 0, "matrix plan has no repetitions");
    ensure!(
        plan.commit.len() == 40 && plan.commit.bytes().all(|b| b.is_ascii_hexdigit()),
        "matrix plan has no exact source revision"
    );
    for value in [
        &plan.host,
        &plan.platform,
        &plan.architecture,
        &plan.toolchain,
        &plan.nextest,
    ] {
        ensure!(
            !value.trim().is_empty(),
            "matrix plan provenance is incomplete"
        );
    }
    ensure!(!plan.lanes.is_empty(), "matrix plan contains no lanes");
    let mut names = BTreeSet::new();
    for lane in &plan.lanes {
        component(&lane.name)?;
        lane.runner.validate()?;
        let mode = if lane.flash { "on" } else { "off" };
        ensure!(
            lane.name == format!("flash-{mode}-{}", lane.runner.backend),
            "matrix lane does not match its requested mode/backend"
        );
        ensure!(
            names.insert(lane.name.clone()),
            "duplicate planned matrix lane"
        );
        ensure!(
            lane.arguments
                .last()
                .is_some_and(|arg| arg == "--retries=0")
                && lane.arguments.iter().any(|arg| arg == "--stress-count=1"),
            "matrix invocation must record one iteration with retries disabled"
        );
    }
    ensure!(
        names.contains(&plan.primary_lane),
        "matrix primary lane was not measured"
    );
    Ok(())
}

pub(super) fn directories(path: &Path) -> Result<BTreeSet<String>> {
    let mut names = BTreeSet::new();
    for entry in fs::read_dir(path).with_context(|| format!("read {}", path.display()))? {
        let entry = entry.context("read measurement directory entry")?;
        let kind = entry.file_type().context("read measurement entry type")?;
        ensure!(
            !kind.is_symlink(),
            "measurement directory contains a symlink"
        );
        if kind.is_dir() {
            names.insert(
                entry
                    .file_name()
                    .into_string()
                    .map_err(|_| anyhow::anyhow!("measurement directory name is not UTF-8"))?,
            );
        }
    }
    Ok(names)
}

fn validate_receipt(
    meta: &RepeatMeta,
    plan: &MatrixPlan,
    lane: &PlannedLane,
    repeat: u32,
) -> Result<()> {
    ensure!(
        meta.exit_code == Some(0),
        "matrix invocation did not exit successfully"
    );
    ensure!(
        meta.run_id == plan.run_id && meta.commit == plan.commit,
        "matrix receipt source/run identity mismatch"
    );
    ensure!(
        meta.lane == lane.name && meta.repeat == repeat && meta.features == lane.runner.features,
        "matrix receipt lane/repetition/features mismatch"
    );
    ensure!(
        meta.duration_secs.is_finite()
            && meta.duration_secs >= 0.0
            && meta.preparation_secs.is_finite()
            && meta.preparation_secs >= 0.0
            && meta.finished_unix_ms >= meta.started_unix_ms,
        "matrix receipt has invalid execution timing"
    );
    Ok(())
}

pub(super) fn read_matrix(paths: &RunPaths, run_id: &str) -> Result<(MatrixPlan, Vec<LaneCases>)> {
    component(run_id)?;
    let plan: MatrixPlan = read_json(&paths.run_dir.join("matrix.json"))?;
    validate_plan(&plan, run_id)?;
    ensure!(
        digest(
            &paths.run_dir.join("nextest.toml"),
            MAX_MANIFEST_BYTES as u64,
            "nextest configuration"
        )? == plan.nextest_config_sha256,
        "matrix nextest configuration digest mismatch"
    );
    let expected_lanes: BTreeSet<_> = plan.lanes.iter().map(|lane| lane.name.clone()).collect();
    ensure!(
        directories(&paths.matrix_dir())? == expected_lanes,
        "matrix lane directories differ from the requested plan"
    );
    let mut execution_ids = BTreeSet::new();
    let mut runs = Vec::new();
    for lane in &plan.lanes {
        let observed_repeats = directories(&paths.matrix_dir().join(&lane.name))?;
        ensure!(
            u64::try_from(observed_repeats.len()).context("matrix repetition count")?
                == u64::from(plan.repeats)
                && (1..=plan.repeats).all(|n| observed_repeats.contains(&format!("rep{n}"))),
            "matrix repetitions differ from the plan for {}",
            lane.name
        );
        let mut selected = None;
        for repeat in 1..=plan.repeats {
            let dir = paths.repeat_dir(&lane.name, repeat);
            let meta: RepeatMeta = read_json(&dir.join("meta.json"))?;
            validate_receipt(&meta, &plan, lane, repeat)?;
            ensure!(
                digest(
                    &dir.join("nextest.toml"),
                    MAX_MANIFEST_BYTES as u64,
                    "invocation configuration"
                )? == meta.nextest_config_sha256,
                "matrix invocation configuration digest mismatch"
            );
            let inventory_path = dir.join("inventory.json");
            let junit_path = dir.join("junit.xml");
            ensure!(
                digest(
                    &inventory_path,
                    kithara_devtools_context::consts::MAX_INVENTORY_BYTES,
                    "matrix inventory"
                )? == meta.inventory_sha256,
                "matrix inventory digest mismatch"
            );
            ensure!(
                Some(digest(
                    &junit_path,
                    kithara_devtools_context::consts::MAX_JUNIT_BYTES,
                    "matrix JUnit"
                )?) == meta.junit_sha256,
                "matrix JUnit digest mismatch"
            );
            let (inventory, report) = read_primary_evidence(
                &inventory_path,
                &junit_path,
                1,
                &StressRenderBudgets::default(),
            )?;
            let declarations = clock_inventory::declared(&read_bounded_utf8(
                &inventory_path,
                kithara_devtools_context::consts::MAX_INVENTORY_BYTES,
                "clock inventory",
            )?)?;
            let inventory = (inventory, declarations.clone());
            if let Some(previous) = &selected {
                ensure!(
                    previous == &inventory,
                    "matrix selection changed between repetitions"
                );
            } else {
                selected = Some(inventory);
            }
            let execution = report
                .run_id
                .as_ref()
                .context("matrix JUnit execution identity")?;
            ensure!(
                Some(execution) == meta.nextest_run_id.as_ref()
                    && execution_ids.insert(execution.clone()),
                "matrix execution identity mismatched or reused"
            );
            for timestamp in std::iter::once(report.timestamp.as_deref())
                .chain(report.cases.iter().map(|case| case.timestamp.as_deref()))
            {
                let observed = timestamp
                    .and_then(parse_timestamp_ms)
                    .context("matrix JUnit timestamp")?;
                ensure!(
                    (meta.started_unix_ms..=meta.finished_unix_ms).contains(&observed),
                    "matrix JUnit lies outside its recorded execution interval"
                );
            }
            runs.push((lane.name.clone(), report.cases, declarations));
        }
    }
    Ok((plan, runs))
}

#[cfg(test)]
mod tests {
    use std::{collections::BTreeMap, num::NonZeroUsize, path::PathBuf};

    use kithara_devtools_context::common::project::{TestCargoOptions, TestRunner};
    use serde_json::json;
    use tempfile::TempDir;

    use super::*;

    const LANE: &str = "flash-on-http";

    fn fixture() -> (TempDir, RunPaths) {
        let temp = tempfile::tempdir().expect("measurement fixture");
        let paths = RunPaths::new(temp.path(), "run");
        fs::create_dir_all(paths.matrix_dir().join(LANE)).expect("matrix directory");
        let config_path = paths.run_dir.join("nextest.toml");
        fs::write(&config_path, "[profile.perf.junit]\npath = 'junit.xml'\n")
            .expect("nextest config");
        let plan = MatrixPlan {
            format_version: 1,
            run_id: "run".to_owned(),
            commit: "a".repeat(40),
            host: "fixture-host".to_owned(),
            platform: "linux".to_owned(),
            architecture: "x86_64".to_owned(),
            toolchain: "rustc fixture".to_owned(),
            nextest: "nextest fixture".to_owned(),
            nextest_config_sha256: digest(&config_path, MAX_MANIFEST_BYTES as u64, "config")
                .expect("config digest"),
            primary_lane: LANE.to_owned(),
            repeats: 3,
            lanes: vec![PlannedLane {
                name: LANE.to_owned(),
                flash: true,
                runner: ResolvedLane {
                    env: BTreeMap::new(),
                    backend: "http".to_owned(),
                    lane: "workspace".to_owned(),
                    cargo: TestCargoOptions {
                        workspace: true,
                        ..TestCargoOptions::default()
                    },
                    runner: TestRunner::default(),
                    features: vec!["flash".to_owned()],
                },
                arguments: vec!["--stress-count=1".to_owned(), "--retries=0".to_owned()],
            }],
        };
        write_json(&paths.run_dir.join("matrix.json"), &plan).expect("matrix plan");
        for (repeat, seconds) in [(1, 0.1), (2, 0.1), (3, 1.5)] {
            let dir = paths.repeat_dir(LANE, repeat);
            fs::create_dir(&dir).expect("repetition");
            fs::copy(&config_path, dir.join("nextest.toml")).expect("invocation config");
            let inventory = json!({"kithara-clock-metadata-version": 1, "rust-suites": {"demo::tests": {
                "binary-id": "demo::tests", "binary-name": "demo", "status": "listed", "testcases": {
                    "one": {"ignored": false, "filter-match": {"status": "matches"}, "kithara-clock-instrumented": true}
                }
            }}});
            write_json(&dir.join("inventory.json"), &inventory).expect("inventory");
            let xml = format!(
                "<testsuites uuid=\"execution-{repeat}\" timestamp=\"1970-01-01T00:00:01Z\">\
             <testsuite name=\"demo::tests@stress-0\">\
             <testcase name=\"one\" classname=\"demo::tests\" time=\"{seconds}\" \
             timestamp=\"1970-01-01T00:00:01Z\"><system-out>\
             KITHARA_TEST_CLOCK {{\"test\":\"demo::one\",\"mode\":\"flash\",\"elapsed_ns\":0}}\
             </system-out></testcase>\
             </testsuite></testsuites>"
            );
            fs::write(dir.join("junit.xml"), xml).expect("JUnit");
            let meta = RepeatMeta {
                exit_code: Some(0),
                commit: plan.commit.clone(),
                lane: LANE.to_owned(),
                run_id: "run".to_owned(),
                features: vec!["flash".to_owned()],
                duration_secs: 2.0,
                preparation_secs: 0.5,
                repeat,
                started_unix_ms: 900,
                finished_unix_ms: 3000,
                inventory_sha256: digest(
                    &dir.join("inventory.json"),
                    kithara_devtools_context::consts::MAX_INVENTORY_BYTES,
                    "inventory",
                )
                .expect("inventory digest"),
                junit_sha256: Some(
                    digest(
                        &dir.join("junit.xml"),
                        kithara_devtools_context::consts::MAX_JUNIT_BYTES,
                        "JUnit",
                    )
                    .expect("JUnit digest"),
                ),
                nextest_run_id: Some(format!("execution-{repeat}")),
                nextest_config_sha256: plan.nextest_config_sha256.clone(),
            };
            write_json(&dir.join("meta.json"), &meta).expect("receipt");
        }
        (temp, paths)
    }

    fn change_report(paths: &RunPaths, repeat: u32, edit: impl FnOnce(String) -> String) {
        change_lane_report(paths, LANE, repeat, edit);
    }

    fn change_lane_report(
        paths: &RunPaths,
        lane: &str,
        repeat: u32,
        edit: impl FnOnce(String) -> String,
    ) {
        let dir = paths.repeat_dir(lane, repeat);
        let path = dir.join("junit.xml");
        fs::write(
            &path,
            edit(fs::read_to_string(&path).expect("read fixture JUnit")),
        )
        .expect("change fixture JUnit");
        let mut meta: RepeatMeta = read_json(&dir.join("meta.json")).expect("receipt");
        meta.junit_sha256 = Some(
            digest(
                &path,
                kithara_devtools_context::consts::MAX_JUNIT_BYTES,
                "JUnit",
            )
            .expect("digest"),
        );
        write_json(&dir.join("meta.json"), &meta).expect("update fixture binding");
    }

    fn set_lane_case_time(paths: &RunPaths, lane: &str, from: &str, to: &str) {
        for repeat in 1..=3 {
            change_lane_report(paths, lane, repeat, |xml| {
                xml.replace(&format!("time=\"{from}\""), &format!("time=\"{to}\""))
            });
        }
    }

    fn add_second_slow_test(paths: &RunPaths) {
        for repeat in 1..=3 {
            let dir = paths.repeat_dir(LANE, repeat);
            let inventory_path = dir.join("inventory.json");
            let mut inventory: serde_json::Value = read_json(&inventory_path).expect("inventory");
            let cases = &mut inventory["rust-suites"]["demo::tests"]["testcases"];
            cases["two"] = cases["one"].clone();
            write_json(&inventory_path, &inventory).expect("two measured tests");
            change_report(paths, repeat, |xml| {
                let xml = xml
                    .replace("time=\"0.1\"", "time=\"3\"")
                    .replace("time=\"1.5\"", "time=\"3\"");
                let start = xml.find("<testcase ").expect("first case");
                let end = xml.find("</testcase>").expect("case end") + "</testcase>".len();
                let second = xml[start..end]
                    .replace("name=\"one\"", "name=\"two\"")
                    .replace("demo::one", "demo::two")
                    .replace("time=\"3\"", "time=\"2\"");
                xml.replace("</testsuite>", &format!("{second}</testsuite>"))
            });
            let mut meta: RepeatMeta = read_json(&dir.join("meta.json")).expect("receipt");
            meta.inventory_sha256 = digest(
                &inventory_path,
                kithara_devtools_context::consts::MAX_INVENTORY_BYTES,
                "inventory",
            )
            .expect("inventory digest");
            meta.finished_unix_ms = 5000;
            meta.duration_secs = 4.1;
            write_json(&dir.join("meta.json"), &meta).expect("receipt for both cases");
        }
    }

    pub(super) fn add_off_lane(paths: &RunPaths, seconds: f64) {
        const OFF_LANE: &str = "flash-off-http";
        let mut plan: MatrixPlan = read_json(&paths.run_dir.join("matrix.json")).expect("plan");
        plan.lanes.push(PlannedLane {
            name: OFF_LANE.to_owned(),
            flash: false,
            runner: ResolvedLane {
                env: BTreeMap::new(),
                backend: "http".to_owned(),
                lane: "workspace".to_owned(),
                cargo: TestCargoOptions {
                    workspace: true,
                    ..TestCargoOptions::default()
                },
                runner: TestRunner::default(),
                features: Vec::new(),
            },
            arguments: vec!["--stress-count=1".to_owned(), "--retries=0".to_owned()],
        });
        write_json(&paths.run_dir.join("matrix.json"), &plan).expect("two-lane plan");
        fs::create_dir(paths.matrix_dir().join(OFF_LANE)).expect("off-lane directory");
        let config_path = paths.run_dir.join("nextest.toml");
        for repeat in 1..=plan.repeats {
            let dir = paths.repeat_dir(OFF_LANE, repeat);
            fs::create_dir(&dir).expect("off-lane repetition");
            fs::copy(&config_path, dir.join("nextest.toml")).expect("invocation config");
            fs::copy(
                paths.repeat_dir(LANE, repeat).join("inventory.json"),
                dir.join("inventory.json"),
            )
            .expect("off-lane inventory");
            let xml = format!(
                "<testsuites uuid=\"execution-off-{repeat}\" timestamp=\"1970-01-01T00:00:01Z\">\
             <testsuite name=\"demo::tests@stress-0\">\
             <testcase name=\"one\" classname=\"demo::tests\" time=\"{seconds}\" \
             timestamp=\"1970-01-01T00:00:01Z\"><system-out>\
             KITHARA_TEST_CLOCK {{\"test\":\"demo::one\",\"mode\":\"real\",\"elapsed_ns\":0}}\
             </system-out></testcase>\
             </testsuite></testsuites>"
            );
            fs::write(dir.join("junit.xml"), xml).expect("off-lane JUnit");
            let meta = RepeatMeta {
                exit_code: Some(0),
                commit: plan.commit.clone(),
                lane: OFF_LANE.to_owned(),
                run_id: "run".to_owned(),
                features: Vec::new(),
                duration_secs: 2.0,
                preparation_secs: 0.5,
                repeat,
                started_unix_ms: 900,
                finished_unix_ms: 3000,
                inventory_sha256: digest(
                    &dir.join("inventory.json"),
                    kithara_devtools_context::consts::MAX_INVENTORY_BYTES,
                    "inventory",
                )
                .expect("inventory digest"),
                junit_sha256: Some(
                    digest(
                        &dir.join("junit.xml"),
                        kithara_devtools_context::consts::MAX_JUNIT_BYTES,
                        "JUnit",
                    )
                    .expect("JUnit digest"),
                ),
                nextest_run_id: Some(format!("execution-off-{repeat}")),
                nextest_config_sha256: plan.nextest_config_sha256.clone(),
            };
            write_json(&dir.join("meta.json"), &meta).expect("off-lane receipt");
        }
    }

    #[test]
    fn clock_instrumented_cases_require_a_valid_receipt_in_every_repeat() {
        const RECEIPT: &str =
            r#"KITHARA_TEST_CLOCK {"test":"demo::one","mode":"flash","elapsed_ns":0}"#;
        for replacement in [
            String::new(),
            "KITHARA_TEST_CLOCK invalid".to_owned(),
            format!("{RECEIPT}\n{RECEIPT}"),
            RECEIPT.replace("demo::one", "demo::other"),
        ] {
            let (temp, paths) = fixture();
            crate::slow::run(temp.path(), "run", 1000.0, false).expect("complete receipts");
            change_report(&paths, 2, |xml| xml.replace(RECEIPT, &replacement));
            let error = crate::slow::run(temp.path(), "run", 1000.0, false)
                .expect_err("incomplete clocks must fail even without the duration gate");
            assert!(error.to_string().contains("clock receipt"), "{error:#}");
            assert!(crate::slow::load_report(&paths, "run").is_err());
        }
    }

    #[test]
    fn a_matrix_without_any_clock_receipts_is_not_clock_evidence() {
        let (temp, paths) = fixture();
        for repeat in 1..=3 {
            change_report(&paths, repeat, |xml| {
                let start = xml.find("<system-out>").expect("clock output");
                let end =
                    xml.find("</system-out>").expect("clock output end") + "</system-out>".len();
                xml[..start].to_owned() + &xml[end..]
            });
        }
        let error = crate::slow::run(temp.path(), "run", 1000.0, false)
            .expect_err("an entirely lost clock stream cannot establish completeness");
        assert!(error.to_string().contains("clock receipt"), "{error:#}");
        assert!(!paths.slow_json().exists());
    }

    pub(super) fn write_profile_selection(
        paths: &RunPaths,
        lane: &str,
        selected: Vec<(String, String)>,
        limit: Option<NonZeroUsize>,
    ) {
        let (plan, _) = read_matrix(paths, "run").expect("matrix plan");
        let slow = crate::slow::load_report(paths, "run").expect("slow selection settings");
        write_json(
            &paths.profile_evidence_dir(lane).join("selection.json"),
            &crate::profile::ProfileSelection {
                threshold_ms: slow.threshold_ms,
                run_id: "run".to_owned(),
                commit: plan.commit,
                lane: lane.to_owned(),
                limit,
                selected,
            },
        )
        .expect("profile selection");
    }

    fn write_raw_selection(paths: &RunPaths, lane: &str, json: &str) {
        fs::write(
            paths.profile_evidence_dir(lane).join("selection.json"),
            json,
        )
        .expect("raw selection");
    }

    pub(super) fn write_empty_captures(paths: &RunPaths, lane: &str) {
        let profiles = paths.profile_evidence_dir(lane);
        fs::create_dir_all(&profiles).expect("profiles");
        write_json(
            &profiles.join("isolated.json"),
            &Vec::<crate::profile::IsolatedRun>::new(),
        )
        .expect("empty captures");
    }

    fn isolated_capture(
        capture: PathBuf,
        name: &str,
        execution: &str,
    ) -> crate::profile::IsolatedRun {
        crate::profile::IsolatedRun {
            exit_code: Some(0),
            profile_sha256: Some(
                digest(&capture, MAX_MANIFEST_BYTES as u64, "profile capture").expect("digest"),
            ),
            profile_path: capture,
            name: name.to_owned(),
            suite: "demo::tests".to_owned(),
            timed_out: false,
            secs: 1.5,
            execution: execution.to_owned(),
        }
    }

    fn write_named_capture(paths: &RunPaths, name: &str) -> crate::profile::IsolatedRun {
        let profiles = paths.profile_evidence_dir(LANE);
        fs::create_dir_all(&profiles).expect("profiles");
        let capture = crate::profile::capture_path(&profiles, "demo::tests", name);
        fs::create_dir_all(capture.parent().expect("suite directory")).expect("suite directory");
        fs::write(&capture, sampled_profile(0)).expect("sampled capture");
        isolated_capture(capture, name, &format!("ok {name}\n"))
    }

    fn identity(name: &str) -> (String, String) {
        ("demo::tests".to_owned(), name.to_owned())
    }

    fn raw_limit_zero_selection(paths: &RunPaths, selected: &str) -> String {
        let (plan, _) = read_matrix(paths, "run").expect("matrix plan");
        let slow = crate::slow::load_report(paths, "run").expect("slow selection settings");
        format!(
            "{{\"threshold_ms\":{},\"run_id\":\"run\",\"commit\":\"{}\",\"lane\":\"{LANE}\",\"limit\":0,\"selected\":{selected}}}",
            slow.threshold_ms, plan.commit
        )
    }

    pub(super) fn sampled_profile(cpu_delta: i64) -> String {
        json!({
            "meta": {"interval": 1.0},
            "threads": [{
                "samples": {"stack": [0], "threadCPUDelta": [cpu_delta]},
                "stackTable": {"frame": [0], "prefix": [null]},
                "frameTable": {"func": [0]},
                "funcTable": {"name": [0]},
                "stringArray": ["worker"]
            }]
        })
        .to_string()
    }

    pub(super) fn profiled_lane(profile: &str, execution: &str) -> (TempDir, RunPaths, PathBuf) {
        let (temp, paths) = fixture();
        crate::slow::run(temp.path(), "run", 1000.0, false).expect("clock evidence");
        let profiles = paths.profile_evidence_dir(LANE);
        fs::create_dir_all(&profiles).expect("profiles");
        let capture = crate::profile::capture_path(&profiles, "demo::tests", "one");
        fs::create_dir_all(capture.parent().expect("suite directory")).expect("suite directory");
        fs::write(&capture, profile).expect("sampled capture");
        write_json(
            &profiles.join("isolated.json"),
            &vec![isolated_capture(capture.clone(), "one", execution)],
        )
        .expect("profile metadata");
        write_profile_selection(
            &paths,
            LANE,
            vec![("demo::tests".to_owned(), "one".to_owned())],
            None,
        );
        (temp, paths, capture)
    }

    pub(super) fn report_project() -> kithara_devtools_context::common::project::ProjectConfig {
        kithara_devtools_context::common::project::ProjectConfig::default()
    }

    #[test]
    fn report_rejects_an_empty_capture_instead_of_skipping_it() {
        let (temp, paths, _) =
            profiled_lane(r#"{"meta":{"interval":1.0},"threads":[]}"#, "ok one\n");
        assert!(crate::report::run(&report_project(), temp.path(), "run", LANE).is_err());
        assert!(!paths.report_md(LANE).exists());
    }

    #[test]
    fn report_rejects_an_unmeasured_lane_with_no_captures() {
        let (temp, paths) = fixture();
        crate::slow::run(temp.path(), "run", 2000.0, false).expect("clock evidence");
        for lane in ["unmeasured", LANE] {
            let profiles = paths.profile_evidence_dir(lane);
            fs::create_dir_all(&profiles).expect("profiles");
            write_json(
                &profiles.join("isolated.json"),
                &Vec::<crate::profile::IsolatedRun>::new(),
            )
            .expect("empty captures");
            write_profile_selection(&paths, lane, Vec::new(), None);
        }
        let project = report_project();
        let error = crate::report::run(&project, temp.path(), "run", "unmeasured")
            .expect_err("unmeasured lane must fail despite complete empty profile metadata");
        assert_eq!(
            error.to_string(),
            "lane unmeasured has no measured inventory"
        );
        assert!(!paths.report_md("unmeasured").exists());
        crate::report::run(&project, temp.path(), "run", LANE)
            .expect("measured lane without offenders needs no captures");
    }

    #[test]
    fn report_accepts_a_qualified_saved_capture() {
        let (temp, paths, _) = profiled_lane(&sampled_profile(0), "ok one\n");
        crate::report::run(&report_project(), temp.path(), "run", LANE)
            .expect("qualified saved capture");
        assert!(paths.report_md(LANE).is_file());
    }

    #[test]
    fn report_rejects_raw_zero_limit_before_rendering() {
        let project = report_project();
        let (temp, paths) = fixture();
        crate::slow::run(temp.path(), "run", 1000.0, false).expect("measured offender");
        write_empty_captures(&paths, LANE);
        write_raw_selection(&paths, LANE, &raw_limit_zero_selection(&paths, "[]"));
        assert!(crate::report::run(&project, temp.path(), "run", LANE).is_err());
        assert!(!paths.report_md(LANE).exists());

        let (temp, paths) = fixture();
        crate::slow::run(temp.path(), "run", 2000.0, false).expect("clean measured lane");
        write_empty_captures(&paths, LANE);
        write_raw_selection(&paths, LANE, &raw_limit_zero_selection(&paths, "[]"));
        assert!(crate::report::run(&project, temp.path(), "run", LANE).is_err());
        assert!(!paths.report_md(LANE).exists());
    }

    #[test]
    fn report_rejects_empty_captures_when_the_lane_has_offenders() {
        let project = report_project();
        for limit in [None, NonZeroUsize::new(1)] {
            let (temp, paths) = fixture();
            crate::slow::run(temp.path(), "run", 1000.0, false).expect("offender evidence");
            write_empty_captures(&paths, LANE);
            write_profile_selection(&paths, LANE, vec![identity("one")], limit);
            assert!(crate::report::run(&project, temp.path(), "run", LANE).is_err());
            assert!(!paths.report_md(LANE).exists());
        }
    }

    #[test]
    fn report_accepts_empty_captures_on_a_clean_measured_lane() {
        let project = report_project();
        for limit in [None, NonZeroUsize::new(1)] {
            let (temp, paths) = fixture();
            crate::slow::run(temp.path(), "run", 2000.0, false).expect("clean measured lane");
            write_empty_captures(&paths, LANE);
            write_profile_selection(&paths, LANE, Vec::new(), limit);
            crate::report::run(&project, temp.path(), "run", LANE)
                .expect("clean measured lane needs no captures");
            let report = fs::read_to_string(paths.report_md(LANE)).expect("clean report");
            assert!(!report.contains("Pilot profile selection"));

            let (temp, paths) = fixture();
            set_lane_case_time(&paths, LANE, "1.5", "0.1");
            add_off_lane(&paths, 1.5);
            crate::slow::run(temp.path(), "run", 1000.0, false).expect("other-lane offender");
            write_empty_captures(&paths, LANE);
            write_profile_selection(&paths, LANE, Vec::new(), limit);
            crate::report::run(&project, temp.path(), "run", LANE)
                .expect("other-lane offenders do not require this lane's captures");
            let report = fs::read_to_string(paths.report_md(LANE)).expect("other-lane report");
            assert!(!report.contains("Pilot profile selection"));
        }
    }

    #[test]
    fn report_accepts_pilot_and_full_positive_limits() {
        let project = report_project();
        let (temp, paths) = fixture();
        add_second_slow_test(&paths);
        crate::slow::run(temp.path(), "run", 1000.0, false).expect("two offenders");
        let first = write_named_capture(&paths, "one");
        write_json(
            &paths.profile_evidence_dir(LANE).join("isolated.json"),
            &[first],
        )
        .expect("pilot metadata");
        write_profile_selection(&paths, LANE, vec![identity("one")], NonZeroUsize::new(1));
        crate::report::run(&project, temp.path(), "run", LANE).expect("pilot 1 of 2");
        let report = fs::read_to_string(paths.report_md(LANE)).expect("pilot report");
        assert!(report.contains("Pilot profile selection: 1 of 2"));

        for limit in [NonZeroUsize::new(2), NonZeroUsize::new(3)] {
            let first = write_named_capture(&paths, "one");
            let second = write_named_capture(&paths, "two");
            write_json(
                &paths.profile_evidence_dir(LANE).join("isolated.json"),
                &[first, second],
            )
            .expect("full metadata");
            write_profile_selection(&paths, LANE, vec![identity("one"), identity("two")], limit);
            crate::report::run(&project, temp.path(), "run", LANE).expect("full coverage");
            let report = fs::read_to_string(paths.report_md(LANE)).expect("full report");
            assert!(!report.contains("Pilot profile selection"));
        }
    }

    #[test]
    fn report_rejects_a_wrong_ordered_positive_prefix() {
        let (temp, paths) = fixture();
        add_second_slow_test(&paths);
        crate::slow::run(temp.path(), "run", 1000.0, false).expect("two offenders");
        let second = write_named_capture(&paths, "two");
        write_json(
            &paths.profile_evidence_dir(LANE).join("isolated.json"),
            &[second],
        )
        .expect("wrong prefix metadata");
        write_profile_selection(&paths, LANE, vec![identity("two")], NonZeroUsize::new(1));
        assert!(crate::report::run(&report_project(), temp.path(), "run", LANE).is_err());
        assert!(!paths.report_md(LANE).exists());
    }

    #[test]
    fn report_requires_a_capture_when_max_equals_the_threshold() {
        let (temp, paths) = fixture();
        set_lane_case_time(&paths, LANE, "0.1", "1.0");
        set_lane_case_time(&paths, LANE, "1.5", "1.0");
        crate::slow::run(temp.path(), "run", 1000.0, false).expect("max equals threshold");
        write_empty_captures(&paths, LANE);
        write_profile_selection(&paths, LANE, vec![identity("one")], None);
        assert!(crate::report::run(&report_project(), temp.path(), "run", LANE).is_err());
        assert!(!paths.report_md(LANE).exists());

        let run = write_named_capture(&paths, "one");
        write_json(
            &paths.profile_evidence_dir(LANE).join("isolated.json"),
            &[run],
        )
        .expect("threshold capture");
        crate::report::run(&report_project(), temp.path(), "run", LANE)
            .expect("max equal to threshold still requires and accepts a capture");
        assert!(paths.report_md(LANE).is_file());
    }

    #[test]
    fn saved_evidence_survives_empty_recollection_after_the_threshold_rises() {
        let (temp, paths, capture) = profiled_lane(&sampled_profile(0), "ok one\n");
        let project = report_project();
        crate::report::run(&project, temp.path(), "run", LANE).expect("qualified saved evidence");
        let bundle = paths.profile_evidence_dir(LANE);
        let isolated_path = bundle.join("isolated.json");
        let selection_path = bundle.join("selection.json");
        let isolated_bytes = fs::read(&isolated_path).expect("isolated bytes");
        let selection_bytes = fs::read(&selection_path).expect("selection bytes");
        let capture_bytes = fs::read(&capture).expect("capture bytes");

        crate::slow::run(temp.path(), "run", 2000.0, false).expect("threshold above every max");
        let target_root = temp.path().join("profile-targets");
        let params = crate::profile::ProfileParams {
            limit: None,
            data_dir: temp.path().to_owned(),
            target_root: target_root.clone(),
            lane: LANE.to_owned(),
            run_id: "run".to_owned(),
            timeout_secs: 1,
        };
        let error = crate::profile::run(&params, &project, temp.path())
            .expect_err("existing metadata must block empty recollection");
        assert_eq!(
            error.to_string(),
            format!("profile evidence already exists: {}", bundle.display())
        );
        assert_eq!(
            fs::read(&isolated_path).expect("preserved isolated"),
            isolated_bytes
        );
        assert_eq!(
            fs::read(&selection_path).expect("preserved selection"),
            selection_bytes
        );
        assert_eq!(
            fs::read(&capture).expect("preserved capture"),
            capture_bytes
        );
        assert!(!target_root.exists());

        crate::slow::run(temp.path(), "run", 1000.0, false).expect("restore original threshold");
        crate::report::run(&project, temp.path(), "run", LANE)
            .expect("restored threshold keeps saved evidence valid");
        assert!(paths.report_md(LANE).is_file());
    }

    #[test]
    fn rerunning_slow_with_a_new_threshold_cannot_requalify_a_pilot() {
        let (temp, paths) = fixture();
        add_second_slow_test(&paths);
        crate::slow::run(temp.path(), "run", 1000.0, false).expect("original slow threshold");
        let profiles = paths.profile_evidence_dir(LANE);
        let first = write_named_capture(&paths, "one");
        write_json(&profiles.join("isolated.json"), &[first]).expect("pilot capture metadata");
        write_profile_selection(&paths, LANE, vec![identity("one")], NonZeroUsize::new(1));
        let project = report_project();
        crate::report::run(&project, temp.path(), "run", LANE).expect("original pilot");
        let pilot = fs::read_to_string(paths.report_md(LANE)).expect("pilot report");
        assert!(pilot.contains("Pilot profile selection: 1 of 2"));

        crate::slow::run(temp.path(), "run", 2500.0, false).expect("recomputed slow threshold");
        let error = crate::report::run(&project, temp.path(), "run", LANE)
            .expect_err("new threshold cannot turn an old pilot into full coverage");
        assert_eq!(error.to_string(), "profile selection threshold mismatch");
        let invalidated = fs::read_to_string(paths.report_md(LANE)).expect("prior owned report");
        assert!(invalidated.contains("Status: INVALID"));

        crate::slow::run(temp.path(), "run", 1000.0, false).expect("restore original threshold");
        crate::report::run(&project, temp.path(), "run", LANE)
            .expect("same threshold keeps pilot valid");
        assert_eq!(
            fs::read_to_string(paths.report_md(LANE)).expect("restored pilot"),
            pilot
        );
    }

    #[test]
    fn report_rejects_zero_execution_changed_digest_and_context_mismatch() {
        let (temp, paths, _) = profiled_lane(&sampled_profile(0), "");
        assert!(crate::report::run(&report_project(), temp.path(), "run", LANE).is_err());
        assert!(!paths.report_md(LANE).exists());

        let (temp, paths, capture) = profiled_lane(&sampled_profile(0), "ok one\n");
        fs::write(&capture, sampled_profile(900)).expect("changed capture");
        assert!(crate::report::run(&report_project(), temp.path(), "run", LANE).is_err());
        assert!(!paths.report_md(LANE).exists());

        let (temp, paths, _) = profiled_lane(&sampled_profile(0), "ok one\n");
        write_json(
            &paths.profile_evidence_dir(LANE).join("selection.json"),
            &crate::profile::ProfileSelection {
                threshold_ms: 1000.0,
                run_id: "run".to_owned(),
                commit: "b".repeat(40),
                lane: LANE.to_owned(),
                limit: None,
                selected: vec![("demo::tests".to_owned(), "one".to_owned())],
            },
        )
        .expect("mismatched selection");
        assert!(crate::report::run(&report_project(), temp.path(), "run", LANE).is_err());
        assert!(!paths.report_md(LANE).exists());
    }

    #[test]
    fn report_rejects_malformed_sample_geometry_and_absent_cpu() {
        for profile in [
            json!({
                "meta": {"interval": 1.0},
                "threads": [{
                    "samples": {"length": 2, "stack": [0], "threadCPUDelta": [900, 0]},
                    "stackTable": {"frame": [0], "prefix": [null]},
                    "frameTable": {"func": [0]},
                    "funcTable": {"name": [0]},
                    "stringArray": ["worker"]
                }]
            })
            .to_string(),
            json!({
                "meta": {"interval": 1.0},
                "threads": [{
                    "samples": {"stack": [0], "threadCPUDelta": [900, 0]},
                    "stackTable": {"frame": [0], "prefix": [null]},
                    "frameTable": {"func": [0]},
                    "funcTable": {"name": [0]},
                    "stringArray": ["worker"]
                }]
            })
            .to_string(),
            json!({
                "meta": {"interval": 1.0},
                "threads": [{
                    "samples": {"stack": [0, 0], "threadCPUDelta": [900]},
                    "stackTable": {"frame": [0], "prefix": [null]},
                    "frameTable": {"func": [0]},
                    "funcTable": {"name": [0]},
                    "stringArray": ["worker"]
                }]
            })
            .to_string(),
            json!({
                "meta": {"interval": 1.0},
                "threads": [{
                    "samples": {"stack": [0]},
                    "stackTable": {"frame": [0], "prefix": [null]},
                    "frameTable": {"func": [0]},
                    "funcTable": {"name": [0]},
                    "stringArray": ["worker"]
                }]
            })
            .to_string(),
        ] {
            let (temp, paths, _) = profiled_lane(&profile, "ok one\n");
            assert!(crate::report::run(&report_project(), temp.path(), "run", LANE).is_err());
            assert!(!paths.report_md(LANE).exists());
        }

        for cpu in [0, 900] {
            let (temp, paths, _) = profiled_lane(&sampled_profile(cpu), "ok one\n");
            crate::report::run(&report_project(), temp.path(), "run", LANE)
                .expect("coherent CPU columns");
            assert!(paths.report_md(LANE).is_file());
        }
    }

    #[test]
    fn clock_declarations_cannot_change_between_repetitions() {
        let (_temp, paths) = fixture();
        let dir = paths.repeat_dir(LANE, 2);
        let path = dir.join("inventory.json");
        let mut inventory: serde_json::Value = read_json(&path).expect("inventory");
        inventory["rust-suites"]["demo::tests"]["testcases"]["one"]["kithara-clock-instrumented"] =
            json!(false);
        write_json(&path, &inventory).expect("changed declaration");
        let mut meta: RepeatMeta = read_json(&dir.join("meta.json")).expect("receipt");
        meta.inventory_sha256 = digest(
            &path,
            kithara_devtools_context::consts::MAX_INVENTORY_BYTES,
            "inventory",
        )
        .expect("new inventory digest");
        write_json(&dir.join("meta.json"), &meta).expect("updated receipt");
        assert!(read_matrix(&paths, "run").is_err());
    }

    #[test]
    fn complete_matrix_retains_every_measurement_and_outlier() {
        let (_temp, paths) = fixture();
        let (plan, runs) = read_matrix(&paths, "run").expect("complete matrix");
        assert_eq!(plan.repeats, 3);
        assert_eq!(runs.len(), 3);
        assert_eq!(
            runs.iter()
                .map(|(_, cases, _)| cases[0].secs)
                .collect::<Vec<_>>(),
            [0.1, 0.1, 1.5]
        );
    }

    #[test]
    fn missing_repetition_and_unexpected_repetition_are_rejected() {
        let (_temp, paths) = fixture();
        fs::rename(paths.repeat_dir(LANE, 3), paths.repeat_dir(LANE, 4))
            .expect("change repetition");
        assert!(read_matrix(&paths, "run").is_err());
        fs::remove_dir_all(paths.repeat_dir(LANE, 4)).expect("remove fixture repetition");
        assert!(read_matrix(&paths, "run").is_err());
    }

    #[test]
    fn missing_inventory_report_and_receipt_are_rejected() {
        for name in ["inventory.json", "junit.xml", "meta.json", "nextest.toml"] {
            let (_temp, paths) = fixture();
            fs::remove_file(paths.repeat_dir(LANE, 2).join(name)).expect("remove fixture artifact");
            assert!(read_matrix(&paths, "run").is_err(), "{name}");
        }
    }

    #[test]
    fn original_and_invocation_configuration_are_content_bound() {
        for invocation in [false, true] {
            let (_temp, paths) = fixture();
            let path = if invocation {
                paths.repeat_dir(LANE, 2)
            } else {
                paths.run_dir.clone()
            }
            .join("nextest.toml");
            fs::write(path, "[profile.perf]\nretries = 5\n")
                .expect("change retained configuration");
            assert!(read_matrix(&paths, "run").is_err());
        }
    }

    #[test]
    fn changing_report_without_rebinding_is_rejected() {
        let (_temp, paths) = fixture();
        let path = paths.repeat_dir(LANE, 1).join("junit.xml");
        let xml = fs::read_to_string(&path).expect("fixture JUnit");
        fs::write(path, xml.replace("0.1", "0.2")).expect("change raw report");
        assert!(read_matrix(&paths, "run").is_err());
    }

    #[test]
    fn a_reused_execution_is_rejected_even_with_matching_digests() {
        let (_temp, paths) = fixture();
        change_report(&paths, 2, |xml| xml.replace("execution-2", "execution-1"));
        let path = paths.repeat_dir(LANE, 2).join("meta.json");
        let mut meta: RepeatMeta = read_json(&path).expect("fixture receipt");
        meta.nextest_run_id = Some("execution-1".to_owned());
        write_json(&path, &meta).expect("rebind execution");
        assert!(read_matrix(&paths, "run").is_err());
    }

    #[test]
    fn valid_junit_outside_its_execution_interval_is_rejected() {
        let (_temp, paths) = fixture();
        let path = paths.repeat_dir(LANE, 1).join("meta.json");
        let mut meta: RepeatMeta = read_json(&path).expect("fixture receipt");
        meta.started_unix_ms = 2000;
        meta.finished_unix_ms = 4000;
        write_json(&path, &meta).expect("change interval");
        assert!(read_matrix(&paths, "run").is_err());
    }

    #[test]
    fn failed_retried_duplicate_and_invalid_duration_cases_are_rejected() {
        for replacement in [
            "<failure>broken</failure></testcase>",
            "<flakyFailure>broken</flakyFailure></testcase>",
        ] {
            let (_temp, paths) = fixture();
            change_report(&paths, 1, |xml| xml.replace("</testcase>", replacement));
            assert!(read_matrix(&paths, "run").is_err());
        }
        let (_temp, paths) = fixture();
        change_report(&paths, 1, |xml| xml.replace("time=\"0.1\"", "time=\"NaN\""));
        assert!(read_matrix(&paths, "run").is_err());
        let (_temp, paths) = fixture();
        change_report(&paths, 1, |xml| {
            let start = xml.find("<testcase ").expect("case start");
            let end = xml.find("</testcase>").expect("case end") + "</testcase>".len();
            let duplicate = xml[start..end].to_owned();
            xml.replace("</testsuite>", &(duplicate + "</testsuite>"))
        });
        assert!(read_matrix(&paths, "run").is_err());
    }

    #[test]
    fn threshold_check_retains_the_report_and_rejects_outlier() {
        let (temp, paths) = fixture();
        assert!(crate::slow::run(temp.path(), "run", 1000.0, true).is_err());
        assert!(paths.slow_json().is_file());
        let report: serde_json::Value = read_json(&paths.slow_json()).expect("saved slow report");
        assert_eq!(report["tests"][0]["lanes"][LANE]["max_ms"], 1500.0);
        crate::slow::run(temp.path(), "run", 1000.0, false).expect("diagnostic action");
    }

    #[test]
    fn a_changed_selection_is_rejected_after_each_run_is_individually_valid() {
        let (_temp, paths) = fixture();
        let dir = paths.repeat_dir(LANE, 2);
        let inventory = dir.join("inventory.json");
        let text = fs::read_to_string(&inventory).expect("inventory");
        fs::write(&inventory, text.replace("\"one\"", "\"two\"")).expect("change selection");
        change_report(&paths, 2, |xml| xml.replace("name=\"one\"", "name=\"two\""));
        let path = dir.join("meta.json");
        let mut meta: RepeatMeta = read_json(&path).expect("receipt");
        meta.inventory_sha256 = digest(
            &inventory,
            kithara_devtools_context::consts::MAX_INVENTORY_BYTES,
            "inventory",
        )
        .expect("rebind inventory");
        write_json(&path, &meta).expect("update receipt");
        read_primary_evidence(
            &inventory,
            &dir.join("junit.xml"),
            1,
            &StressRenderBudgets::default(),
        )
        .expect("the changed invocation is individually complete");
        assert!(read_matrix(&paths, "run").is_err());
    }

    #[test]
    fn receipt_coordinate_source_features_and_result_are_required() {
        for (field, value) in [
            ("repeat", json!(3)),
            ("lane", json!("flash-off-http")),
            ("commit", json!("b".repeat(40))),
            ("features", json!([])),
            ("exit_code", json!(1)),
        ] {
            let (_temp, paths) = fixture();
            let path = paths.repeat_dir(LANE, 1).join("meta.json");
            let mut meta: serde_json::Value = read_json(&path).expect("receipt");
            meta[field] = value;
            write_json(&path, &meta).expect("change receipt");
            assert!(read_matrix(&paths, "run").is_err(), "{field}");
        }
    }

    #[test]
    fn a_threshold_equal_to_the_maximum_still_fails() {
        let (temp, _paths) = fixture();
        assert!(crate::slow::run(temp.path(), "run", 1500.0, true).is_err());
        crate::slow::run(temp.path(), "run", 1500.1, true)
            .expect("every measurement is strictly below the selected threshold");
    }

    #[test]
    fn invalid_thresholds_are_rejected_before_reading_evidence() {
        let temp = tempfile::tempdir().expect("threshold fixture");
        for threshold in [0.0, -1.0, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let error = crate::slow::run(temp.path(), "absent", threshold, true)
                .expect_err("invalid threshold");
            assert!(error.to_string().contains("finite and greater than zero"));
        }
    }

    #[test]
    fn cached_results_cannot_replace_raw_measurements() {
        let (temp, paths) = fixture();
        crate::slow::run(temp.path(), "run", 1000.0, false).expect("generate report");
        let mut cached: serde_json::Value = read_json(&paths.slow_json()).expect("cached report");
        cached["tests"] = json!([]);
        cached["primary_lane"] = json!("foreign-lane");
        write_json(&paths.slow_json(), &cached).expect("replace derived data");
        let report = crate::slow::load_report(&paths, "run").expect("raw evidence recomputed");
        assert_eq!(report.tests.len(), 1);
        assert_eq!(report.primary_lane, LANE);
        fs::remove_file(paths.repeat_dir(LANE, 3).join("junit.xml")).expect("remove raw report");
        assert!(crate::slow::load_report(&paths, "run").is_err());
    }
}

#[cfg(test)]
#[path = "../tests/contracts/report_lifecycle.rs"]
mod report_lifecycle_tests;
