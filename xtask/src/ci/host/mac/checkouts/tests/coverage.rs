use std::{
    fs,
    time::{Duration, Instant, SystemTime},
};

use super::{
    api::{credential_owner_ok, encode_project},
    layout::numeric_id,
    state::{BridgeBody, DownstreamBody, JobBody, PipelineBody, ScopeBody, parse_time, qualify},
};
use crate::{ci::config::checkout_project_segments as project_segments, consts};

const SHA: &str = "df67f9bd2daa913f3ec44074238df9934ff2f5d5";
const OLD: &str = "2020-01-01T00:00:00.264Z";
const PROJECT: u64 = 2747;
const PIPELINE: u64 = 2379059;
const PRODUCER_ID: u64 = 11_509_416;

fn aged(after: Duration) -> SystemTime {
    parse_time(OLD).expect("old stamp") + after
}

fn scope(status: &str) -> ScopeBody {
    ScopeBody {
        id: PIPELINE,
        project_id: PROJECT,
        sha: SHA.to_owned(),
        status: Some(status.to_owned()),
    }
}

fn pipeline(status: &str, updated: Option<&str>, finished: Option<&str>) -> PipelineBody {
    PipelineBody {
        id: PIPELINE,
        project_id: PROJECT,
        sha: SHA.to_owned(),
        status: status.to_owned(),
        created_at: Some(OLD.to_owned()),
        updated_at: updated.map(str::to_owned),
        started_at: None,
        finished_at: finished.map(str::to_owned),
    }
}

fn job(
    id: u64,
    name: &str,
    status: &str,
    allow_failure: bool,
    finished: Option<&str>,
    pipeline_status: &str,
) -> JobBody {
    JobBody {
        id,
        name: name.to_owned(),
        status: status.to_owned(),
        allow_failure,
        created_at: Some(OLD.to_owned()),
        started_at: finished.map(str::to_owned),
        finished_at: finished.map(str::to_owned),
        pipeline: scope(pipeline_status),
    }
}

fn sample_jobs() -> Vec<JobBody> {
    vec![
        job(
            PRODUCER_ID,
            consts::IOS_TEST_PRODUCER_JOB,
            "failed",
            false,
            Some(OLD),
            "failed",
        ),
        job(
            11_509_417,
            consts::IOS_TEST_CONSUMER_JOB,
            "skipped",
            false,
            None,
            "failed",
        ),
        job(
            11_509_432,
            "release:framework-snapshot",
            "manual",
            true,
            None,
            "failed",
        ),
        job(11_509_431, "live:network", "manual", true, None, "failed"),
    ]
}

fn judge(
    pipeline: PipelineBody,
    jobs: Vec<JobBody>,
    bridges: Vec<BridgeBody>,
    now: SystemTime,
) -> Result<super::Qualified, &'static str> {
    qualify(
        PROJECT,
        PIPELINE,
        pipeline,
        jobs,
        bridges,
        now,
        consts::IOS_BUILD_RETENTION,
    )
}

#[test]
fn credential_ownership_rejects_root_and_the_sync_user() {
    assert!(credential_owner_ok(503, 503, 504));
    assert!(!credential_owner_ok(0, 0, 504));
    assert!(!credential_owner_ok(0, 503, 504));
    assert!(!credential_owner_ok(504, 503, 504));
    assert!(!credential_owner_ok(504, 504, 504));
    assert!(!credential_owner_ok(505, 503, 504));
}

#[test]
fn project_paths_are_normal_segments() {
    assert_eq!(
        project_segments("group/project").as_deref(),
        Some(["group", "project"].as_slice())
    );
    assert_eq!(encode_project("group/project"), "group%2Fproject");
    for path in [
        "group",
        "/group/project",
        "group/../project",
        "group//project",
        "a/../b",
        ".",
        "group/./project",
    ] {
        assert!(project_segments(path).is_none(), "{path}");
    }
    assert_eq!(numeric_id("2379059"), Some(2_379_059));
    assert_eq!(numeric_id("023"), None);
    assert_eq!(numeric_id("0"), None);
}

