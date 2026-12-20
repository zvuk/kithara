use std::fs;

use sha2::{Digest, Sha256};

use super::tests::{
    add_off_lane, profiled_lane, report_project, sampled_profile, write_empty_captures,
    write_profile_selection,
};

const LANE: &str = "flash-on-http";
const OFF_LANE: &str = "flash-off-http";

fn commit() -> String {
    "a".repeat(40)
}

fn prepare_off_lane(paths: &super::RunPaths, temp: &std::path::Path) {
    add_off_lane(paths, 0.5);
    crate::slow::run(temp, "run", 1000.0, false).expect("slow report with off lane");
    write_empty_captures(paths, OFF_LANE);
    write_profile_selection(paths, OFF_LANE, Vec::new(), None);
}

#[test]
fn valid_report_includes_lane_threshold_run_commit_and_provenance() {
    let (temp, paths, capture) = profiled_lane(&sampled_profile(0), "ok one\n");
    crate::report::run(&report_project(), temp.path(), "run", LANE).expect("qualified report");
    let report = fs::read_to_string(paths.report_md(LANE)).expect("valid report");
    let digest = hex::encode(Sha256::digest(fs::read(&capture).expect("capture bytes")));

    assert!(report.contains("Status: VALID"));
    assert!(report.contains("Lane: flash-on-http"));
    assert!(report.contains("Threshold: 1000"));
    assert!(report.contains("Run: run"));
    assert!(report.contains(&format!("Commit: {}", commit())));
    assert!(report.starts_with("<!-- kithara-perf-report:v1:"));
    assert!(report.contains("## Capture provenance"));
    assert!(report.contains(&digest));
    assert!(report.contains("digest="));
    assert!(!paths.run_dir.join("report.md").exists());
}

#[test]
fn two_measured_lanes_keep_distinct_paths_and_content() {
    let (temp, paths, _) = profiled_lane(&sampled_profile(0), "ok one\n");
    prepare_off_lane(&paths, temp.path());
    let project = report_project();

    crate::report::run(&project, temp.path(), "run", LANE).expect("on-lane report");
    let on_report = fs::read(paths.report_md(LANE)).expect("on-lane bytes");
    crate::report::run(&project, temp.path(), "run", OFF_LANE).expect("off-lane report");
    let off_report = fs::read(paths.report_md(OFF_LANE)).expect("off-lane bytes");

    assert_ne!(paths.report_md(LANE), paths.report_md(OFF_LANE));
    assert_ne!(on_report, off_report);
    assert!(String::from_utf8_lossy(&on_report).contains("Lane: flash-on-http"));
    assert!(String::from_utf8_lossy(&off_report).contains("Lane: flash-off-http"));

    crate::report::run(&project, temp.path(), "run", LANE).expect("on-lane rewrite");
    assert_eq!(
        fs::read(paths.report_md(OFF_LANE)).expect("preserved off-lane report"),
        off_report
    );
}

#[test]
fn owned_report_invalidates_on_threshold_mismatch_and_requalifies_after_restore() {
    let (temp, paths, _) = profiled_lane(&sampled_profile(0), "ok one\n");
    let project = report_project();
    crate::report::run(&project, temp.path(), "run", LANE).expect("original report");
    let valid = fs::read_to_string(paths.report_md(LANE)).expect("valid report");
    assert!(valid.contains("Status: VALID"));
    assert!(valid.contains("## Totals across profiled tests"));

    crate::slow::run(temp.path(), "run", 2500.0, false).expect("raised threshold");
    let error = crate::report::run(&project, temp.path(), "run", LANE)
        .expect_err("threshold mismatch cannot requalify");
    assert_eq!(error.to_string(), "profile selection threshold mismatch");
    let invalid = fs::read_to_string(paths.report_md(LANE)).expect("invalidated report");
    assert!(invalid.contains("Status: INVALID"));
    assert!(invalid.contains("Reason:"));
    assert!(invalid.contains("Lane: flash-on-http"));
    assert!(invalid.contains("Run: run"));
    assert!(!invalid.contains("## Totals across profiled tests"));
    assert!(!invalid.contains("on-CPU"));

    crate::slow::run(temp.path(), "run", 1000.0, false).expect("restored threshold");
    crate::report::run(&project, temp.path(), "run", LANE).expect("restored qualification");
    assert_eq!(
        fs::read_to_string(paths.report_md(LANE)).expect("restored report"),
        valid
    );
}

