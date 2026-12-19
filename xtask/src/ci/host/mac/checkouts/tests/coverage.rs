use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    time::{Duration, Instant, SystemTime},
};

use super::{
    api::{credential_owner_ok, encode_project},
    layout::{PipelineSuite, SuiteProducers, numeric_id},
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

fn suite_producers(suite: PipelineSuite, ids: &[u64]) -> SuiteProducers {
    BTreeMap::from([(suite, ids.iter().copied().collect())])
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
fn server_timestamps_accept_fractional_rfc3339() {
    assert!(parse_time("2020-01-01T00:00:00.264Z").is_ok());
    assert!(parse_time("2020-01-01T00:00:00.264+00:00").is_ok());
    assert!(parse_time("not-a-time").is_err());
}

#[test]
fn server_clock_requires_a_valid_http_date() {
    let mut headers = reqwest::header::HeaderMap::new();
    assert!(super::api::response_clock(&headers).is_none());
    headers.insert(reqwest::header::DATE, "not a date".parse().unwrap());
    assert!(super::api::response_clock(&headers).is_none());
    headers.insert(
        reqwest::header::DATE,
        "Wed, 01 Jan 2020 06:00:00 GMT".parse().unwrap(),
    );
    assert_eq!(
        super::api::response_clock(&headers),
        Some(parse_time("2020-01-01T06:00:00Z").unwrap())
    );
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
        aged(consts::IOS_BUILD_RETENTION + Duration::from_secs(60 * 60)),
    )
    .unwrap();
    assert_eq!(
        dirs,
        suite_producers(PipelineSuite::IosTest, &[PRODUCER_ID])
    );
    assert!(super::producers_match(&evidence.jobs, &dirs, false));
    let mut foreign = dirs.clone();
    foreign
        .get_mut(&PipelineSuite::IosTest)
        .expect("ios suite")
        .insert(11_509_417);
    assert!(!super::producers_match(&evidence.jobs, &foreign, false));
}

fn native_safari_flash_jobs() -> Vec<JobBody> {
    vec![
        job(
            11,
            "apple:test-build",
            "success",
            false,
            Some(OLD),
            "success",
        ),
        job(
            12,
            "apple:safari-build",
            "success",
            false,
            Some(OLD),
            "success",
        ),
        job(
            13,
            "apple:test-flash-off-build",
            "success",
            false,
            Some(OLD),
            "success",
        ),
        job(
            14,
            consts::IOS_TEST_PRODUCER_JOB,
            "success",
            false,
            Some(OLD),
            "success",
        ),
    ]
}

fn matched_multi_suite_dirs() -> SuiteProducers {
    BTreeMap::from([
        (PipelineSuite::AppleTest, BTreeSet::from([11])),
        (PipelineSuite::AppleSafari, BTreeSet::from([12])),
        (PipelineSuite::AppleTestFlashOff, BTreeSet::from([13])),
        (PipelineSuite::IosTest, BTreeSet::from([14])),
    ])
}

#[test]
fn inspect_accepts_native_and_safari_producer_suites() {
    let root = tempfile::tempdir().unwrap();
    let directory = root.path().join("group/kithara/2379059");
    fs::create_dir_all(directory.join("apple-test").join("11")).unwrap();
    fs::create_dir_all(directory.join("apple-safari").join("12")).unwrap();
    fs::create_dir_all(directory.join("apple-test-flash-off").join("13")).unwrap();
    fs::create_dir_all(directory.join(consts::IOS_TEST_SUITE_DIR).join("14")).unwrap();
    let dirs = super::inspect(&directory, false).unwrap();
    assert_eq!(dirs, matched_multi_suite_dirs());
    let evidence = judge(
        pipeline("success", Some(OLD), Some(OLD)),
        native_safari_flash_jobs(),
        Vec::new(),
        aged(consts::IOS_BUILD_RETENTION + Duration::from_secs(60 * 60)),
    )
    .unwrap();
    assert!(super::producers_match(&evidence.jobs, &dirs, false));
}

#[test]
fn inspect_keeps_suite_identity_for_each_producer_directory() {
    let root = tempfile::tempdir().unwrap();
    let directory = root.path().join("group/kithara/2379059");
    fs::create_dir_all(directory.join("apple-safari").join("11")).unwrap();
    let dirs = super::inspect(&directory, false).unwrap();
    assert_eq!(dirs, suite_producers(PipelineSuite::AppleSafari, &[11]));
    let evidence = judge(
        pipeline("success", Some(OLD), Some(OLD)),
        vec![
            job(
                11,
                "apple:test-build",
                "success",
                false,
                Some(OLD),
                "success",
            ),
            job(
                12,
                "apple:safari-build",
                "success",
                false,
                Some(OLD),
                "success",
            ),
        ],
        Vec::new(),
        aged(consts::IOS_BUILD_RETENTION + Duration::from_secs(60 * 60)),
    )
    .unwrap();
    assert!(
        !super::producers_match(&evidence.jobs, &dirs, false),
        "apple-safari/11 must reject a native producer job"
    );
}

#[test]
fn producers_match_rejects_cross_suite_job_names() {
    let evidence = judge(
        pipeline("success", Some(OLD), Some(OLD)),
        native_safari_flash_jobs(),
        Vec::new(),
        aged(consts::IOS_BUILD_RETENTION + Duration::from_secs(60 * 60)),
    )
    .unwrap();
    for (suite, job) in [
        (PipelineSuite::AppleSafari, 11),
        (PipelineSuite::AppleTest, 12),
        (PipelineSuite::AppleTestFlashOff, 14),
        (PipelineSuite::IosTest, 13),
    ] {
        assert!(
            !super::producers_match(&evidence.jobs, &suite_producers(suite, &[job]), false),
            "{suite:?}/{job} must bind only to its suite producer"
        );
    }
    for (suite, job) in [
        (PipelineSuite::AppleTest, 11),
        (PipelineSuite::AppleSafari, 12),
        (PipelineSuite::AppleTestFlashOff, 13),
        (PipelineSuite::IosTest, 14),
    ] {
        assert!(super::producers_match(
            &evidence.jobs,
            &suite_producers(suite, &[job]),
            false
        ));
    }
}

#[test]
fn inspect_rejects_one_producer_job_in_two_suites() {
    let root = tempfile::tempdir().unwrap();
    let directory = root.path().join("group/kithara/2379059");
    fs::create_dir_all(directory.join("apple-test").join("11")).unwrap();
    fs::create_dir_all(directory.join("apple-safari").join("11")).unwrap();
    let error = super::inspect(&directory, false).expect_err("shared job id");
    assert!(
        error
            .to_string()
            .contains("producer job 11 is present in more than one suite")
    );
}

#[test]
fn recovering_inspect_keeps_multi_suite_identity() {
    let root = tempfile::tempdir().unwrap();
    let directory = root.path().join("group/kithara/.retiring-2379059");
    fs::create_dir_all(directory.join("apple-test").join("11")).unwrap();
    fs::create_dir_all(directory.join("apple-safari").join("12")).unwrap();
    fs::create_dir_all(directory.join("apple-test-flash-off").join("13")).unwrap();
    fs::create_dir_all(directory.join(consts::IOS_TEST_SUITE_DIR).join("14")).unwrap();
    let dirs = super::inspect(&directory, true).unwrap();
    assert_eq!(dirs, matched_multi_suite_dirs());
    let evidence = judge(
        pipeline("success", Some(OLD), Some(OLD)),
        native_safari_flash_jobs(),
        Vec::new(),
        aged(consts::IOS_BUILD_RETENTION + Duration::from_secs(60 * 60)),
    )
    .unwrap();
    assert!(super::producers_match(&evidence.jobs, &dirs, true));
    let mismatched = suite_producers(PipelineSuite::AppleSafari, &[11]);
    assert!(!super::producers_match(&evidence.jobs, &mismatched, true));

    let empty = root.path().join("group/kithara/.retiring-1");
    fs::create_dir_all(&empty).unwrap();
    let recovered = super::inspect(&empty, true).unwrap();
    assert!(recovered.is_empty());
    assert!(super::producers_match(&evidence.jobs, &recovered, true));
    assert!(!super::producers_match(&evidence.jobs, &recovered, false));
}

#[test]
fn optional_manual_jobs_do_not_block_a_quiet_failed_pipeline() {
    let qualified = judge(
        pipeline("failed", Some(OLD), Some(OLD)),
        sample_jobs(),
        Vec::new(),
        aged(consts::IOS_BUILD_RETENTION + Duration::from_secs(60 * 60)),
    )
    .expect("optional manual jobs can remain on a terminal pipeline");
    assert_eq!(qualified.sha, SHA);
    assert!(qualified.jobs.contains_key(&PRODUCER_ID));
}

#[test]
fn optional_safari_consumers_keep_only_the_receipt_window() {
    let day = Duration::from_secs(24 * 60 * 60);
    for (age, retained) in [
        (day - Duration::from_secs(60), true),
        (day + Duration::from_secs(60), false),
    ] {
        let result = qualify(
            PROJECT,
            PIPELINE,
            pipeline("success", Some(OLD), Some(OLD)),
            vec![
                job(
                    PRODUCER_ID,
                    "apple:safari-build",
                    "success",
                    true,
                    Some(OLD),
                    "success",
                ),
                job(
                    PRODUCER_ID + 1,
                    "apple:safari",
                    "manual",
                    true,
                    None,
                    "success",
                ),
            ],
            Vec::new(),
            aged(age),
            day,
        );
        if retained {
            assert_eq!(result.err(), Some("young"));
        } else {
            assert!(
                result.is_ok(),
                "optional manual tests cannot retain a completed checkout forever"
            );
        }
    }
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
    let now = aged(consts::IOS_BUILD_RETENTION + Duration::from_secs(60 * 60));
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
    let now = aged(consts::IOS_BUILD_RETENTION + Duration::from_secs(60 * 60));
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
    super::prune(&config, &process, false).expect("disabled cleanup");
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
        sync::{Arc, Mutex},
        thread,
        time::{Duration, Instant},
    };

    use super::super::{hold_for_job, prune};
    use crate::ci::{
        config::{PipelineCheckoutCleanup, fixture},
        process::{Process, Recording},
    };

    const TOKEN: &str = "glpat-test-read-api";
    const SHA: &str = "df67f9bd2daa913f3ec44074238df9934ff2f5d5";
    const OLD: &str = "2020-01-01T00:00:00.264Z";

    struct Seen {
        method_path: String,
        token_ok: bool,
    }

    struct Server {
        origin: String,
        seen: Arc<Mutex<Vec<Seen>>>,
    }

    fn serve(respond: impl Fn(&str) -> (u16, String) + Send + 'static) -> Server {
        serve_at(respond, None)
    }

    fn serve_at(
        respond: impl Fn(&str) -> (u16, String) + Send + 'static,
        date: Option<&'static str>,
    ) -> Server {
        serve_metadata(respond, date, |path, body| {
            if !path.contains("/jobs?") && !path.contains("/bridges?") {
                return None;
            }
            let full = serde_json::from_str::<Vec<serde_json::Value>>(body)
                .is_ok_and(|rows| rows.len() == 100);
            let page = path.rsplit("page=").next().unwrap().parse::<u32>().unwrap();
            Some(if full {
                (page + 1).to_string()
            } else {
                String::new()
            })
        })
    }

    fn serve_metadata(
        respond: impl Fn(&str) -> (u16, String) + Send + 'static,
        date: Option<&'static str>,
        next_page: impl Fn(&str, &str) -> Option<String> + Send + 'static,
    ) -> Server {
        let server = tiny_http::Server::http("127.0.0.1:0").expect("bind the fake GitLab");
        let origin = format!("http://{}", server.server_addr());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let record = Arc::clone(&seen);
        thread::spawn(move || {
            for request in server.incoming_requests() {
                let path = request.url().to_owned();
                let token_ok = request.headers().iter().any(|header| {
                    header.field.equiv("PRIVATE-TOKEN") && header.value.as_str() == TOKEN
                });
                record.lock().expect("requests").push(Seen {
                    method_path: format!("{} {path}", request.method()),
                    token_ok,
                });
                let (status, body) = respond(&path);
                let next = next_page(&path, &body);
                let mut response = tiny_http::Response::from_string(body).with_status_code(status);
                if let Some(next) = next {
                    response
                        .add_header(tiny_http::Header::from_bytes("X-Next-Page", next).unwrap());
                }
                if let Some(date) = date {
                    response.add_header(tiny_http::Header::from_bytes("Date", date).unwrap());
                }
                let _ = request.respond(response);
            }
        });
        Server { origin, seen }
    }

    fn paths(server: &Server) -> Vec<String> {
        server
            .seen
            .lock()
            .expect("requests")
            .iter()
            .map(|seen| seen.method_path.clone())
            .collect()
    }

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

    fn authority(body: &str) -> (u16, String) {
        (200, body.to_owned())
    }

    fn pipeline_json(id: u64, status: &str, stamp: &str) -> String {
        serde_json::json!({
            "id": id,
            "project_id": 2747,
            "sha": SHA,
            "status": status,
            "created_at": stamp,
            "updated_at": stamp,
            "finished_at": stamp
        })
        .to_string()
    }

    fn job_json(
        id: u64,
        name: &str,
        status: &str,
        allow_failure: bool,
        pipeline: u64,
        pipeline_status: &str,
    ) -> serde_json::Value {
        let finished = matches!(status, "pending" | "manual" | "skipped" | "running")
            .then_some(serde_json::Value::Null)
            .unwrap_or_else(|| serde_json::Value::String(OLD.to_owned()));
        serde_json::json!({
            "id": id,
            "name": name,
            "status": status,
            "allow_failure": allow_failure,
            "created_at": OLD,
            "started_at": finished,
            "finished_at": finished,
            "pipeline": {
                "id": pipeline,
                "iid": 18293,
                "project_id": 2747,
                "sha": SHA,
                "ref": "develop",
                "status": pipeline_status,
                "source": "parent_pipeline",
                "web_url": "https://gitlab.example/pipelines"
            },
            "downstream_pipeline": null
        })
    }

    fn eligible_jobs() -> String {
        serde_json::json!([
            job_json(
                11_509_416,
                "apple:ios-test-build",
                "failed",
                false,
                2_379_059,
                "failed"
            ),
            job_json(
                11_509_417,
                "apple:ios-test",
                "skipped",
                false,
                2_379_059,
                "failed"
            ),
            job_json(
                11_509_432,
                "release:framework-snapshot",
                "manual",
                true,
                2_379_059,
                "failed"
            ),
            job_json(
                11_509_431,
                "live:network",
                "manual",
                true,
                2_379_059,
                "failed"
            ),
        ])
        .to_string()
    }

    fn standard(path: &str) -> (u16, String) {
        if path.starts_with("/api/v4/personal_access_tokens/self") {
            return authority(r#"{"active":true,"revoked":false,"scopes":["read_api"]}"#);
        }
        if path.starts_with("/api/v4/projects/group%2Fproject") {
            return authority(r#"{"id":2747,"path_with_namespace":"group/project"}"#);
        }
        if path.contains("/bridges") {
            return authority("[]");
        }
        if path.contains("/jobs") {
            return authority(&eligible_jobs());
        }
        if path.contains("/pipelines/2379059") {
            return authority(&pipeline_json(2_379_059, "failed", OLD));
        }
        (404, "{}".to_owned())
    }

    fn assert_get(server: &Server) {
        let seen = server.seen.lock().expect("requests");
        assert!(!seen.is_empty());
        assert!(
            seen.iter()
                .all(|hit| hit.method_path.starts_with("GET ") && hit.token_ok)
        );
        assert!(seen.iter().all(|hit| !hit.method_path.contains(TOKEN)));
        assert!(
            seen.iter()
                .any(|hit| hit.method_path.contains("/projects/group%2Fproject"))
        );
        drop(seen);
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
    fn server_date_controls_retention_without_trusting_the_host_clock() {
        for date in ["Wed, 01 Jan 2020 00:30:00 GMT", "invalid date"] {
            let root = tempfile::tempdir().unwrap();
            let checkout = suite(root.path(), "2379059", 11_509_416);
            fs::write(
                checkout.join(crate::consts::IOS_BUILD_RETENTION_MARKER),
                "published",
            )
            .unwrap();
            let server = serve_at(standard, Some(date));
            let token = token_file(root.path(), TOKEN);
            let config = configured(root.path(), &server.origin, &token, 60);
            prune(&config, &process(root.path()), false).unwrap();
            assert!(checkout.exists());
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_recent_terminal_checkout_with_only_an_idle_heartbeat_can_retire() {
        let root = tempfile::tempdir().unwrap();
        let checkout = suite(root.path(), "2379059", 11_509_416);
        let pipeline = checkout.parent().unwrap().parent().unwrap();
        fs::write(pipeline.join(xtask::lease::HEARTBEAT), "recent").unwrap();
        let server = serve_at(standard, Some("Wed, 01 Jan 2020 00:30:00 GMT"));
        let token = token_file(root.path(), TOKEN);
        let config = configured(root.path(), &server.origin, &token, 60);
        assert_eq!(config.host.active_lease_hours, 12);
        prune(&config, &process(root.path()), false).unwrap();
        assert!(
            !pipeline.exists(),
            "finished API evidence outranks an idle young heartbeat"
        );
    }

    #[test]
    fn a_rejected_credential_does_not_read_pipelines() {
        let root = tempfile::tempdir().expect("temp");
        suite(root.path(), "2379059", 11_509_416);
        let server = serve(|path| {
            if path.starts_with("/api/v4/personal_access_tokens/self") {
                (401, "{}".to_owned())
            } else {
                (500, "{}".to_owned())
            }
        });
        let token = token_file(root.path(), TOKEN);
        let config = configured(root.path(), &server.origin, &token, 60);
        prune(&config, &process(root.path()), false).expect("auth failure retains");
        let seen = paths(&server);
        assert_eq!(seen, ["GET /api/v4/personal_access_tokens/self"]);
        assert!(
            root.path()
                .join("workspaces/gitlab/group/project/2379059")
                .exists()
        );
    }

    #[test]
    fn runner_and_foreign_credentials_are_not_sent() {
        let root = tempfile::tempdir().expect("temp");
        let checkout = suite(root.path(), "2379059", 11_509_416);
        let server = serve(|_| (500, "{}".to_owned()));
        let runner = token_file(root.path(), "glrt-runner-secret");
        let config = configured(root.path(), &server.origin, &runner, 60);
        let error = prune(&config, &process(root.path()), false).expect_err("runner token");
        assert!(!error.to_string().contains("glrt-runner-secret"));
        assert!(paths(&server).is_empty(), "{}", paths(&server).join("\n"));
        assert!(checkout.exists());

        let foreign = token_file(root.path(), TOKEN);
        let mut config = configured(root.path(), &server.origin, &foreign, 60);
        config.host.sync_uid = config.host.ci_uid;
        config.host.ci_uid = config.host.ci_uid.wrapping_add(1);
        let error = prune(&config, &process(root.path()), false).expect_err("sync owner");
        assert!(!error.to_string().contains(TOKEN));
        assert!(paths(&server).is_empty());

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
        let error = prune(&config, &process(root.path()), false).expect_err("mode");
        assert!(!error.to_string().contains(TOKEN));
        assert!(checkout.exists());
    }

    #[test]
    fn an_inactive_token_does_not_list_pipelines() {
        for body in [
            r#"{"active":false,"revoked":false,"scopes":["read_api"]}"#,
            r#"{"active":true,"revoked":true,"scopes":["read_api"]}"#,
            r#"{"active":true,"revoked":false,"scopes":["api"]}"#,
        ] {
            let root = tempfile::tempdir().expect("temp");
            suite(root.path(), "2379059", 11_509_416);
            let server = serve({
                let body = body.to_owned();
                move |path| {
                    if path.starts_with("/api/v4/personal_access_tokens/self") {
                        (200, body.clone())
                    } else {
                        (500, "{}".to_owned())
                    }
                }
            });
            let token = token_file(root.path(), TOKEN);
            let config = configured(root.path(), &server.origin, &token, 60);
            prune(&config, &process(root.path()), false).expect("inactive token retains");
            assert_eq!(paths(&server), ["GET /api/v4/personal_access_tokens/self"]);
        }
    }

    #[test]
    fn a_hang_stops_the_pass_inside_the_cleanup_deadline() {
        let root = tempfile::tempdir().expect("temp");
        suite(root.path(), "10", 11_509_416);
        suite(root.path(), "20", 11_509_416);
        let server = serve(|_| {
            thread::sleep(Duration::from_secs(20));
            (200, "{}".to_owned())
        });
        let token = token_file(root.path(), TOKEN);
        let config = configured(root.path(), &server.origin, &token, 2);
        let started = Instant::now();
        prune(&config, &process(root.path()), false).expect("deadline retains");
        assert!(started.elapsed() < Duration::from_secs(15));
        assert!(
            paths(&server)
                .iter()
                .all(|path| !path.contains("/pipelines/"))
        );
        assert!(
            root.path()
                .join("workspaces/gitlab/group/project/10")
                .exists()
        );
        assert!(
            root.path()
                .join("workspaces/gitlab/group/project/20")
                .exists()
        );
    }

    #[test]
    fn a_server_error_does_not_query_the_next_pipeline() {
        let root = tempfile::tempdir().expect("temp");
        suite(root.path(), "10", 11_509_416);
        suite(root.path(), "20", 11_509_416);
        let server = serve(|path| {
            if path.starts_with("/api/v4/personal_access_tokens/self") {
                return authority(r#"{"active":true,"revoked":false,"scopes":["read_api"]}"#);
            }
            if path.starts_with("/api/v4/projects/group%2Fproject") {
                return authority(r#"{"id":2747,"path_with_namespace":"group/project"}"#);
            }
            if path.contains("/pipelines/10") {
                return (500, "{}".to_owned());
            }
            (200, pipeline_json(20, "pending", OLD))
        });
        let token = token_file(root.path(), TOKEN);
        let config = configured(root.path(), &server.origin, &token, 60);
        prune(&config, &process(root.path()), false).expect("server error retains");
        assert!(
            paths(&server)
                .iter()
                .any(|path| path.contains("/pipelines/10"))
        );
        assert!(
            paths(&server)
                .iter()
                .all(|path| !path.contains("/pipelines/20"))
        );
        assert!(
            root.path()
                .join("workspaces/gitlab/group/project/20")
                .exists()
        );
    }

    #[test]
    fn a_missing_pipeline_does_not_stop_the_next_one() {
        let root = tempfile::tempdir().expect("temp");
        suite(root.path(), "10", 11_509_416);
        suite(root.path(), "20", 11_509_416);
        let server = serve(|path| {
            if path.starts_with("/api/v4/personal_access_tokens/self") {
                return authority(r#"{"active":true,"revoked":false,"scopes":["read_api"]}"#);
            }
            if path.starts_with("/api/v4/projects/group%2Fproject") {
                return authority(r#"{"id":2747,"path_with_namespace":"group/project"}"#);
            }
            if path.contains("/pipelines/10") {
                return (404, "{}".to_owned());
            }
            if path.contains("/jobs") {
                return authority(
                    &serde_json::json!([job_json(
                        11_509_416,
                        "apple:ios-test-build",
                        "pending",
                        false,
                        20,
                        "pending"
                    )])
                    .to_string(),
                );
            }
            if path.contains("/bridges") {
                return authority("[]");
            }
            authority(&pipeline_json(20, "pending", OLD))
        });
        let token = token_file(root.path(), TOKEN);
        let config = configured(root.path(), &server.origin, &token, 60);
        prune(&config, &process(root.path()), false).expect("missing pipeline retains");
        let seen = paths(&server);
        assert!(seen.iter().any(|path| path.contains("/pipelines/10")));
        assert!(seen.iter().any(|path| path.contains("/pipelines/20")));
        assert!(
            root.path()
                .join("workspaces/gitlab/group/project/10")
                .exists()
        );
        assert!(
            root.path()
                .join("workspaces/gitlab/group/project/20")
                .exists()
        );
    }

    #[test]
    fn short_page_with_next_header_still_reads_the_pending_retry() {
        let root = tempfile::tempdir().unwrap();
        let checkout = suite(root.path(), "2379059", 11_509_416);
        let server = serve_metadata(
            |path| {
                if path.contains("/jobs?") {
                    let row = if path.ends_with("page=1") {
                        job_json(
                            11_509_416,
                            "apple:ios-test-build",
                            "failed",
                            false,
                            2_379_059,
                            "failed",
                        )
                    } else {
                        job_json(
                            11_600_000,
                            "apple:ios-test",
                            "pending",
                            false,
                            2_379_059,
                            "failed",
                        )
                    };
                    return authority(&serde_json::json!([row]).to_string());
                }
                standard(path)
            },
            None,
            |path, _| {
                if path.contains("/jobs?") && path.ends_with("page=1") {
                    Some("2".into())
                } else if path.contains("/jobs?") || path.contains("/bridges?") {
                    Some(String::new())
                } else {
                    None
                }
            },
        );
        let token = token_file(root.path(), TOKEN);
        let config = configured(root.path(), &server.origin, &token, 60);
        prune(&config, &process(root.path()), false).unwrap();
        assert!(
            paths(&server)
                .iter()
                .any(|path| path.contains("/jobs?") && path.ends_with("page=2"))
        );
        assert!(checkout.exists());
    }

    #[test]
    fn incomplete_or_nonadvancing_pagination_keeps_the_checkout() {
        for header in [None, Some("invalid"), Some("1"), Some("3")] {
            let root = tempfile::tempdir().unwrap();
            let checkout = suite(root.path(), "2379059", 11_509_416);
            let server = serve_metadata(standard, None, move |path, _| {
                if path.contains("/jobs?") {
                    header.map(str::to_owned)
                } else if path.contains("/bridges?") {
                    Some(String::new())
                } else {
                    None
                }
            });
            let token = token_file(root.path(), TOKEN);
            let config = configured(root.path(), &server.origin, &token, 60);
            prune(&config, &process(root.path()), false).unwrap();
            assert!(checkout.exists());
        }
    }

    #[test]
    fn retried_jobs_on_the_next_page_keep_the_checkout() {
        let root = tempfile::tempdir().expect("temp");
        suite(root.path(), "2379059", 11_509_416);
        let server = serve(|path| {
            if path.starts_with("/api/v4/personal_access_tokens/self") {
                return authority(r#"{"active":true,"revoked":false,"scopes":["read_api"]}"#);
            }
            if path.starts_with("/api/v4/projects/group%2Fproject") {
                return authority(r#"{"id":2747,"path_with_namespace":"group/project"}"#);
            }
            if path.contains("/bridges") {
                return authority("[]");
            }
            if path.contains("/jobs") {
                let page = path.split("page=").nth(1).unwrap_or("1");
                if page.starts_with('2') {
                    return authority(
                        &serde_json::json!([job_json(
                            20_000_001,
                            "apple:ios-test-build",
                            "pending",
                            false,
                            2_379_059,
                            "failed"
                        )])
                        .to_string(),
                    );
                }
                let mut jobs = vec![job_json(
                    11_509_416,
                    "apple:ios-test-build",
                    "failed",
                    false,
                    2_379_059,
                    "failed",
                )];
                for offset in 0..99 {
                    jobs.push(job_json(
                        11_510_000 + offset,
                        "linux:lint",
                        "success",
                        false,
                        2_379_059,
                        "failed",
                    ));
                }
                return authority(&serde_json::to_string(&jobs).expect("jobs"));
            }
            authority(&pipeline_json(2_379_059, "failed", OLD))
        });
        let token = token_file(root.path(), TOKEN);
        let config = configured(root.path(), &server.origin, &token, 60);
        prune(&config, &process(root.path()), false).expect("pending retry retains");
        let seen = paths(&server);
        assert!(seen.iter().any(|path| {
            path.contains("include_retried=true")
                && path.contains("per_page=100")
                && path.contains("page=2")
        }));
        assert!(
            root.path()
                .join("workspaces/gitlab/group/project/2379059")
                .exists()
        );
    }

    #[test]
    fn a_snapshot_that_changes_before_retirement_is_kept() {
        let root = tempfile::tempdir().expect("temp");
        suite(root.path(), "2379059", 11_509_416);
        let reads = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = Arc::clone(&reads);
        let server = serve(move |path| {
            if path.contains("/pipelines/2379059")
                && !path.contains("/jobs")
                && !path.contains("/bridges")
            {
                let seen = count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                if seen == 0 {
                    return authority(&pipeline_json(2_379_059, "failed", OLD));
                }
                return authority(&pipeline_json(2_379_059, "running", OLD));
            }
            standard(path)
        });
        let token = token_file(root.path(), TOKEN);
        let config = configured(root.path(), &server.origin, &token, 60);
        prune(&config, &process(root.path()), false).expect("changed snapshot retains");
        assert!(reads.load(std::sync::atomic::Ordering::SeqCst) >= 2);
        assert!(
            root.path()
                .join("workspaces/gitlab/group/project/2379059")
                .exists()
        );
    }

    #[test]
    fn another_projects_job_and_a_redirect_are_kept() {
        let root = tempfile::tempdir().expect("temp");
        suite(root.path(), "2379059", 11_509_416);
        let server = serve(|path| {
            if path.contains("/jobs") {
                let mut job = job_json(
                    11_509_416,
                    "apple:ios-test-build",
                    "failed",
                    false,
                    2_379_059,
                    "failed",
                );
                job["pipeline"]["project_id"] = serde_json::json!(9);
                return authority(&serde_json::json!([job]).to_string());
            }
            standard(path)
        });
        let token = token_file(root.path(), TOKEN);
        let config = configured(root.path(), &server.origin, &token, 60);
        prune(&config, &process(root.path()), false).expect("foreign project retains");
        assert_get(&server);
        assert!(
            root.path()
                .join("workspaces/gitlab/group/project/2379059")
                .exists()
        );

        let root = tempfile::tempdir().expect("temp");
        suite(root.path(), "2379059", 11_509_416);
        let server = serve(|path| {
            if path.starts_with("/api/v4/personal_access_tokens/self") {
                (302, "gone".to_owned())
            } else if path.contains("/elsewhere") {
                (200, "followed".to_owned())
            } else {
                (500, "{}".to_owned())
            }
        });
        let token = token_file(root.path(), TOKEN);
        let config = configured(root.path(), &server.origin, &token, 60);
        prune(&config, &process(root.path()), false).expect("redirect retains");
        assert!(
            paths(&server)
                .iter()
                .all(|path| !path.contains("/elsewhere"))
        );
        assert!(
            root.path()
                .join("workspaces/gitlab/group/project/2379059")
                .exists()
        );
    }

    #[test]
    fn unexpected_layouts_and_symlinks_are_not_removed() {
        let root = tempfile::tempdir().expect("temp");
        let producer = suite(root.path(), "2379059", 11_509_416);
        fs::write(
            producer
                .parent()
                .expect("suite")
                .parent()
                .expect("pipeline")
                .join("notes"),
            b"x",
        )
        .expect("notes");
        let server = serve(standard);
        let token = token_file(root.path(), TOKEN);
        let config = configured(root.path(), &server.origin, &token, 60);
        prune(&config, &process(root.path()), false).expect("unexpected layout retains");
        assert!(
            paths(&server)
                .iter()
                .all(|path| !path.contains("/pipelines/"))
        );
        assert!(producer.exists());

        let root = tempfile::tempdir().expect("temp");
        let project = root.path().join("workspaces/gitlab/group/project");
        let outside = root.path().join("outside");
        fs::create_dir_all(&outside).expect("outside");
        fs::create_dir_all(&project).expect("project");
        std::os::unix::fs::symlink(&outside, project.join("2379059")).expect("symlink");
        let server = serve(|_| (500, "{}".to_owned()));
        let token = token_file(root.path(), TOKEN);
        let config = configured(root.path(), &server.origin, &token, 60);
        prune(&config, &process(root.path()), false).expect("symlink retains");
        assert!(paths(&server).is_empty());
        assert!(outside.exists());
        assert!(project.join("2379059").exists());
    }

    fn multi_suite_jobs(pipeline: u64, status: &str) -> String {
        serde_json::json!([
            job_json(11, "apple:test-build", status, false, pipeline, status),
            job_json(12, "apple:safari-build", status, false, pipeline, status),
            job_json(
                13,
                "apple:test-flash-off-build",
                status,
                false,
                pipeline,
                status
            ),
            job_json(14, "apple:ios-test-build", status, false, pipeline, status),
        ])
        .to_string()
    }

    fn multi_suite_gitlab(path: &str) -> (u16, String) {
        if path.contains("/jobs") {
            return authority(&multi_suite_jobs(2_379_059, "success"));
        }
        if path.contains("/bridges") {
            return authority("[]");
        }
        if path.contains("/pipelines/2379059") {
            return authority(&pipeline_json(2_379_059, "success", OLD));
        }
        standard(path)
    }

    #[test]
    fn a_safari_directory_bound_to_a_native_producer_is_kept() {
        let root = tempfile::tempdir().expect("temp");
        let checkout = root
            .path()
            .join("workspaces/gitlab/group/project/2379059/apple-safari/11");
        fs::create_dir_all(&checkout).expect("safari checkout");
        let server = serve_at(multi_suite_gitlab, Some("Wed, 01 Jan 2020 06:00:00 GMT"));
        let token = token_file(root.path(), TOKEN);
        let config = configured(root.path(), &server.origin, &token, 60);
        prune(&config, &process(root.path()), false).expect("cross-suite bind retains");
        assert!(
            paths(&server)
                .iter()
                .any(|path| path.contains("/pipelines/2379059"))
        );
        assert!(checkout.exists());
    }

    #[test]
    fn a_held_pipeline_lease_is_not_removed() {
        let root = tempfile::tempdir().expect("temp");
        suite(root.path(), "2379059", 11_509_416);
        let pipeline = root.path().join("workspaces/gitlab/group/project/2379059");
        let lease = xtask::lease::PROTOCOL.hold(&pipeline).expect("lease");
        let server = serve(standard);
        let token = token_file(root.path(), TOKEN);
        let config = configured(root.path(), &server.origin, &token, 60);
        prune(&config, &process(root.path()), false).expect("lease retains");
        assert!(pipeline.exists());
        assert!(
            xtask::lease::PROTOCOL
                .evict(&pipeline)
                .expect("evict")
                .is_none()
        );
        drop(lease);
    }

    fn checkout_job(
        root: &Path,
        build: &Path,
        phase: &str,
        pipeline: &str,
        path_job: &str,
        own_job: &str,
    ) -> Process {
        checkout_job_in(
            root,
            build,
            "apple-ios-test",
            phase,
            pipeline,
            path_job,
            own_job,
        )
    }

    fn checkout_job_in(
        root: &Path,
        build: &Path,
        suite: &str,
        phase: &str,
        pipeline: &str,
        path_job: &str,
        own_job: &str,
    ) -> Process {
        let path = build
            .join("workspaces/gitlab/group/project")
            .join(pipeline)
            .join(suite)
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
        assert!(pipeline.join(xtask::lease::FILE).is_file());
        assert!(!pipeline.join("apple-ios-test/7").exists());
        assert!(
            xtask::lease::PROTOCOL
                .evict(&pipeline)
                .expect("evict")
                .is_none()
        );
        drop(lease);
        assert!(
            xtask::lease::PROTOCOL
                .evict(&pipeline)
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
            xtask::lease::PROTOCOL
                .evict(&pipeline)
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

    #[test]
    fn hold_accepts_native_and_safari_producer_checkouts() {
        for suite in ["apple-test", "apple-test-flash-off", "apple-safari"] {
            let root = tempfile::tempdir().expect("temp");
            let config = hold_config(root.path());
            let process =
                checkout_job_in(root.path(), root.path(), suite, "produce", "41", "7", "7");
            let lease = hold_for_job(&config, &process)
                .expect("producer")
                .expect("lease");
            drop(lease);

            fs::create_dir_all(
                root.path()
                    .join("workspaces/gitlab/group/project/41")
                    .join(suite)
                    .join("7"),
            )
            .expect("suite");
            let consumer =
                checkout_job_in(root.path(), root.path(), suite, "consume", "41", "7", "8");
            let lease = hold_for_job(&config, &consumer)
                .expect("consumer")
                .expect("lease");
            drop(lease);
        }
    }

    #[cfg(target_os = "macos")]
    mod lsof {

        struct Kill(Child);

        impl Drop for Kill {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }

        use std::{fs, path::Path, process::Child};

        use super::{
            super::super::prune, OLD, TOKEN, authority, configured, multi_suite_gitlab,
            pipeline_json, process, serve, suite, token_file,
        };

        fn write_multi_suite(project: &Path, pipeline: &str) {
            for (suite, job) in [
                ("apple-test", "11"),
                ("apple-safari", "12"),
                ("apple-test-flash-off", "13"),
                ("apple-ios-test", "14"),
            ] {
                fs::create_dir_all(project.join(pipeline).join(suite).join(job)).expect("suite");
            }
        }

        #[test]
        fn a_quiet_terminal_pipeline_is_removed_and_a_neighbor_stays() {
            let root = tempfile::tempdir().expect("temp");
            suite(root.path(), "2379059", 11_509_416);
            suite(root.path(), "50", 11_509_416);
            let server = serve(|path| {
                if path.contains("/pipelines/50") {
                    if path.contains("/jobs") {
                        return authority(
                            &serde_json::json!([super::job_json(
                                11_509_416,
                                "apple:ios-test-build",
                                "running",
                                false,
                                50,
                                "running"
                            )])
                            .to_string(),
                        );
                    }
                    if path.contains("/bridges") {
                        return authority("[]");
                    }
                    return authority(&pipeline_json(50, "running", OLD));
                }
                super::standard(path)
            });
            let token = token_file(root.path(), TOKEN);
            let config = configured(root.path(), &server.origin, &token, 60);
            prune(&config, &process(root.path()), false).expect("remove the quiet pipeline");
            let project = root.path().join("workspaces/gitlab/group/project");
            assert!(!project.join("2379059").exists());
            assert!(!project.join(".retiring-2379059").exists());
            assert!(project.join("50").exists());
            assert!(project.exists());
        }

        #[test]
        fn matching_multi_suite_checkouts_retire_together() {
            let root = tempfile::tempdir().expect("temp");
            let project = root.path().join("workspaces/gitlab/group/project");
            write_multi_suite(&project, "2379059");
            let server = serve(multi_suite_gitlab);
            let token = token_file(root.path(), TOKEN);
            let config = configured(root.path(), &server.origin, &token, 60);
            prune(&config, &process(root.path()), false)
                .expect("remove matching multi-suite checkout");
            assert!(!project.join("2379059").exists());
            assert!(!project.join(".retiring-2379059").exists());
        }

        #[test]
        fn a_cross_suite_producer_keeps_the_pipeline_checkout() {
            let root = tempfile::tempdir().expect("temp");
            let checkout = root
                .path()
                .join("workspaces/gitlab/group/project/2379059/apple-safari/11");
            fs::create_dir_all(&checkout).expect("safari checkout");
            let server = serve(multi_suite_gitlab);
            let token = token_file(root.path(), TOKEN);
            let config = configured(root.path(), &server.origin, &token, 60);
            prune(&config, &process(root.path()), false).expect("cross-suite bind retains");
            assert!(checkout.exists());
        }

        #[test]
        fn interrupted_multi_suite_retirement_keeps_suite_binding() {
            let root = tempfile::tempdir().expect("temp");
            let project = root.path().join("workspaces/gitlab/group/project");
            write_multi_suite(&project, ".retiring-2379059");
            let server = serve(multi_suite_gitlab);
            let token = token_file(root.path(), TOKEN);
            let config = configured(root.path(), &server.origin, &token, 60);
            prune(&config, &process(root.path()), false).expect("finish multi-suite retirement");
            assert!(!project.join(".retiring-2379059").exists());
            assert!(project.exists());
        }

        #[test]
        fn an_interrupted_retirement_is_removed_after_the_same_checks() {
            let root = tempfile::tempdir().expect("temp");
            let project = root.path().join("workspaces/gitlab/group/project");
            fs::create_dir_all(project.join(".retiring-2379059/apple-ios-test/11509416"))
                .expect("retired");
            let server = serve(super::standard);
            let token = token_file(root.path(), TOKEN);
            let config = configured(root.path(), &server.origin, &token, 60);
            prune(&config, &process(root.path()), false).expect("finish retirement");
            assert!(!project.join(".retiring-2379059").exists());
            assert!(project.exists());
        }

        #[test]
        fn partial_retirement_and_a_later_retry_are_reclaimed_in_order() {
            let root = tempfile::tempdir().unwrap();
            let project = root.path().join("workspaces/gitlab/group/project");
            fs::create_dir_all(project.join(".retiring-2379059")).unwrap();
            suite(root.path(), "2379059", 11_509_416);
            let server = serve(super::standard);
            let token = token_file(root.path(), TOKEN);
            let config = configured(root.path(), &server.origin, &token, 60);
            prune(&config, &process(root.path()), false).unwrap();
            assert!(!project.join(".retiring-2379059").exists());
            assert!(project.join("2379059").exists());
            prune(&config, &process(root.path()), false).unwrap();
            assert!(!project.join("2379059").exists());
        }

        #[test]
        fn an_open_file_keeps_a_finished_pipeline() {
            let root = tempfile::tempdir().expect("temp");
            let producer = suite(root.path(), "2379059", 11_509_416);
            let open = producer.join("open");
            fs::write(&open, b"x").expect("file");
            let child = Kill(
                std::process::Command::new("/bin/sleep")
                    .arg("30")
                    .stdin(fs::File::open(&open).expect("open"))
                    .spawn()
                    .expect("sleep"),
            );
            let server = serve(super::standard);
            let token = token_file(root.path(), TOKEN);
            let config = configured(root.path(), &server.origin, &token, 60);
            prune(&config, &process(root.path()), false).expect("open file retains");
            assert!(
                root.path()
                    .join("workspaces/gitlab/group/project/2379059")
                    .exists()
            );
            drop(child);
        }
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
    let deadline = Instant::now() + Duration::from_secs(10);
    let directory = tempfile::tempdir().unwrap();
    assert_eq!(
        super::checkout_retention(directory.path(), &[], false, deadline).unwrap(),
        Duration::ZERO
    );
    let target = directory.path().join("apple-ios-test/target");
    fs::create_dir_all(&target).unwrap();
    fs::write(target.join(consts::IOS_BUILD_RETENTION_MARKER), "published").unwrap();
    let unfinished = [job(
        21,
        consts::IOS_TEST_CONSUMER_JOB,
        "skipped",
        false,
        None,
        "success",
    )];
    let finished = [job(
        21,
        consts::IOS_TEST_CONSUMER_JOB,
        "success",
        false,
        Some(OLD),
        "success",
    )];
    let retention =
        super::checkout_retention(directory.path(), &unfinished, false, deadline).unwrap();
    assert_eq!(retention, consts::IOS_BUILD_RETENTION);
    assert_eq!(
        super::checkout_retention(directory.path(), &unfinished, true, deadline).unwrap(),
        Duration::ZERO
    );
    assert_eq!(
        super::checkout_retention(directory.path(), &finished, false, deadline).unwrap(),
        Duration::ZERO
    );
    assert_eq!(
        super::checkout_retention(directory.path(), &[], false, deadline).unwrap(),
        Duration::ZERO
    );
    for (path, consumer) in [
        (
            ".ci-artifacts/apple-test/receipt.json",
            consts::APPLE_TEST_CONSUMER_JOB,
        ),
        (
            "apple-safari/7/.ci-artifacts/apple-safari/receipt.json",
            consts::APPLE_SAFARI_CONSUMER_JOB,
        ),
        (
            "apple-test-flash-off/8/.ci-artifacts/apple-test-flash-off/receipt.json",
            consts::APPLE_TEST_FLASH_OFF_CONSUMER_JOB,
        ),
    ] {
        let handoff = tempfile::tempdir().unwrap();
        let receipt = handoff.path().join(path);
        fs::create_dir_all(receipt.parent().unwrap()).unwrap();
        fs::write(receipt, "{}").unwrap();
        let finished = [job(21, consumer, "success", false, Some(OLD), "success")];
        let unfinished = [job(21, consumer, "skipped", false, None, "success")];
        assert_eq!(
            super::checkout_retention(handoff.path(), &finished, false, deadline).unwrap(),
            Duration::ZERO,
            "a finished consumer adds no receipt lease"
        );
        assert_eq!(
            super::checkout_retention(handoff.path(), &unfinished, false, deadline).unwrap(),
            consts::PREBUILT_TEST_RETENTION,
            "an unfinished consumer keeps the receipt lease"
        );
        assert_eq!(
            super::checkout_retention(handoff.path(), &unfinished, true, deadline).unwrap(),
            Duration::ZERO,
            "Soft pressure drops an unfinished receipt lease"
        );
        assert_eq!(
            super::checkout_retention(handoff.path(), &[], false, deadline).unwrap(),
            Duration::ZERO,
            "a receipt with no consumer job adds no lease"
        );
    }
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
