use std::{collections::BTreeMap, num::NonZeroUsize, path::Path};

use sha2::{Digest, Sha256};

use super::*;
use crate::{
    contract_fixtures::gecko_profile as sampled_profile,
    gecko::{ProfileSummary, WaitBucket},
    profile::{IsolatedRun, ProfileSelection, capture_path, relative_capture_path},
    slow::{LaneStat, SlowReport, SlowTest},
};

const COMMIT: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const LANE: &str = "flash-on-http";

fn empty_provenance() -> CaptureProvenance {
    CaptureProvenance {
        bundle_sha256: "bundle".to_owned(),
        captures: Vec::new(),
    }
}

fn render_fixture(
    slow: &SlowReport,
    isolated: &[IsolatedRun],
    summaries: &BTreeMap<(String, String), ProfileSummary>,
    pilot: Option<(usize, usize, &str)>,
) -> String {
    render_report(&ReportView {
        slow,
        isolated,
        summaries,
        pilot,
        lane: LANE,
        commit: COMMIT,
        provenance: &empty_provenance(),
    })
}

#[test]
fn cached_slow_report_requires_raw_matrix_before_rendering() {
    let temp = tempfile::tempdir().expect("report fixture");
    let paths = RunPaths::new(temp.path(), "run");
    fs::create_dir(&paths.run_dir).expect("run directory");
    fs::write(
        paths.slow_json(),
        r#"{"run_id":"run","threshold_ms":1000,"primary_lane":"flash-on-http","tests":[]}"#,
    )
    .expect("cached slow report");

    let error = run(
        &ProjectConfig::default(),
        temp.path(),
        "run",
        "flash-on-http",
    )
    .expect_err("cached statistics cannot replace raw matrix evidence");

    assert!(format!("{error:#}").contains("matrix.json"));
    assert!(!paths.report_md(LANE).exists());
}

#[test]
fn renders_cards_and_ranking() {
    let mut lanes = BTreeMap::new();
    lanes.insert(
        "flash-on-http".to_owned(),
        LaneStat {
            median_ms: 2500.0,
            min_ms: 2000.0,
            max_ms: 3000.0,
            repeats: 3,
            failed: 0,
            clocks: BTreeMap::new(),
        },
    );
    let slow = SlowReport {
        run_id: "run-1".to_owned(),
        threshold_ms: 1000.0,
        primary_lane: "flash-on-http".to_owned(),
        tests: vec![SlowTest {
            suite: "s".to_owned(),
            name: "slow_t".to_owned(),
            lanes,
            rank_score: 2500.0,
        }],
    };
    let isolated = vec![IsolatedRun {
        suite: "s".to_owned(),
        name: "slow_t".to_owned(),
        secs: 2.1,
        exit_code: Some(0),
        timed_out: false,
        profile_path: relative_capture_path("s", "slow_t"),
        profile_sha256: Some("abc123".to_owned()),
        execution: "ok slow_t\n".to_owned(),
    }];
    let mut summaries = BTreeMap::new();
    summaries.insert(
        ("s".to_owned(), "slow_t".to_owned()),
        ProfileSummary {
            on_cpu_ms: 100.0,
            off_cpu_ms: 2000.0,
            waits: vec![WaitBucket {
                class: "condvar".to_owned(),
                attributed: "demo_x::y".to_owned(),
                ms: 1800.0,
            }],
            cpu: vec![],
        },
    );
    let out = render_fixture(&slow, &isolated, &summaries, None);

    assert!(out.contains("Status: VALID"));
    assert!(out.contains("Lane: flash-on-http"));
    assert!(out.contains("digest=abc123"));
    assert!(out.contains("slow_t"));
    assert!(out.contains("condvar"));
    assert!(out.contains("demo_x::y"));
    assert!(out.contains("## Ranked candidates"));
    assert!(!out.contains("Pilot profile selection"));
}

