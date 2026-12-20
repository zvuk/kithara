use std::{fs, path::Path};

use clap::Parser;
use kithara_devtools_context::Ctx;

use super::tests::{change_report, profiled_lane, report_project, sampled_profile};

const LANE: &str = "flash-on-http";
const CLOCK_RECEIPT: &str =
    r#"KITHARA_TEST_CLOCK {"test":"demo::one","mode":"flash","elapsed_ns":0}"#;

#[derive(Parser)]
struct Cli {
    #[command(flatten)]
    args: crate::PerfArgs,
}

fn run_report(root: &Path, lane: Option<&str>) -> anyhow::Result<()> {
    let data_dir = root.to_str().expect("measurement data directory");
    let mut argv = vec!["perf", "report", "--data-dir", data_dir, "--run-id", "run"];
    if let Some(lane) = lane {
        argv.push("--lane");
        argv.push(lane);
    }
    let cli = Cli::try_parse_from(argv).expect("report command");
    let ctx = Ctx::new(root.to_owned(), report_project());
    crate::run(&cli.args, &ctx)
}

fn valid_owned_report(paths: &super::RunPaths) -> String {
    let report = fs::read_to_string(paths.report_md(LANE)).expect("owned report");
    assert!(report.contains("Status: VALID"));
    report
}

fn assert_invalid_owned_report(paths: &super::RunPaths) {
    let report = fs::read_to_string(paths.report_md(LANE)).expect("invalidated report");
    assert!(report.contains("Status: INVALID"));
    assert!(report.contains("Lane: flash-on-http"));
    assert!(report.contains("Run: run"));
}

fn assert_plan_intact_and_matrix_unqualified(paths: &super::RunPaths) {
    let plan = super::read_plan(paths, "run").expect("matrix.json remains readable");
    assert_eq!(plan.primary_lane, LANE);
    assert!(super::read_matrix(paths, "run").is_err());
}

#[test]
fn auto_lane_report_invalidates_corrupt_junit_and_requalifies_after_restore() {
    let (temp, paths, _) = profiled_lane(&sampled_profile(0), "ok one\n");
    run_report(temp.path(), None).expect("valid auto-lane report");
    let valid = valid_owned_report(&paths);

    let junit = paths.repeat_dir(LANE, 1).join("junit.xml");
    let original = fs::read(&junit).expect("JUnit bytes");
    fs::write(&junit, b"<not-junit/>").expect("corrupt JUnit");
    assert_plan_intact_and_matrix_unqualified(&paths);

    run_report(temp.path(), None).expect_err("corrupt JUnit cannot qualify");
    assert_invalid_owned_report(&paths);

    fs::write(&junit, original).expect("restore JUnit");
    run_report(temp.path(), None).expect("restored auto-lane report");
    assert_eq!(
        fs::read_to_string(paths.report_md(LANE)).expect("restored report"),
        valid
    );
}

#[test]
fn auto_lane_report_invalidates_corrupt_slow_json_and_requalifies_after_restore() {
    let (temp, paths, _) = profiled_lane(&sampled_profile(0), "ok one\n");
    run_report(temp.path(), None).expect("valid auto-lane report");
    let valid = valid_owned_report(&paths);

    let slow = paths.slow_json();
    let original = fs::read(&slow).expect("slow.json bytes");
    fs::write(&slow, b"{").expect("corrupt slow.json");
    super::read_plan(&paths, "run").expect("matrix.json remains readable");
    assert!(crate::slow::load_report(&paths, "run").is_err());

    run_report(temp.path(), None).expect_err("corrupt slow.json cannot qualify");
    assert_invalid_owned_report(&paths);

    fs::write(&slow, original).expect("restore slow.json");
    run_report(temp.path(), None).expect("restored auto-lane report");
    assert_eq!(
        fs::read_to_string(paths.report_md(LANE)).expect("restored report"),
        valid
    );
}

