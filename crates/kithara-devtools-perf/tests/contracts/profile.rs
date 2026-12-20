use std::path::{Path, PathBuf};

use kithara_devtools_context::common::init_git_repo;

use super::*;

#[test]
fn final_source_failure_does_not_publish_profile_metadata() {
    for change_head in [false, true] {
        let source = tempfile::tempdir().expect("source fixture");
        fs::write(source.path().join("source"), "initial").expect("source file");
        let commit = init_git_repo(source.path(), &["source"]);
        let profiles = tempfile::tempdir().expect("profile fixture");
        let output = ProfileOutput::claim(profiles.path()).expect("output claim");
        let staging = output.begin().expect("private attempt");
        let capture = sampled_profile(staging.path(), "suite", "offender");
        let runs = vec![isolated("suite", "offender", capture.clone())];
        let selection = ProfileSelection {
            threshold_ms: 1000.0,
            limit: None,
            commit,
            lane: "flash-on-http".to_owned(),
            run_id: "run".to_owned(),
            selected: vec![identity("suite", "offender")],
        };
        validate_profiles(&runs, &selection.selected, staging.path(), 0, "")
            .expect("complete capture before final source check");
        ensure_source(source.path(), &selection.commit).expect("initial source pin");
        if change_head {
            let status = Command::new("git")
                .args([
                    "-c",
                    "commit.gpgsign=false",
                    "commit",
                    "--allow-empty",
                    "--no-verify",
                    "-qm",
                    "changed",
                ])
                .current_dir(source.path())
                .status()
                .expect("advance fixture source");
            assert!(status.success());
        } else {
            fs::write(source.path().join("source"), "changed").expect("dirty source");
        }
        let source_error = ensure_source(source.path(), &selection.commit)
            .expect_err("source changed during capture");
        let error = output
            .publish(staging, runs, &selection, source.path())
            .expect_err("final source check must block qualification");
        assert_eq!(error.to_string(), source_error.to_string());
        assert!(!evidence_dir(profiles.path()).exists());
        assert!(!capture.exists());
    }
}

#[test]
fn empty_recollection_preserves_qualified_profile_evidence() {
    let source = tempfile::tempdir().expect("source fixture");
    fs::write(source.path().join("source"), "initial").expect("source file");
    let commit = init_git_repo(source.path(), &["source"]);
    let profiles = tempfile::tempdir().expect("profile fixture");
    let output = ProfileOutput::claim(profiles.path()).expect("output claim");
    let staging = output.begin().expect("private attempt");
    let capture = sampled_profile(staging.path(), "suite", "offender");
    let runs = vec![isolated("suite", "offender", capture)];
    let selection = ProfileSelection {
        limit: None,
        commit,
        lane: "flash-on-http".to_owned(),
        run_id: "run".to_owned(),
        selected: vec![identity("suite", "offender")],
        threshold_ms: 1000.0,
    };
    output
        .publish(staging, runs, &selection, source.path())
        .expect("qualified original evidence");
    let committed = evidence_dir(profiles.path());
    let paths = [
        committed.join("isolated.json"),
        committed.join("selection.json"),
        capture_path(&committed, "suite", "offender"),
    ];
    let original: Vec<_> = paths
        .iter()
        .map(|path| fs::read(path).expect("original evidence"))
        .collect();
    validate_profiles(&[], &[], &committed, 0, "").expect("empty clean-lane evidence");
    let error = output
        .begin()
        .expect_err("empty recollection cannot replace qualified evidence");
    assert_eq!(
        error.to_string(),
        format!("profile evidence already exists: {}", committed.display())
    );
    for (path, bytes) in paths.iter().zip(original) {
        assert_eq!(fs::read(path).expect("preserved evidence"), bytes);
    }
}