#[test]
fn pilot_report_does_not_qualify_full_coverage() {
    let mut lanes = BTreeMap::new();
    lanes.insert(
        "flash-on-http".to_owned(),
        LaneStat {
            median_ms: 2500.0,
            min_ms: 2000.0,
            max_ms: 3000.0,
            repeats: 3,
            failed: 0,
            clocks: BTreeMap::new(),
        },
    );
    let slow = SlowReport {
        run_id: "run-1".to_owned(),
        threshold_ms: 1000.0,
        primary_lane: "flash-on-http".to_owned(),
        tests: vec![SlowTest {
            suite: "s".to_owned(),
            name: "slow_t".to_owned(),
            lanes,
            rank_score: 2500.0,
        }],
    };
    let isolated = vec![IsolatedRun {
        suite: "s".to_owned(),
        name: "slow_t".to_owned(),
        secs: 2.1,
        exit_code: Some(0),
        timed_out: false,
        profile_path: relative_capture_path("s", "slow_t"),
        profile_sha256: None,
        execution: "ok slow_t\n".to_owned(),
    }];
    let out = render_fixture(
        &slow,
        &isolated,
        &BTreeMap::new(),
        Some((1, 2, "flash-on-http")),
    );

    assert!(out.contains(
        "Pilot profile selection: 1 of 2 slow tests in flash-on-http. This report does not qualify full coverage."
    ));
    assert!(out.contains("## Ranked candidates"));
    assert!(out.contains(&ownership_marker("run-1", LANE)));
}

fn lane_stat(max_ms: f64) -> LaneStat {
    LaneStat {
        median_ms: max_ms,
        min_ms: max_ms,
        max_ms,
        repeats: 3,
        failed: 0,
        clocks: BTreeMap::new(),
    }
}

fn slow_test(name: &str, max_ms: f64) -> SlowTest {
    let mut lanes = BTreeMap::new();
    lanes.insert(LANE.to_owned(), lane_stat(max_ms));
    SlowTest {
        suite: "s".to_owned(),
        name: name.to_owned(),
        lanes,
        rank_score: max_ms,
    }
}

fn two_slow_report() -> SlowReport {
    SlowReport {
        run_id: "run".to_owned(),
        threshold_ms: 1000.0,
        primary_lane: LANE.to_owned(),
        tests: vec![slow_test("slow_a", 3000.0), slow_test("slow_b", 2000.0)],
    }
}

fn one_slow_report() -> SlowReport {
    SlowReport {
        run_id: "run".to_owned(),
        threshold_ms: 1000.0,
        primary_lane: LANE.to_owned(),
        tests: vec![slow_test("slow_a", 3000.0)],
    }
}

fn capture_digest(path: &Path) -> String {
    let json = fs::read_to_string(path).expect("capture utf8");
    hex::encode(Sha256::digest(json.as_bytes()))
}

fn write_profile(dir: &Path, name: &str, profile: &serde_json::Value) -> IsolatedRun {
    let profile_path = capture_path(dir, "s", name);
    fs::create_dir_all(profile_path.parent().expect("suite directory")).expect("suite directory");
    fs::write(&profile_path, profile.to_string()).expect("sampled profile");
    IsolatedRun {
        suite: "s".to_owned(),
        name: name.to_owned(),
        secs: 2.1,
        exit_code: Some(0),
        timed_out: false,
        profile_sha256: Some(capture_digest(&profile_path)),
        execution: format!("ok {name}\n"),
        profile_path: relative_capture_path("s", name),
    }
}

fn write_capture(dir: &Path, name: &str) -> IsolatedRun {
    write_profile(dir, name, &sampled_profile(0))
}

fn write_selection(dir: &Path, limit: Option<NonZeroUsize>, selected: Vec<(String, String)>) {
    fs::write(
        dir.join("selection.json"),
        serde_json::to_vec(&ProfileSelection {
            threshold_ms: 1000.0,
            run_id: "run".to_owned(),
            commit: COMMIT.to_owned(),
            lane: LANE.to_owned(),
            limit,
            selected,
        })
        .expect("selection"),
    )
    .expect("write selection");
}