#[test]
fn auto_lane_report_invalidates_corrupt_clock_receipts_and_requalifies_after_restore() {
    let (temp, paths, _) = profiled_lane(&sampled_profile(0), "ok one\n");
    run_report(temp.path(), None).expect("valid auto-lane report");
    let valid = valid_owned_report(&paths);

    let dir = paths.repeat_dir(LANE, 2);
    let junit = dir.join("junit.xml");
    let meta = dir.join("meta.json");
    let junit_bytes = fs::read(&junit).expect("JUnit bytes");
    let meta_bytes = fs::read(&meta).expect("receipt bytes");
    change_report(&paths, 2, |xml| {
        xml.replace(CLOCK_RECEIPT, "KITHARA_TEST_CLOCK invalid")
    });
    super::read_plan(&paths, "run").expect("matrix.json remains readable");
    let error = crate::slow::load_report(&paths, "run").expect_err("clock receipt");
    assert!(format!("{error:#}").contains("clock receipt"), "{error:#}");

    run_report(temp.path(), None).expect_err("corrupt clock receipts cannot qualify");
    assert_invalid_owned_report(&paths);

    fs::write(&junit, junit_bytes).expect("restore JUnit");
    fs::write(&meta, meta_bytes).expect("restore receipt");
    run_report(temp.path(), None).expect("restored auto-lane report");
    assert_eq!(
        fs::read_to_string(paths.report_md(LANE)).expect("restored report"),
        valid
    );
}

#[test]
fn explicit_lane_report_invalidates_corrupt_junit() {
    let (temp, paths, _) = profiled_lane(&sampled_profile(0), "ok one\n");
    run_report(temp.path(), Some(LANE)).expect("valid explicit-lane report");
    valid_owned_report(&paths);

    let junit = paths.repeat_dir(LANE, 1).join("junit.xml");
    fs::write(&junit, b"<not-junit/>").expect("corrupt JUnit");
    assert_plan_intact_and_matrix_unqualified(&paths);

    run_report(temp.path(), Some(LANE)).expect_err("explicit lane still qualifies evidence");
    assert_invalid_owned_report(&paths);
}

#[test]
fn failed_auto_lane_report_without_prior_output_writes_nothing() {
    let (temp, paths, _) = profiled_lane(&sampled_profile(0), "ok one\n");
    let junit = paths.repeat_dir(LANE, 1).join("junit.xml");
    fs::write(&junit, b"<not-junit/>").expect("corrupt JUnit");
    assert_plan_intact_and_matrix_unqualified(&paths);
    assert!(!paths.report_md(LANE).exists());

    run_report(temp.path(), None).expect_err("corrupt JUnit cannot qualify");
    assert!(!paths.report_md(LANE).exists());
}

#[test]
fn auto_lane_report_leaves_a_foreign_report_untouched() {
    let (temp, paths, _) = profiled_lane(&sampled_profile(0), "ok one\n");
    let foreign = b"# foreign report\nkeep these bytes\n";
    fs::write(paths.report_md(LANE), foreign).expect("foreign report");

    let error = run_report(temp.path(), None).expect_err("unowned report must stay untouched");
    assert!(format!("{error:#}").contains("unowned report"), "{error:#}");
    assert_eq!(
        fs::read(paths.report_md(LANE)).expect("preserved foreign report"),
        foreign
    );
}

#[test]
fn unreadable_matrix_cannot_resolve_the_default_lane() {
    let (temp, paths, _) = profiled_lane(&sampled_profile(0), "ok one\n");
    run_report(temp.path(), None).expect("valid auto-lane report");
    let valid = fs::read(paths.report_md(LANE)).expect("owned report bytes");

    fs::write(paths.run_dir.join("matrix.json"), b"{").expect("unreadable matrix");
    assert!(super::read_plan(&paths, "run").is_err());

    run_report(temp.path(), None).expect_err("unreadable matrix cannot resolve a lane");
    assert_eq!(
        fs::read(paths.report_md(LANE)).expect("prior owned report"),
        valid
    );
}