#[test]
fn owned_report_invalidates_on_modified_capture_and_requalifies_after_restore() {
    let original = sampled_profile(0);
    let (temp, paths, capture) = profiled_lane(&original, "ok one\n");
    let project = report_project();
    crate::report::run(&project, temp.path(), "run", LANE).expect("original report");
    let valid = fs::read_to_string(paths.report_md(LANE)).expect("valid report");

    fs::write(&capture, sampled_profile(900)).expect("modified capture");
    let error = crate::report::run(&project, temp.path(), "run", LANE)
        .expect_err("modified capture cannot requalify");
    assert!(format!("{error:#}").contains("profile digest mismatch"));
    let invalid = fs::read_to_string(paths.report_md(LANE)).expect("invalidated report");
    assert!(invalid.contains("Status: INVALID"));
    assert!(!invalid.contains("## Totals across profiled tests"));
    assert!(!invalid.contains("on-CPU"));

    fs::write(&capture, original).expect("restored capture");
    crate::report::run(&project, temp.path(), "run", LANE).expect("restored qualification");
    assert_eq!(
        fs::read_to_string(paths.report_md(LANE)).expect("restored report"),
        valid
    );
}

#[test]
fn unowned_report_is_preserved_byte_for_byte() {
    let (temp, paths, _) = profiled_lane(&sampled_profile(0), "ok one\n");
    let foreign = b"# foreign report\nkeep these bytes\n";
    fs::write(paths.report_md(LANE), foreign).expect("foreign report");

    let error = crate::report::run(&report_project(), temp.path(), "run", LANE)
        .expect_err("unowned report must stay untouched");
    assert!(format!("{error:#}").contains("unowned report"));
    assert_eq!(
        fs::read(paths.report_md(LANE)).expect("preserved foreign report"),
        foreign
    );
}

#[test]
fn invalidation_does_not_touch_the_other_lane() {
    let (temp, paths, capture) = profiled_lane(&sampled_profile(0), "ok one\n");
    prepare_off_lane(&paths, temp.path());
    let project = report_project();
    crate::report::run(&project, temp.path(), "run", LANE).expect("on-lane report");
    crate::report::run(&project, temp.path(), "run", OFF_LANE).expect("off-lane report");
    let off_report = fs::read(paths.report_md(OFF_LANE)).expect("off-lane bytes");

    fs::write(&capture, sampled_profile(900)).expect("modified on-lane capture");
    assert!(crate::report::run(&project, temp.path(), "run", LANE).is_err());
    let invalid = fs::read_to_string(paths.report_md(LANE)).expect("invalidated on-lane report");
    assert!(invalid.contains("Status: INVALID"));
    assert_eq!(
        fs::read(paths.report_md(OFF_LANE)).expect("untouched off-lane report"),
        off_report
    );
}

#[test]
fn quoted_owned_report_does_not_authorize_replacement_of_an_unowned_document() {
    let (temp, paths, _) = profiled_lane(&sampled_profile(0), "ok one\n");
    let project = report_project();
    crate::report::run(&project, temp.path(), "run", LANE).expect("owned report");
    let valid = fs::read_to_string(paths.report_md(LANE)).expect("owned report bytes");
    let foreign = format!("# Another document\n\nQuoted report:\n{valid}");
    fs::write(paths.report_md(LANE), &foreign).expect("unowned document quoting a report");
    assert!(crate::report::run(&project, temp.path(), "run", LANE).is_err());
    assert_eq!(
        fs::read_to_string(paths.report_md(LANE)).expect("preserved document"),
        foreign
    );
}

#[test]
fn profile_bundle_requalifies_after_relocation() {
    let (temp, paths, _) = profiled_lane(&sampled_profile(0), "ok one\n");
    let project = report_project();
    crate::report::run(&project, temp.path(), "run", LANE).expect("original qualification");
    let original = fs::read(paths.report_md(LANE)).expect("original report");
    let records: Vec<crate::profile::IsolatedRun> = serde_json::from_slice(
        &fs::read(paths.profile_evidence_dir(LANE).join("isolated.json"))
            .expect("capture metadata"),
    )
    .expect("capture records");
    assert!(records.iter().all(|run| run.profile_path.is_relative()));
    let relocated = tempfile::tempdir().expect("extracted artifact root");
    fs::rename(&paths.run_dir, relocated.path().join("run")).expect("relocate artifact tree");
    assert!(!paths.run_dir.exists());
    crate::report::run(&project, relocated.path(), "run", LANE)
        .expect("relocated bundle requalification");
    let relocated_paths = super::RunPaths::new(relocated.path(), "run");
    assert_eq!(
        fs::read(relocated_paths.report_md(LANE)).expect("relocated report"),
        original
    );
}