#[test]
fn native_target_and_runner_temporary_directories_keep_producer_binding() {
    let root = tempfile::tempdir().unwrap();
    let directory = root.path().join("group/kithara/2379059");
    let suite = directory.join("apple-ios-test");
    fs::create_dir_all(suite.join(PRODUCER_ID.to_string())).unwrap();
    fs::create_dir_all(suite.join(format!("{PRODUCER_ID}.tmp/git-template"))).unwrap();
    fs::create_dir_all(suite.join(".kithara.target")).unwrap();
    let dirs = super::inspect(&directory, false).unwrap();
    let evidence = judge(
        pipeline("failed", Some(OLD), Some(OLD)),
        sample_jobs(),
        Vec::new(),
        aged(Duration::from_secs(8 * 60 * 60)),
    )
    .unwrap();
    assert_eq!(dirs, std::collections::BTreeSet::from([PRODUCER_ID]));
    assert!(super::producers_match(&evidence.jobs, &dirs, false));
    let mut foreign = dirs.clone();
    foreign.insert(11509417);
    assert!(!super::producers_match(&evidence.jobs, &foreign, false));
}

#[test]
fn a_later_job_timestamp_keeps_a_pipeline_inside_retention() {
    let mut jobs = sample_jobs();
    jobs[0].finished_at = Some("2020-01-01T03:00:00Z".to_owned());
    let error = judge(
        pipeline("failed", Some(OLD), Some(OLD)),
        jobs,
        Vec::new(),
        parse_time("2020-01-01T04:00:00Z").expect("now"),
    )
    .expect_err("the producer finished an hour ago");
    assert_eq!(error, "young");
}

#[test]
fn qualification_retains_unfinished_unknown_and_unbound_snapshots() {
    let now = aged(Duration::from_secs(3 * 60 * 60));
    let cases = [
        (
            "young",
            judge(
                pipeline("failed", Some(OLD), Some(OLD)),
                sample_jobs(),
                Vec::new(),
                aged(Duration::from_secs(30 * 60)),
            ),
        ),
        (
            "future",
            judge(
                pipeline(
                    "failed",
                    Some("2999-01-01T00:00:00Z"),
                    Some("2999-01-01T00:00:00Z"),
                ),
                sample_jobs(),
                Vec::new(),
                now,
            ),
        ),
        (
            "timestamp",
            judge(
                pipeline("failed", None, None),
                sample_jobs(),
                Vec::new(),
                now,
            ),
        ),
        (
            "unknown",
            judge(
                pipeline("canceling", Some(OLD), Some(OLD)),
                sample_jobs(),
                Vec::new(),
                now,
            ),
        ),
        (
            "status",
            judge(
                pipeline("running", Some(OLD), None),
                vec![job(
                    PRODUCER_ID,
                    consts::IOS_TEST_PRODUCER_JOB,
                    "running",
                    false,
                    None,
                    "running",
                )],
                Vec::new(),
                now,
            ),
        ),
        (
            "status",
            judge(
                pipeline("failed", Some(OLD), Some(OLD)),
                vec![
                    job(
                        PRODUCER_ID,
                        consts::IOS_TEST_PRODUCER_JOB,
                        "failed",
                        false,
                        Some(OLD),
                        "failed",
                    ),
                    job(90, "retry:job", "pending", false, None, "failed"),
                ],
                Vec::new(),
                now,
            ),
        ),
    ];
    for (reason, result) in cases {
        assert_eq!(result.expect_err(reason), reason);
    }
}

#[test]
fn qualification_retains_manual_and_unbound_snapshots() {
    let now = aged(Duration::from_secs(3 * 60 * 60));
    let cases = [
        (
            "manual",
            judge(
                pipeline("failed", Some(OLD), Some(OLD)),
                vec![
                    job(
                        PRODUCER_ID,
                        consts::IOS_TEST_PRODUCER_JOB,
                        "failed",
                        false,
                        Some(OLD),
                        "failed",
                    ),
                    job(91, "apple:msrv", "manual", false, None, "failed"),
                ],
                Vec::new(),
                now,
            ),
        ),
        (
            "manual",
            judge(
                pipeline("failed", Some(OLD), Some(OLD)),
                vec![job(
                    PRODUCER_ID,
                    consts::IOS_TEST_PRODUCER_JOB,
                    "manual",
                    true,
                    None,
                    "failed",
                )],
                Vec::new(),
                now,
            ),
        ),
        (
            "status",
            judge(
                pipeline("failed", Some(OLD), Some(OLD)),
                sample_jobs(),
                vec![BridgeBody {
                    id: 1,
                    name: "deploy".to_owned(),
                    status: "success".to_owned(),
                    allow_failure: false,
                    created_at: Some(OLD.to_owned()),
                    started_at: None,
                    finished_at: Some(OLD.to_owned()),
                    updated_at: Some(OLD.to_owned()),
                    pipeline: scope("failed"),
                    downstream_pipeline: Some(DownstreamBody {
                        status: Some("running".to_owned()),
                    }),
                }],
                now,
            ),
        ),
        (
            "scope",
            judge(
                pipeline("failed", Some(OLD), Some(OLD)),
                vec![JobBody {
                    pipeline: ScopeBody {
                        project_id: 9,
                        ..scope("failed")
                    },
                    ..job(
                        PRODUCER_ID,
                        consts::IOS_TEST_PRODUCER_JOB,
                        "failed",
                        false,
                        Some(OLD),
                        "failed",
                    )
                }],
                Vec::new(),
                now,
            ),
        ),
        (
            "inventory",
            judge(
                pipeline("failed", Some(OLD), Some(OLD)),
                Vec::new(),
                Vec::new(),
                now,
            ),
        ),
    ];
    for (reason, result) in cases {
        assert_eq!(result.expect_err(reason), reason);
    }
}