#[test]
fn empty_capture_cannot_complete_collection() {
    let temp = tempfile::tempdir().expect("profile fixture");
    let output = sampled_profile(temp.path(), "suite", "offender");
    fs::write(&output, r#"{"meta":{"interval":1.0},"threads":[]}"#).expect("empty sampler output");
    let run = isolated("suite", "offender", output);
    assert!(
        validate_profiles(&[run], &[identity("suite", "offender")], temp.path(), 0, "").is_err()
    );
}

#[test]
fn unsuccessful_profile_cannot_complete_collection() {
    let temp = tempfile::tempdir().expect("profile fixture");
    let output = sampled_profile(temp.path(), "suite", "offender");
    let mut run = isolated("suite", "offender", output.clone());
    let expected = [identity("suite", "offender")];
    validate_profiles(std::slice::from_ref(&run), &expected, temp.path(), 0, "")
        .expect("complete profile");
    run.exit_code = Some(1);
    assert!(validate_profiles(std::slice::from_ref(&run), &expected, temp.path(), 0, "").is_err());
    run.exit_code = Some(0);
    run.timed_out = true;
    assert!(validate_profiles(std::slice::from_ref(&run), &expected, temp.path(), 0, "").is_err());
    run.timed_out = false;
    fs::remove_file(output).expect("remove capture");
    assert!(validate_profiles(&[run], &expected, temp.path(), 0, "").is_err());
}

pub(super) fn identity(suite: &str, name: &str) -> (String, String) {
    (suite.to_owned(), name.to_owned())
}

pub(super) fn isolated(suite: &str, name: &str, profile_path: PathBuf) -> IsolatedRun {
    IsolatedRun {
        profile_sha256: Some(hex::encode(Sha256::digest(
            fs::read(&profile_path).expect("capture bytes"),
        ))),
        execution: format!("ok {name}\n"),
        exit_code: Some(0),
        profile_path: relative_capture_path(suite, name),
        name: name.to_owned(),
        suite: suite.to_owned(),
        timed_out: false,
        secs: 1.5,
    }
}

pub(super) fn sampled_profile(profiles: &Path, suite: &str, name: &str) -> PathBuf {
    let output = capture_path(profiles, suite, name);
    fs::create_dir_all(output.parent().expect("suite directory")).expect("create suite directory");
    let mut profile = crate::contract_fixtures::gecko_profile(0);
    profile["threads"][0]["name"] = serde_json::json!(name);
    fs::write(&output, profile.to_string()).expect("sampled profile");
    output
}

fn lane_stat(max_ms: f64) -> slow::LaneStat {
    slow::LaneStat {
        median_ms: max_ms,
        min_ms: max_ms,
        max_ms,
        repeats: 3,
        failed: 0,
        clocks: BTreeMap::new(),
    }
}

fn slow_test(suite: &str, name: &str, lane: &str, max_ms: f64) -> slow::SlowTest {
    let mut lanes = BTreeMap::new();
    lanes.insert(lane.to_owned(), lane_stat(max_ms));
    slow::SlowTest {
        suite: suite.to_owned(),
        name: name.to_owned(),
        lanes,
        rank_score: max_ms,
    }
}

fn two_lane_slow_report() -> slow::SlowReport {
    slow::SlowReport {
        run_id: "run".to_owned(),
        threshold_ms: 1000.0,
        primary_lane: "flash-on-http".to_owned(),
        tests: vec![
            slow_test("s", "slow_a", "flash-on-http", 3000.0),
            slow_test("s", "slow_b", "flash-on-http", 2000.0),
            slow_test("s", "other_lane", "flash-off-http", 4000.0),
        ],
    }
}

#[test]
fn empty_isolated_runs_cannot_complete_collection() {
    let temp = tempfile::tempdir().expect("profile fixture");
    let expected = [identity("s", "slow_a")];
    assert!(validate_profiles(&[], &expected, temp.path(), 0, "").is_err());
    validate_profiles(&[], &[], temp.path(), 0, "").expect("no slow tests need no captures");
}

#[test]
fn subset_duplicate_and_unexpected_captures_cannot_complete_collection() {
    let temp = tempfile::tempdir().expect("profile fixture");
    let first = sampled_profile(temp.path(), "s", "slow_a");
    let second = sampled_profile(temp.path(), "s", "slow_b");
    let expected = [identity("s", "slow_a"), identity("s", "slow_b")];
    let subset = [isolated("s", "slow_a", first.clone())];
    assert!(validate_profiles(&subset, &expected, temp.path(), 0, "").is_err());

    let duplicate = [
        isolated("s", "slow_a", first.clone()),
        isolated("s", "slow_a", second.clone()),
    ];
    assert!(validate_profiles(&duplicate, &[identity("s", "slow_a")], temp.path(), 0, "").is_err());

    let unexpected = [
        isolated("s", "slow_a", first.clone()),
        isolated("s", "other", second.clone()),
    ];
    assert!(
        validate_profiles(&unexpected, &[identity("s", "slow_a")], temp.path(), 0, "").is_err()
    );
}

#[test]
fn distinct_identities_cannot_reuse_one_capture() {
    let temp = tempfile::tempdir().expect("profile fixture");
    let capture = sampled_profile(temp.path(), "s", "slow_a");
    let expected = [identity("s", "slow_a"), identity("s", "slow_b")];
    let mut reused = [
        isolated("s", "slow_a", capture.clone()),
        isolated("s", "slow_b", capture.clone()),
    ];
    reused[1].profile_path = reused[0].profile_path.clone();
    assert!(validate_profiles(&reused, &expected, temp.path(), 0, "").is_err());
}

#[test]
fn capture_paths_and_contents_must_belong_to_distinct_identities() {
    let temp = tempfile::tempdir().expect("profile fixture");
    let first = sampled_profile(temp.path(), "s", "slow_a");
    let second = sampled_profile(temp.path(), "s", "slow_b");
    let expected = [identity("s", "slow_a"), identity("s", "slow_b")];
    let mut swapped = [
        isolated("s", "slow_a", second.clone()),
        isolated("s", "slow_b", first.clone()),
    ];
    swapped[0].profile_path = relative_capture_path("s", "slow_b");
    swapped[1].profile_path = relative_capture_path("s", "slow_a");
    assert!(validate_profiles(&swapped, &expected, temp.path(), 0, "").is_err());

    let mut runs = [
        isolated("s", "slow_a", first.clone()),
        isolated("s", "slow_b", second.clone()),
    ];
    validate_profiles(&runs, &expected, temp.path(), 0, "").expect("distinct captures");
    fs::copy(&first, &second).expect("copy capture");
    assert!(validate_profiles(&runs, &expected, temp.path(), 0, "").is_err());
    runs[1].profile_sha256 = runs[0].profile_sha256.clone();
    validate_profiles(&runs, &expected, temp.path(), 0, "")
        .expect("identical independent captures");
    fs::remove_file(&second).expect("remove copied capture");
    fs::hard_link(&first, &second).expect("alias capture");
    assert!(validate_profiles(&runs, &expected, temp.path(), 0, "").is_err());
}

#[test]
fn full_and_pilot_selections_match_lane_slow_identities() {
    let slow = two_lane_slow_report();
    let full = lane_slow_identities(&slow, "flash-on-http");
    assert_eq!(full, [identity("s", "slow_a"), identity("s", "slow_b")]);
    assert_eq!(
        expected_profile_identities(
            &slow,
            "flash-on-http",
            &ProfileSelection {
                threshold_ms: 1000.0,
                run_id: "run".to_owned(),
                commit: "source".to_owned(),
                lane: "flash-on-http".to_owned(),
                limit: None,
                selected: full.clone(),
            },
            "source"
        )
        .expect("full selection"),
        full
    );

    let temp = tempfile::tempdir().expect("profile fixture");
    let first = sampled_profile(temp.path(), "s", "slow_a");
    let second = sampled_profile(temp.path(), "s", "slow_b");
    let complete = [
        isolated("s", "slow_a", first.clone()),
        isolated("s", "slow_b", second.clone()),
    ];
    validate_profiles(&complete, &full, temp.path(), 0, "").expect("full capture");

    let recorded = ProfileSelection {
        threshold_ms: 1000.0,
        run_id: "run".to_owned(),
        commit: "source".to_owned(),
        lane: "flash-on-http".to_owned(),
        limit: NonZeroUsize::new(1),
        selected: vec![identity("s", "slow_a")],
    };
    let pilot =
        expected_profile_identities(&slow, "flash-on-http", &recorded, "source").expect("pilot");
    assert_eq!(pilot, [identity("s", "slow_a")]);
    validate_profiles(&complete[..1], &pilot, temp.path(), 0, "").expect("pilot capture");
    assert!(validate_profiles(&complete[..1], &full, temp.path(), 0, "").is_err());
}

#[test]
fn recorded_selection_must_match_lane_limit_and_slow_prefix() {
    let slow = two_lane_slow_report();
    let wrong_lane = ProfileSelection {
        threshold_ms: 1000.0,
        run_id: "run".to_owned(),
        commit: "source".to_owned(),
        lane: "flash-off-http".to_owned(),
        limit: None,
        selected: vec![identity("s", "slow_a"), identity("s", "slow_b")],
    };
    assert!(expected_profile_identities(&slow, "flash-on-http", &wrong_lane, "source").is_err());

    let forged = ProfileSelection {
        threshold_ms: 1000.0,
        run_id: "run".to_owned(),
        commit: "source".to_owned(),
        lane: "flash-on-http".to_owned(),
        limit: NonZeroUsize::new(1),
        selected: vec![identity("s", "slow_b")],
    };
    assert!(expected_profile_identities(&slow, "flash-on-http", &forged, "source").is_err());
}

#[test]
fn sanitized_path_collisions_are_rejected_before_collection() {
    let temp = tempfile::tempdir().expect("profile fixture");
    for expected in [
        [identity("s", "one::two"), identity("s", "one__two")],
        [identity("s::one", "test"), identity("s__one", "test")],
    ] {
        assert!(validate_capture_paths(temp.path(), &expected).is_err());
    }
    assert_eq!(
        fs::read_dir(temp.path()).expect("output directory").count(),
        0
    );
}

#[test]
fn libtest_log_distinguishes_one_pass_from_zero_execution() {
    let binary = std::env::current_exe().expect("test binary");
    for (name, expected) in [
        (
            "gecko::tests::classifies_on_and_off_cpu",
            "ok gecko::tests::classifies_on_and_off_cpu\n",
        ),
        ("no_such_profile_test", ""),
    ] {
        let log = NamedTempFile::new().expect("execution log");
        let output = Command::new(&binary)
            .arg(name)
            .arg("--exact")
            .arg("--nocapture")
            .arg("--logfile")
            .arg(log.path())
            .output()
            .expect("run exact test");
        assert!(output.status.success());
        assert_eq!(
            fs::read_to_string(log.path()).expect("libtest log"),
            expected
        );
    }
}

#[test]
fn cached_slow_report_requires_raw_matrix_before_listing() {
    let temp = tempfile::tempdir().expect("profile fixture");
    let paths = RunPaths::new(temp.path(), "run");
    fs::create_dir(&paths.run_dir).expect("run directory");
    fs::write(
        paths.slow_json(),
        r#"{"run_id":"run","threshold_ms":1000,"primary_lane":"flash-on-http","tests":[]}"#,
    )
    .expect("cached slow report");
    let params = ProfileParams {
        limit: None,
        data_dir: temp.path().to_owned(),
        target_root: temp.path().join("targets"),
        lane: "flash-on-http".to_owned(),
        run_id: "run".to_owned(),
        timeout_secs: 1,
    };

    let error = run(&params, &ProjectConfig::default(), temp.path())
        .expect_err("cached statistics cannot authorize profile execution");

    assert!(format!("{error:#}").contains("matrix.json"));
    assert!(!params.target_root.exists());
    assert!(!paths.profiles_dir(&params.lane).exists());
}

#[test]
fn samply_command_shape() {
    let cmd = samply_command(
        "samply",
        Path::new("/out/p.profile.json"),
        Path::new("/bin/suite_light-abc"),
        "offline::gapless",
        Path::new("/out/execution.log"),
    );
    let args: Vec<String> = cmd
        .get_args()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();

    assert_eq!(cmd.get_program().to_string_lossy(), "samply");
    assert_eq!(
        args,
        [
            "record",
            "--unstable-presymbolicate",
            "--save-only",
            "--output",
            "/out/p.profile.json",
            "--",
            "/bin/suite_light-abc",
            "offline::gapless",
            "--exact",
            "--nocapture",
            "--logfile",
            "/out/execution.log"
        ]
    );
}

#[test]
fn samply_command_uses_the_configured_program() {
    let cmd = samply_command(
        "/opt/pinned/bin/samply",
        Path::new("/tmp/out.json"),
        Path::new("/tmp/suite"),
        "case",
        Path::new("/tmp/execution.log"),
    );

    assert_eq!(
        cmd.get_program(),
        std::ffi::OsStr::new("/opt/pinned/bin/samply")
    );
}

#[test]
fn symbolicates_function_names_from_samply_sidecar() {
    let mut profile = serde_json::json!({
        "libs": [
            {
                "debugName": "demo_bin",
                "codeId": "ABCDEF"
            },
            {
                "debugName": "libsystem_kernel.dylib",
                "codeId": "123456"
            }
        ],
        "threads": [{
            "resourceTable": {
                "lib": [0, 1]
            },
            "frameTable": {
                "address": [4660, 4660],
                "func": [0, 1]
            },
            "funcTable": {
                "name": [0, 0],
                "resource": [0, 1]
            },
            "stringArray": [
                "0x1234",
                "demo_bin",
                "libsystem_kernel.dylib"
            ]
        }]
    });
    let symbols: SymbolSidecar = serde_json::from_value(serde_json::json!({
        "string_table": [
            "UNKNOWN",
            "demo_mod::do_work",
            "__psynch_cvwait"
        ],
        "data": [
            {
                "debug_name": "demo_bin",
                "code_id": "abcdef",
                "symbol_table": [
                    { "symbol": 1 }
                ],
                "known_addresses": [[4660, 0]]
            },
            {
                "debug_name": "libsystem_kernel.dylib",
                "code_id": "123456",
                "symbol_table": [
                    { "symbol": 2 }
                ],
                "known_addresses": [[4660, 0]]
            }
        ]
    }))
    .expect("deserialize symbols");

    let replaced =
        symbolicate_profile_json_value(&mut profile, &symbols).expect("symbolicate profile");

    assert_eq!(replaced, 2);
    let thread = &profile["threads"][0];
    let strings = thread["stringArray"].as_array().expect("strings");
    let names = thread["funcTable"]["name"].as_array().expect("names");
    let first_name = usize::try_from(names[0].as_u64().expect("first name index")).expect("usize");
    let second_name =
        usize::try_from(names[1].as_u64().expect("second name index")).expect("usize");
    assert_eq!(strings[first_name], "demo_mod::do_work");
    assert_eq!(strings[second_name], "__psynch_cvwait");
    assert_eq!(strings[0], "0x1234");
}
