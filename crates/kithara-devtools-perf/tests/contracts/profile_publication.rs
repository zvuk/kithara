use std::{fs, thread};

use kithara_devtools_context::common::init_git_repo;
use tempfile::TempDir;

use super::{
    tests::{identity, isolated, sampled_profile},
    *,
};

fn fixture() -> (TempDir, TempDir, ProfileSelection) {
    let source = tempfile::tempdir().expect("source fixture");
    fs::write(source.path().join("source"), "initial").expect("source file");
    let commit = init_git_repo(source.path(), &["source"]);
    let profiles = tempfile::tempdir().expect("profile fixture");
    let selection = ProfileSelection {
        limit: None,
        commit,
        lane: "flash-on-http".to_owned(),
        run_id: "run".to_owned(),
        selected: Vec::new(),
        threshold_ms: 1000.0,
    };
    (source, profiles, selection)
}

#[test]
fn second_metadata_write_failure_cleans_owned_attempt_and_allows_retry() {
    for with_capture in [false, true] {
        let (source, profiles, mut selection) = fixture();
        let foreign = profiles.path().join("keep");
        fs::write(&foreign, "another artifact").expect("preserved artifact");
        let output = ProfileOutput::claim(profiles.path()).expect("output claim");
        let staging = output.begin().expect("private attempt");
        let attempt = staging.path().to_owned();
        let runs = if with_capture {
            selection.selected.push(identity("suite", "offender"));
            let capture = sampled_profile(staging.path(), "suite", "offender");
            vec![isolated("suite", "offender", capture)]
        } else {
            Vec::new()
        };
        fs::create_dir(staging.path().join("selection.json")).expect("second-write fault");
        let error = output
            .publish(staging, runs, &selection, source.path())
            .expect_err("second metadata write must fail");
        assert_eq!(error.to_string(), "create staged selection.json");
        assert!(!attempt.exists());
        assert!(!evidence_dir(profiles.path()).exists());
        assert_eq!(
            fs::read_to_string(&foreign).expect("preserved artifact"),
            "another artifact"
        );

        let staging = output.begin().expect("retry gets a fresh attempt");
        let runs = if with_capture {
            let capture = sampled_profile(staging.path(), "suite", "offender");
            vec![isolated("suite", "offender", capture)]
        } else {
            Vec::new()
        };
        output
            .publish(staging, runs, &selection, source.path())
            .expect("retry commits");
        let committed = evidence_dir(profiles.path());
        let runs: Vec<IsolatedRun> = serde_json::from_slice(
            &fs::read(committed.join("isolated.json")).expect("committed runs"),
        )
        .expect("run metadata");
        assert!(committed.join("selection.json").is_file());
        validate_profiles(&runs, &selection.selected, &committed, 0, "")
            .expect("committed paths and captures are complete");
        assert_eq!(
            fs::read_to_string(foreign).expect("preserved artifact"),
            "another artifact"
        );
    }
}

#[test]
fn occupied_commit_destination_preserves_foreign_evidence() {
    let (source, profiles, selection) = fixture();
    let output = ProfileOutput::claim(profiles.path()).expect("output claim");
    let staging = output.begin().expect("private attempt");
    let attempt = staging.path().to_owned();
    let committed = evidence_dir(profiles.path());
    fs::create_dir(&committed).expect("occupied commit destination");
    fs::write(committed.join("keep"), "another owner").expect("foreign evidence");
    assert!(
        output
            .publish(staging, Vec::new(), &selection, source.path())
            .is_err()
    );
    assert!(!attempt.exists());
    assert_eq!(
        fs::read_to_string(committed.join("keep")).expect("foreign evidence"),
        "another owner"
    );
    assert!(!committed.join("isolated.json").exists());
    assert!(!committed.join("selection.json").exists());
}

#[test]
fn concurrent_collectors_publish_exactly_one_complete_bundle() {
    let (source, profiles, selection) = fixture();
    let results = thread::scope(|scope| {
        let mut jobs = Vec::new();
        for _ in 0..2 {
            let source = source.path();
            let profiles = profiles.path();
            let selection = &selection;
            jobs.push(scope.spawn(move || -> Result<()> {
                let output = ProfileOutput::claim(profiles)?;
                let staging = output.begin()?;
                output.publish(staging, Vec::new(), selection, source)
            }));
        }
        jobs.into_iter()
            .map(|job| job.join().expect("collector thread"))
            .collect::<Vec<_>>()
    });
    assert_eq!(results.iter().filter(|result| result.is_ok()).count(), 1);
    assert_eq!(results.iter().filter(|result| result.is_err()).count(), 1);
    let committed = evidence_dir(profiles.path());
    let recorded: ProfileSelection = serde_json::from_slice(
        &fs::read(committed.join("selection.json")).expect("selection bytes"),
    )
    .expect("complete selection");
    assert_eq!(recorded.commit, selection.commit);
    assert_eq!(
        fs::read_to_string(committed.join("isolated.json")).expect("complete runs"),
        "[]"
    );
}

#[test]
fn abandoned_private_attempt_does_not_block_retry_or_get_deleted() {
    let (source, profiles, selection) = fixture();
    let output = ProfileOutput::claim(profiles.path()).expect("output claim");
    let abandoned = output.begin().expect("private attempt").keep();
    fs::write(abandoned.join("keep"), "unfinished prior attempt").expect("prior attempt");
    let staging = output.begin().expect("fresh retry");
    output
        .publish(staging, Vec::new(), &selection, source.path())
        .expect("retry commits");
    assert_eq!(
        fs::read_to_string(abandoned.join("keep")).expect("prior attempt preserved"),
        "unfinished prior attempt"
    );
    assert!(
        evidence_dir(profiles.path())
            .join("selection.json")
            .is_file()
    );
}

#[test]
fn many_captures_release_descriptors_and_still_reject_file_aliases() {
    let profiles = tempfile::tempdir().expect("profile fixture");
    let mut runs = Vec::new();
    let mut expected = Vec::new();
    for index in 0..128 {
        let name = format!("offender_{index}");
        let capture = sampled_profile(profiles.path(), "suite", &name);
        runs.push(isolated("suite", &name, capture));
        expected.push(identity("suite", &name));
    }
    let summaries = validate_profiles(&runs, &expected, profiles.path(), 0, "worker")
        .expect("independent profiles fit a bounded descriptor budget");
    assert_eq!(summaries.len(), 128);
    let alias = capture_path(profiles.path(), "suite", "alias");
    fs::hard_link(capture_path(profiles.path(), "suite", "offender_0"), &alias)
        .expect("alias capture");
    runs.push(isolated("suite", "alias", alias));
    expected.push(identity("suite", "alias"));
    let error = validate_profiles(&runs, &expected, profiles.path(), 0, "worker")
        .expect_err("bounded descriptor use must preserve alias checks");
    assert_eq!(error.to_string(), "profile file reused for suite alias");
}