#[test]
fn disabled_cleanup_does_not_touch_a_checkout() {
    let root = tempfile::tempdir().expect("temp");
    let checkout = root
        .path()
        .join("workspaces/gitlab/group/project/41/apple-ios-test/7");
    fs::create_dir_all(&checkout).expect("checkout");
    let mut config = crate::ci::config::fixture();
    config.host.build_root = Some(root.path().to_path_buf());
    config.host.pipeline_checkout_cleanup = None;
    let process = crate::ci::process::Process::recording(
        root.path(),
        crate::ci::process::Recording::default(),
    );
    super::prune(&config, &process).expect("disabled cleanup");
    assert!(checkout.exists());
    assert!(
        super::hold_for_job(&config, &process)
            .expect("no lease")
            .is_none()
    );
}

#[test]
fn interrupted_retirement_is_checked_before_its_live_retry() {
    let root = tempfile::tempdir().unwrap();
    let project = root.path().join("workspaces/gitlab/group/project");
    fs::create_dir_all(project.join("41/apple-ios-test/7")).unwrap();
    fs::create_dir_all(project.join(".retiring-41/apple-ios-test/7")).unwrap();
    let found = super::layout::candidates(&project).unwrap();
    assert!(matches!(
        found.as_slice(),
        [super::layout::Candidate::Retired(41)]
    ));
    assert!(project.join("41").exists());
}

#[cfg(unix)]
mod api {
    use std::{
        fs,
        path::{Path, PathBuf},
    };

    use super::super::{hold_for_job, prune};
    use crate::ci::{
        config::{PipelineCheckoutCleanup, fixture},
        process::{Process, Recording},
    };

    const TOKEN: &str = "glpat-test-read-api";

    fn token_file(dir: &Path, contents: &str) -> PathBuf {
        let path = dir.join("read-api.token");
        crate::ci::host::mac::write_secure(&path, contents).expect("token");
        if std::os::unix::fs::MetadataExt::uid(&fs::metadata(&path).unwrap()) == 0 {
            std::os::unix::fs::chown(&path, Some(503), None).unwrap();
        }
        path
    }

