#![cfg(all(not(target_arch = "wasm32"), not(miri)))]

use std::{
    env, fs,
    io::Read as _,
    path::{Path, PathBuf},
    process::{Command, ExitStatus, Stdio},
    thread,
};

use assert_no_alloc::{AllocDisabler, assert_no_alloc};
use kithara_platform::time::{Duration, WallInstant};
use kithara_test_utils::{TestBudget, kithara};

#[global_allocator]
static ALLOCATOR: AllocDisabler = AllocDisabler;

#[test]
fn wall_budgets_follow_the_process_environment() {
    const ENV: [&str; 5] = [
        "KITHARA_TEST_FLASH_TIMEOUT_SECS",
        "KITHARA_TEST_QUICK_TIMEOUT_SECS",
        "KITHARA_TEST_LONG_TIMEOUT_SECS",
        "KITHARA_TEST_HEAVY_TIMEOUT_SECS",
        "KITHARA_TEST_NETWORK_TIMEOUT_SECS",
    ];

    if let Ok(value) = env::var("KITHARA_BUDGET_TEST_CASE") {
        kithara_test_utils::test::setup_tracing();
        let override_secs = value.parse::<u64>().ok().filter(|secs| *secs > 0);
        for (index, tier) in [
            TestBudget::Quick,
            TestBudget::Long,
            TestBudget::Heavy,
            TestBudget::Network,
        ]
        .into_iter()
        .enumerate()
        {
            for flash in [false, true] {
                let default_secs = tier.timeout(flash).as_secs();
                let expected = override_secs.map_or(default_secs, |secs| {
                    let instrumented = cfg!(any(coverage, rtsan, target_os = "android"));
                    let configured = secs
                        + if flash && !instrumented {
                            0
                        } else {
                            index as u64 + 1
                        };
                    if instrumented {
                        configured.max(default_secs)
                    } else {
                        configured
                    }
                });
                let timeout = assert_no_alloc(|| tier.wall_timeout(flash));
                assert_eq!(timeout, Duration::from_secs(expected));
            }
        }
        return;
    }
    for value in ["unset", "3", "610", "0", "invalid", "18446744073709551616"] {
        let mut command = Command::new(env::current_exe().expect("test executable"));
        command.args(["--exact", "wall_budgets_follow_the_process_environment"]);
        command.env("KITHARA_BUDGET_TEST_CASE", value);
        for (index, name) in ENV.into_iter().enumerate() {
            command.env_remove(name);
            if value != "unset" {
                command.env(
                    name,
                    value
                        .parse::<u64>()
                        .ok()
                        .filter(|secs| *secs > 0)
                        .map_or_else(
                            || value.to_owned(),
                            |secs| (secs + index as u64).to_string(),
                        ),
                );
            }
        }
        assert!(
            command.status().expect("run budget child").success(),
            "{value}"
        );
    }
}

#[test]
fn hard_timeout_report_returns_while_stderr_is_locked() {
    let stderr = std::io::stderr();
    let locked = stderr.lock();
    let (returned, result) = std::sync::mpsc::channel();
    let caller = thread::spawn(move || {
        let note =
            kithara_test_utils::hang::record_test_hang("hard-timeout", "locked stderr regression");
        returned.send(note).expect("report hard-timeout handoff");
    });
    let outcome = result.recv_timeout(Duration::from_secs(1));
    drop(locked);
    caller.join().expect("hard-timeout caller");
    assert_eq!(outcome, Ok(None), "stderr blocked the abort path");
}

const WALL_SECS: u64 = 1;
const ABORT_SLACK: Duration = Duration::from_secs(2);

fn hard_deadline() -> Duration {
    const GRACE_SECS: u64 = 3;

    let floor = if cfg!(any(coverage, rtsan, target_os = "android")) {
        TestBudget::Quick.timeout(false)
    } else {
        Duration::ZERO
    };
    Duration::from_secs(WALL_SECS).max(floor) + Duration::from_secs(GRACE_SECS)
}

fn child_limit() -> Duration {
    hard_deadline() + Duration::from_secs(4)
}

struct ChildRun {
    status: ExitStatus,
    elapsed: Duration,
    stderr: String,
    dump_seen_while_running: bool,
    dump_path: Option<PathBuf>,
}

fn hard_timeout_dump(dir: &Path) -> Option<PathBuf> {
    let entries = fs::read_dir(dir).ok()?;
    entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .find(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| {
                    name.starts_with("kithara-hang-hard-timeout-") && name.ends_with(".json")
                })
        })
}

fn run_child(name: &str, dump_dir: &Path, limit: Duration) -> ChildRun {
    const POLL: Duration = Duration::from_millis(10);

    let mut command = Command::new(env::current_exe().expect("hard-timeout test executable"));
    command.args(["--exact", name, "--ignored", "--nocapture"]);
    command.env("KITHARA_TEST_QUICK_TIMEOUT_SECS", WALL_SECS.to_string());
    command.env("KITHARA_TEST_FLASH_TIMEOUT_SECS", WALL_SECS.to_string());
    command.env("KITHARA_HANG_DUMP_DIR", dump_dir);
    command.env_remove("KITHARA_HANG_PREKILL_SECS");
    command.stdout(Stdio::null());
    command.stderr(Stdio::piped());

    let started = WallInstant::now();
    let mut child = command.spawn().expect("spawn hard-timeout child");
    let mut dump_seen_while_running = false;
    let mut dump_path = None;

    let status = loop {
        if let Some(status) = child.try_wait().expect("poll hard-timeout child") {
            break status;
        }
        if dump_path.is_none()
            && let Some(path) = hard_timeout_dump(dump_dir)
        {
            dump_path = Some(path);
            dump_seen_while_running = true;
        }
        if started.elapsed() >= limit {
            let _ = child.kill();
            let _ = child.wait();
            panic!("{name} stayed alive past {limit:?}");
        }
        thread::sleep(POLL);
    };

    let mut stderr = Vec::new();
    if let Some(mut pipe) = child.stderr.take() {
        pipe.read_to_end(&mut stderr).expect("read child stderr");
    }
    if dump_path.is_none() {
        dump_path = hard_timeout_dump(dump_dir);
    }
    ChildRun {
        status,
        elapsed: started.elapsed(),
        stderr: String::from_utf8_lossy(&stderr).into_owned(),
        dump_seen_while_running,
        dump_path,
    }
}