fn write_isolated(dir: &Path, runs: &[IsolatedRun]) {
    fs::write(
        dir.join("isolated.json"),
        serde_json::to_vec(runs).expect("isolated"),
    )
    .expect("write isolated");
}

fn identity(name: &str) -> (String, String) {
    ("s".to_owned(), name.to_owned())
}

fn qualify(paths: &RunPaths, slow: &SlowReport) -> Result<QualifiedProfiles> {
    load_qualified_profiles(paths, slow, LANE, COMMIT, "worker")
}

fn profiles_fixture() -> (tempfile::TempDir, RunPaths, std::path::PathBuf) {
    let temp = tempfile::tempdir().expect("report fixture");
    let paths = RunPaths::new(temp.path(), "run");
    let profiles = paths.profile_evidence_dir(LANE);
    fs::create_dir_all(&profiles).expect("profiles");
    (temp, paths, profiles)
}

#[test]
fn report_qualification_rejects_empty_and_subset_without_pilot_provenance() {
    let (_temp, paths, profiles) = profiles_fixture();
    let slow = two_slow_report();
    write_isolated(&profiles, &[]);
    write_selection(
        &profiles,
        None,
        vec![identity("slow_a"), identity("slow_b")],
    );
    assert!(qualify(&paths, &slow).is_err());

    let first = write_capture(&profiles, "slow_a");
    write_isolated(&profiles, &[first]);
    assert!(qualify(&paths, &slow).is_err());
}

#[test]
fn report_qualification_accepts_full_and_explicit_pilot_selection() {
    let (_temp, paths, profiles) = profiles_fixture();
    let slow = two_slow_report();
    let first = write_capture(&profiles, "slow_a");
    let second = write_capture(&profiles, "slow_b");
    write_isolated(&profiles, &[first, second]);
    write_selection(
        &profiles,
        None,
        vec![identity("slow_a"), identity("slow_b")],
    );
    let qualified = qualify(&paths, &slow).expect("full coverage");
    assert_eq!(qualified.isolated.len(), 2);
    assert_eq!(qualified.summaries.len(), 2);
    assert!(!qualified.pilot);
    assert!(!qualified.provenance.bundle_sha256.is_empty());
    assert_eq!(qualified.provenance.captures.len(), 2);

    let first = write_capture(&profiles, "slow_a");
    write_isolated(&profiles, &[first]);
    write_selection(&profiles, NonZeroUsize::new(1), vec![identity("slow_a")]);
    let qualified = qualify(&paths, &slow).expect("pilot coverage");
    assert_eq!(qualified.isolated.len(), 1);
    assert_eq!(qualified.summaries.len(), 1);
    assert!(qualified.pilot);
}

#[test]
fn saved_selection_context_must_match_run_and_commit() {
    let (_temp, paths, profiles) = profiles_fixture();
    let slow = two_slow_report();
    let first = write_capture(&profiles, "slow_a");
    let second = write_capture(&profiles, "slow_b");
    write_isolated(&profiles, &[first, second]);
    fs::write(
        profiles.join("selection.json"),
        serde_json::to_vec(&ProfileSelection {
            threshold_ms: 1000.0,
            run_id: "other-run".to_owned(),
            commit: COMMIT.to_owned(),
            lane: LANE.to_owned(),
            limit: None,
            selected: vec![identity("slow_a"), identity("slow_b")],
        })
        .expect("mismatched run"),
    )
    .expect("write mismatched run");
    assert!(qualify(&paths, &slow).is_err());

    fs::write(
        profiles.join("selection.json"),
        serde_json::to_vec(&ProfileSelection {
            threshold_ms: 1000.0,
            run_id: "run".to_owned(),
            commit: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".to_owned(),
            lane: LANE.to_owned(),
            limit: None,
            selected: vec![identity("slow_a"), identity("slow_b")],
        })
        .expect("mismatched commit"),
    )
    .expect("write mismatched commit");
    assert!(qualify(&paths, &slow).is_err());
}