    fn configured(
        root: &Path,
        origin: &str,
        token: &Path,
        deadline: u64,
    ) -> crate::ci::config::CiConfig {
        let mut config = fixture();
        config.host.build_root = Some(root.to_path_buf());
        config.host.gitlab_url = origin.parse().expect("gitlab url");
        config.host.cleanup_deadline_seconds = deadline;
        config.host.pipeline_checkout_cleanup = Some(PipelineCheckoutCleanup {
            project_path: "group/project".to_owned(),
            token_file: token.to_path_buf(),
        });
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let owner = fs::symlink_metadata(token).expect("token metadata").uid();
            config.host.ci_uid = owner;
            if config.host.sync_uid == owner {
                config.host.sync_uid = owner.wrapping_add(1);
            }
        }
        config
    }

    fn process(root: &Path) -> Process {
        Process::recording(root, Recording::default())
    }

    fn suite(root: &Path, pipeline: &str, job: u64) -> PathBuf {
        let dir = root
            .join("workspaces/gitlab/group/project")
            .join(pipeline)
            .join("apple-ios-test")
            .join(job.to_string());
        fs::create_dir_all(&dir).expect("suite");
        dir
    }

    #[test]
    fn lsof_diagnostics_are_not_an_idle_signal() {
        use std::os::unix::process::ExitStatusExt;
        let output = |code, stderr| std::process::Output {
            status: std::process::ExitStatus::from_raw(code << 8),
            stdout: Vec::new(),
            stderr,
        };
        let path = Path::new("/pipeline");
        assert!(super::super::idle_output(path, &output(1, Vec::new())));
        assert!(!super::super::idle_output(
            path,
            &output(1, b"warning: incomplete listing".to_vec())
        ));
        assert!(!super::super::idle_output(path, &output(2, Vec::new())));
    }

    #[test]
    fn runner_and_foreign_credentials_are_not_sent() {
        let root = tempfile::tempdir().expect("temp");
        let checkout = suite(root.path(), "2379059", 11_509_416);
        let runner = token_file(root.path(), "glrt-runner-secret");
        let config = configured(root.path(), "http://127.0.0.1:9", &runner, 60);
        let error = prune(&config, &process(root.path())).expect_err("runner token");
        assert!(!error.to_string().contains("glrt-runner-secret"));
        assert!(checkout.exists());

        let foreign = token_file(root.path(), TOKEN);
        let mut config = configured(root.path(), "http://127.0.0.1:9", &foreign, 60);
        config.host.sync_uid = config.host.ci_uid;
        config.host.ci_uid = config.host.ci_uid.wrapping_add(1);
        let error = prune(&config, &process(root.path())).expect_err("sync owner");
        assert!(!error.to_string().contains(TOKEN));
        assert!(checkout.exists());

        let loose = root.path().join("loose.token");
        fs::write(&loose, TOKEN).expect("loose token");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&loose, fs::Permissions::from_mode(0o644)).expect("mode");
        }
        config
            .host
            .pipeline_checkout_cleanup
            .as_mut()
            .expect("cleanup")
            .token_file = loose.clone();
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let owner = fs::symlink_metadata(&loose).expect("loose metadata").uid();
            config.host.ci_uid = owner;
            if config.host.sync_uid == owner {
                config.host.sync_uid = owner.wrapping_add(1);
            }
        }
        let error = prune(&config, &process(root.path())).expect_err("mode");
        assert!(!error.to_string().contains(TOKEN));
        assert!(checkout.exists());
    }

    fn checkout_job(
        root: &Path,
        build: &Path,
        phase: &str,
        pipeline: &str,
        path_job: &str,
        own_job: &str,
    ) -> Process {
        let path = build
            .join("workspaces/gitlab/group/project")
            .join(pipeline)
            .join("apple-ios-test")
            .join(path_job);
        let builds = build.join("workspaces/gitlab");
        Process::recording(
            root,
            Recording::default()
                .with_env("GIT_CLONE_PATH", path.to_str().expect("utf8"))
                .with_env("CI_BUILDS_DIR", builds.to_str().expect("utf8"))
                .with_env("CI_PROJECT_PATH", "group/project")
                .with_env("CI_PIPELINE_ID", pipeline)
                .with_env("CI_JOB_ID", own_job)
                .with_env("KITHARA_CI_PHASE", phase),
        )
    }

    fn hold_config(root: &Path) -> crate::ci::config::CiConfig {
        let mut config = fixture();
        config.host.build_root = Some(root.to_path_buf());
        config.host.pipeline_checkout_cleanup = Some(PipelineCheckoutCleanup {
            project_path: "group/project".to_owned(),
            token_file: root.join("unused-token"),
        });
        config
    }

    #[test]
    fn a_producer_retry_leases_its_own_pipeline_without_a_checkout() {
        let root = tempfile::tempdir().expect("temp");
        let config = hold_config(root.path());
        let process = checkout_job(root.path(), root.path(), "produce", "41", "7", "7");
        let lease = hold_for_job(&config, &process)
            .expect("producer")
            .expect("lease");
        let pipeline = root.path().join("workspaces/gitlab/group/project/41");
        assert!(pipeline.join(kithara_devtools::lease::FILE).is_file());
        assert!(!pipeline.join("apple-ios-test/7").exists());
        assert!(
            kithara_devtools::lease::evict(&pipeline)
                .expect("evict")
                .is_none()
        );
        drop(lease);
        assert!(
            kithara_devtools::lease::evict(&pipeline)
                .expect("evict")
                .is_some()
        );
    }

    #[test]
    fn a_consumer_requires_the_producer_checkout_after_the_lease() {
        let root = tempfile::tempdir().expect("temp");
        let config = hold_config(root.path());
        fs::create_dir_all(
            root.path()
                .join("workspaces/gitlab/group/project/41/apple-ios-test"),
        )
        .expect("suite");
        let missing = checkout_job(root.path(), root.path(), "consume", "41", "7", "8");
        let error = hold_for_job(&config, &missing).expect_err("missing producer");
        assert!(error.to_string().contains("fresh producer"));
        assert!(
            !root
                .path()
                .join("workspaces/gitlab/group/project/41/apple-ios-test/7")
                .exists()
        );

        suite(root.path(), "41", 7);
        let present = checkout_job(root.path(), root.path(), "consume", "41", "7", "8");
        let lease = hold_for_job(&config, &present)
            .expect("consumer")
            .expect("lease");
        let pipeline = root.path().join("workspaces/gitlab/group/project/41");
        assert!(
            kithara_devtools::lease::evict(&pipeline)
                .expect("evict")
                .is_none()
        );
        drop(lease);
    }

    #[test]
    fn hold_rejects_an_unexpected_or_symlinked_checkout() {
        let root = tempfile::tempdir().expect("temp");
        let config = hold_config(root.path());
        let wrong = Process::recording(
            root.path(),
            Recording::default()
                .with_env(
                    "GIT_CLONE_PATH",
                    root.path().join("side/7").to_str().expect("utf8"),
                )
                .with_env(
                    "CI_BUILDS_DIR",
                    root.path()
                        .join("workspaces/gitlab")
                        .to_str()
                        .expect("utf8"),
                )
                .with_env("CI_PROJECT_PATH", "group/project")
                .with_env("CI_PIPELINE_ID", "41")
                .with_env("CI_JOB_ID", "7")
                .with_env("KITHARA_CI_PHASE", "produce"),
        );
        assert!(hold_for_job(&config, &wrong).is_err());

        let mismatched = checkout_job(root.path(), root.path(), "produce", "41", "7", "9");
        assert!(
            hold_for_job(&config, &mismatched)
                .expect_err("job id")
                .to_string()
                .contains("CI_JOB_ID")
        );

        let pipeline = root.path().join("workspaces/gitlab/group/project/41");
        let outside = root.path().join("outside-suite");
        fs::create_dir_all(outside.join("7")).expect("outside");
        fs::create_dir_all(&pipeline).expect("pipeline");
        std::os::unix::fs::symlink(&outside, pipeline.join("apple-ios-test")).expect("symlink");
        let linked = checkout_job(root.path(), root.path(), "consume", "41", "7", "8");
        assert!(
            hold_for_job(&config, &linked)
                .expect_err("symlink")
                .to_string()
                .contains("symlink")
        );
    }
}