fn assert_aborted(status: ExitStatus) {
    assert!(
        !status.success(),
        "hard timeout must not succeed: {status:?}"
    );
}

fn assert_aborted_on_deadline(run: &ChildRun) {
    assert_aborted(run.status);
    assert!(
        run.elapsed >= hard_deadline(),
        "abort must not beat the hard deadline: {:?}",
        run.elapsed
    );
    assert!(
        run.elapsed < hard_deadline() + ABORT_SLACK,
        "abort left the original deadline: {:?}",
        run.elapsed
    );
}

#[test]
fn hard_timeout_delivers_evidence_before_abort() {
    let dump_dir = tempfile::tempdir().expect("dump dir");
    let run = run_child(
        "hard_timeout_child_blocks_runtime",
        dump_dir.path(),
        child_limit(),
    );

    assert_aborted_on_deadline(&run);
    assert!(
        run.stderr.contains("HARD TIMEOUT"),
        "banner missing after abort: {}",
        run.stderr
    );
    assert!(
        run.stderr.contains("hard_timeout_child_blocks_runtime"),
        "diagnostic must name the hung test: {}",
        run.stderr
    );
    assert!(
        run.stderr.contains("test body or unwind still running"),
        "the banner must identify the blocked phase: {}",
        run.stderr
    );
    if cfg!(feature = "hang") {
        let dump = run.dump_path.expect("hard-timeout JSON dump");
        let body = fs::read_to_string(&dump).expect("dump body");
        let parsed: serde_json::Value = serde_json::from_str(&body).expect("dump JSON");
        assert_eq!(parsed["schema"], "kithara.hang.v1");
        assert_eq!(parsed["label"], "hard-timeout");
        assert!(
            parsed["diagnostic"]
                .as_str()
                .is_some_and(
                    |diagnostic| diagnostic.contains("hard_timeout_child_blocks_runtime")
                        && diagnostic.contains("test body or unwind still running")
                ),
            "{parsed}"
        );
        assert!(
            run.dump_seen_while_running,
            "dump must appear before abort: {}",
            dump.display()
        );
    }
}

#[test]
fn hard_timeout_aborts_while_stderr_is_locked() {
    let dump_dir = tempfile::tempdir().expect("dump dir");
    let run = run_child(
        "hard_timeout_child_blocks_runtime_with_locked_stderr",
        dump_dir.path(),
        child_limit(),
    );

    assert_aborted_on_deadline(&run);
}

#[test]
fn hard_timeout_watchdog_disarms_after_normal_completion() {
    let dump_dir = tempfile::tempdir().expect("dump dir");
    let run = run_child(
        "hard_timeout_child_observes_completed_wrapper",
        dump_dir.path(),
        child_limit(),
    );

    assert!(
        run.status.success(),
        "completed child must pass: {:?} {}",
        run.status,
        run.stderr
    );
    assert!(
        hard_timeout_dump(dump_dir.path()).is_none(),
        "a finished test must not write a hard-timeout dump"
    );
    assert!(
        !run.stderr.contains("HARD TIMEOUT"),
        "a finished test must not print the hard-timeout banner: {}",
        run.stderr
    );
}

#[kithara::test(tokio, timeout(Quick), flash(false))]
#[ignore = "run: just test run --lane=harness '--narrow=package(=kithara-test-utils) & test(=hard_timeout_delivers_evidence_before_abort)'"]
async fn hard_timeout_child_blocks_runtime() {
    loop {
        thread::park();
    }
}

#[kithara::test(tokio, timeout(Quick), flash(false))]
#[ignore = "run: just test run --lane=harness '--narrow=package(=kithara-test-utils) & test(=hard_timeout_aborts_while_stderr_is_locked)'"]
async fn hard_timeout_child_blocks_runtime_with_locked_stderr() {
    let stderr = std::io::stderr();
    let _locked = stderr.lock();
    loop {
        thread::park();
    }
}

#[kithara::test(tokio, timeout(Quick), flash(false))]
#[ignore = "run: just test run --lane=harness '--narrow=package(=kithara-test-utils) & test(=hard_timeout_watchdog_disarms_after_normal_completion)'"]
async fn hard_timeout_child_completes() {}

#[test]
#[ignore = "run: just test run --lane=harness '--narrow=package(=kithara-test-utils) & test(=hard_timeout_watchdog_disarms_after_normal_completion)'"]
fn hard_timeout_child_observes_completed_wrapper() {
    hard_timeout_child_completes();
    thread::sleep(hard_deadline() + Duration::from_secs(1));
}