fn write_full_pair(profiles: &Path) -> (std::path::PathBuf, std::path::PathBuf) {
    let first = write_capture(profiles, "slow_a");
    let second = write_profile(profiles, "slow_b", &sampled_profile(900));
    let paths = (
        profiles.join(&first.profile_path),
        profiles.join(&second.profile_path),
    );
    write_isolated(profiles, &[first, second]);
    write_selection(profiles, None, vec![identity("slow_a"), identity("slow_b")]);
    paths
}

#[test]
fn swapped_capture_bytes_reject_saved_qualification() {
    let (_temp, paths, profiles) = profiles_fixture();
    let slow = two_slow_report();
    let (first, second) = write_full_pair(&profiles);
    qualify(&paths, &slow).expect("distinct saved captures");
    let first_bytes = fs::read(&first).expect("first capture");
    let second_bytes = fs::read(&second).expect("second capture");
    assert_ne!(first_bytes, second_bytes);
    fs::write(&first, second_bytes).expect("swap first");
    fs::write(&second, first_bytes).expect("swap second");
    assert!(qualify(&paths, &slow).is_err());
}

#[test]
fn copied_or_changed_capture_after_digest_rejects() {
    let (_temp, paths, profiles) = profiles_fixture();
    let (first, second) = write_full_pair(&profiles);
    fs::copy(&first, &second).expect("copy after collection");
    assert!(qualify(&paths, &two_slow_report()).is_err());
    let slow = one_slow_report();
    let first = write_capture(&profiles, "slow_a");
    write_isolated(&profiles, std::slice::from_ref(&first));
    write_selection(&profiles, None, vec![identity("slow_a")]);
    qualify(&paths, &slow).expect("saved digest");
    fs::write(
        profiles.join(&first.profile_path),
        sampled_profile(900).to_string(),
    )
    .expect("changed capture");
    assert!(qualify(&paths, &slow).is_err());
}

#[test]
fn independent_files_with_identical_bytes_accept() {
    let (_temp, paths, profiles) = profiles_fixture();
    let slow = two_slow_report();
    let profile = sampled_profile(0);
    let first = write_profile(&profiles, "slow_a", &profile);
    let second = write_profile(&profiles, "slow_b", &profile);
    assert_eq!(first.profile_sha256, second.profile_sha256);
    write_isolated(&profiles, &[first, second]);
    write_selection(
        &profiles,
        None,
        vec![identity("slow_a"), identity("slow_b")],
    );
    let qualified = qualify(&paths, &slow).expect("independent identical captures");
    assert_eq!(qualified.summaries.len(), 2);
}

#[test]
fn same_path_and_hard_link_reject_even_when_digest_matches() {
    let (_temp, paths, profiles) = profiles_fixture();
    let slow = two_slow_report();
    let first = write_capture(&profiles, "slow_a");
    let first_path = first.profile_path.clone();
    let first_digest = first.profile_sha256.clone();
    let mut second = write_capture(&profiles, "slow_b");
    second.profile_path = first_path;
    second.profile_sha256 = first_digest.clone();
    write_isolated(&profiles, &[first, second]);
    write_selection(
        &profiles,
        None,
        vec![identity("slow_a"), identity("slow_b")],
    );
    assert!(qualify(&paths, &slow).is_err());

    let first = write_capture(&profiles, "slow_a");
    let first_path = profiles.join(&first.profile_path);
    let first_digest = first.profile_sha256.clone();
    let second_path = capture_path(&profiles, "s", "slow_b");
    fs::remove_file(&second_path).ok();
    fs::hard_link(&first_path, &second_path).expect("alias capture");
    let second = IsolatedRun {
        suite: "s".to_owned(),
        name: "slow_b".to_owned(),
        secs: 2.1,
        exit_code: Some(0),
        timed_out: false,
        profile_sha256: first_digest,
        execution: "ok slow_b\n".to_owned(),
        profile_path: relative_capture_path("s", "slow_b"),
    };
    write_isolated(&profiles, &[first, second]);
    assert!(qualify(&paths, &slow).is_err());
}