#[test]
fn terminal_checkout_without_a_handoff_does_not_wait_for_lease_age() {
    for status in ["success", "failed", "canceled"] {
        let mut jobs = sample_jobs();
        jobs[0].status = status.to_owned();
        for job in &mut jobs {
            job.pipeline = scope(status);
        }
        let qualified = qualify(
            PROJECT,
            PIPELINE,
            pipeline(status, Some(OLD), Some(OLD)),
            jobs,
            Vec::new(),
            aged(Duration::from_secs(60)),
            Duration::ZERO,
        )
        .expect("a completed idle pipeline needs no age lease");
        assert_eq!(qualified.retention, Duration::ZERO);
    }
}

#[test]
fn a_published_handoff_keeps_retention_and_active_jobs_stay_protected() {
    let directory = tempfile::tempdir().unwrap();
    assert_eq!(
        super::checkout_retention(directory.path(), Instant::now() + Duration::from_secs(10))
            .unwrap(),
        Duration::ZERO
    );
    let target = directory.path().join("apple-ios-test/target");
    fs::create_dir_all(&target).unwrap();
    fs::write(target.join(consts::IOS_BUILD_RETENTION_MARKER), "published").unwrap();
    let retention =
        super::checkout_retention(directory.path(), Instant::now() + Duration::from_secs(10))
            .unwrap();
    assert_eq!(retention, consts::IOS_BUILD_RETENTION);
    assert_eq!(
        qualify(
            PROJECT,
            PIPELINE,
            pipeline("failed", Some(OLD), Some(OLD)),
            sample_jobs(),
            Vec::new(),
            aged(Duration::from_secs(60)),
            retention
        )
        .unwrap_err(),
        "young"
    );
    let mut jobs = sample_jobs();
    jobs[0].status = "running".to_owned();
    assert_eq!(
        qualify(
            PROJECT,
            PIPELINE,
            pipeline("failed", Some(OLD), Some(OLD)),
            jobs,
            Vec::new(),
            aged(Duration::from_secs(60)),
            Duration::ZERO
        )
        .unwrap_err(),
        "status"
    );
}