#[test]
fn sanitized_identity_path_collisions_reject_saved_qualification() {
    let (_temp, paths, profiles) = profiles_fixture();
    let slow = SlowReport {
        run_id: "run".to_owned(),
        threshold_ms: 1000.0,
        primary_lane: LANE.to_owned(),
        tests: vec![slow_test("one::two", 3000.0), slow_test("one__two", 2000.0)],
    };
    let first = write_capture(&profiles, "one::two");
    let second = IsolatedRun {
        suite: "s".to_owned(),
        name: "one__two".to_owned(),
        secs: 2.1,
        exit_code: Some(0),
        timed_out: false,
        profile_sha256: first.profile_sha256.clone(),
        execution: "ok one__two\n".to_owned(),
        profile_path: relative_capture_path("s", "one__two"),
    };
    write_isolated(&profiles, &[first, second]);
    write_selection(
        &profiles,
        None,
        vec![identity("one::two"), identity("one__two")],
    );
    assert!(qualify(&paths, &slow).is_err());
}

#[test]
fn zero_execution_with_success_exit_rejects() {
    let (_temp, paths, profiles) = profiles_fixture();
    let slow = one_slow_report();
    let mut first = write_capture(&profiles, "slow_a");
    first.execution = String::new();
    write_isolated(&profiles, &[first]);
    write_selection(&profiles, None, vec![identity("slow_a")]);
    assert!(qualify(&paths, &slow).is_err());
}

fn samples_profile(
    stack: serde_json::Value,
    cpu: serde_json::Value,
    length: Option<usize>,
) -> serde_json::Value {
    crate::contract_fixtures::gecko_samples(stack, Some(cpu), length)
}

#[test]
fn malformed_gecko_sample_geometry_rejects_saved_qualification() {
    let slow = one_slow_report();
    for profile in [
        samples_profile(serde_json::json!([0]), serde_json::json!([900, 0]), Some(2)),
        samples_profile(serde_json::json!([0]), serde_json::json!([900, 0]), None),
        samples_profile(serde_json::json!([0, 0]), serde_json::json!([900]), None),
    ] {
        let (_temp, paths, profiles) = profiles_fixture();
        let run = write_profile(&profiles, "slow_a", &profile);
        write_isolated(&profiles, &[run]);
        write_selection(&profiles, None, vec![identity("slow_a")]);
        assert!(qualify(&paths, &slow).is_err());
    }
}

#[test]
fn coherent_zero_and_nonzero_cpu_and_absent_cpu_keep_existing_contracts() {
    let slow = one_slow_report();
    let (_temp, paths, profiles) = profiles_fixture();
    let off = write_profile(&profiles, "slow_a", &sampled_profile(0));
    write_isolated(&profiles, &[off]);
    write_selection(&profiles, None, vec![identity("slow_a")]);
    let qualified = qualify(&paths, &slow).expect("coherent zero CPU");
    let summary = qualified
        .summaries
        .get(&identity("slow_a"))
        .expect("zero summary");
    assert!((summary.off_cpu_ms - 1.0).abs() < 1e-9);
    assert!((summary.on_cpu_ms - 0.0).abs() < 1e-9);

    let on = write_profile(&profiles, "slow_a", &sampled_profile(900));
    write_isolated(&profiles, &[on]);
    let qualified = qualify(&paths, &slow).expect("coherent nonzero CPU");
    let summary = qualified
        .summaries
        .get(&identity("slow_a"))
        .expect("nonzero summary");
    assert!((summary.on_cpu_ms - 1.0).abs() < 1e-9);
    assert!((summary.off_cpu_ms - 0.0).abs() < 1e-9);

    let mut absent = sampled_profile(0);
    absent["threads"][0]["samples"]
        .as_object_mut()
        .expect("samples")
        .remove("threadCPUDelta");
    let run = write_profile(&profiles, "slow_a", &absent);
    write_isolated(&profiles, &[run]);
    assert!(qualify(&paths, &slow).is_err());
}
