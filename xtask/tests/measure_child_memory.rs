#![cfg(target_os = "macos")]

use std::{
    env,
    ffi::OsString,
    fs,
    os::unix::{ffi::OsStringExt as _, process::ExitStatusExt as _},
    path::Path,
    process::{Command, Output},
    time::Duration,
};

use kithara_test_utils::kithara;
use nix::{errno::Errno, sys::signal::kill, unistd::Pid};
use serde_json::{Value, json};

fn bin_exe_xtask() -> OsString {
    env::var_os("CARGO_BIN_EXE_xtask")
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| env!("CARGO_BIN_EXE_xtask").into())
}

fn observer(path: &Path) -> Command {
    let mut command = Command::new(bin_exe_xtask());
    command
        .arg("measure-child")
        .arg("--memory-samples")
        .arg(path)
        .args(["--sample-interval-ms", "1", "--"])
        .current_dir("/");
    command
}

#[kithara::hang_watchdog(timeout = Duration::from_secs(20))]
fn execute(command: &mut Command) -> Output {
    command.output().expect("run sampled native child")
}

fn records(path: &Path) -> Vec<Value> {
    fs::read_to_string(path)
        .expect("OS observations")
        .lines()
        .map(|line| serde_json::from_str(line).expect("complete JSONL record"))
        .collect()
}

fn record<'a>(records: &'a [Value], kind: &str) -> &'a Value {
    let selected: Vec<_> = records
        .iter()
        .filter(|value| value["kind"] == kind)
        .collect();
    assert_eq!(selected.len(), 1, "one {kind} record: {records:?}");
    selected[0]
}

fn timing(output: &Output) {
    let stderr = String::from_utf8_lossy(&output.stderr);
    let rows: Vec<_> = stderr
        .lines()
        .filter_map(|line| line.strip_prefix("KITHARA_NATIVE_TIMING "))
        .collect();
    assert_eq!(rows.len(), 1, "{stderr}");
    let value: Value = serde_json::from_str(rows[0]).expect("native timing JSON");
    assert!(value["child_pid"].as_u64().expect("child PID") > 0);
}

#[kithara::test(platform = apple, native, flash(false), timeout(Long))]
#[case::short_success("/usr/bin/true", "", Some(0), None)]
#[case::nonzero_exit("/bin/sh", "exit 7", Some(7), None)]
#[case::signal_term("/bin/sh", "kill -TERM $$", None, Some(15))]
#[case::signal_kill("/bin/sh", "kill -KILL $$", None, Some(9))]
fn sampling_preserves_short_child_outcomes(
    #[case] program: &str,
    #[case] script: &str,
    #[case] code: Option<i32>,
    #[case] signal: Option<i32>,
) {
    let directory = tempfile::tempdir().expect("evidence directory");
    let path = directory.path().join("run.host");
    let mut command = observer(&path);
    command.arg(program);
    let mut expected = vec![program];
    if !script.is_empty() {
        command.args(["-c", script]);
        expected.extend(["-c", script]);
    }
    let output = execute(&mut command);
    assert_eq!(output.status.code(), code, "{output:?}");
    assert_eq!(output.status.signal(), signal, "{output:?}");
    timing(&output);
    let observations = records(&path);
    let start = record(&observations, "start");
    assert_eq!(start["command"], json!(expected));
    assert_eq!(start["schema_version"], 2);
    assert!(start.get("criterion_home").is_none());
    assert!(start.get("exit_poll_interval_ns").is_none());
    let final_sample: Vec<_> = observations
        .iter()
        .filter(|value| {
            value["kind"] == "sample" && value["phase"] == "final_after_exit_before_reap"
        })
        .collect();
    assert_eq!(final_sample.len(), 1, "{observations:?}");
    assert!(
        final_sample[0]["lifetime_peak_physical_footprint_bytes"]
            .as_u64()
            .expect("kernel lifetime footprint")
            > 0
    );
    assert_eq!(final_sample[0]["cpu_scope"], "sampled process only");
    let exit = record(&observations, "exit");
    assert_eq!(exit["exit_code"], json!(code));
    assert_eq!(exit["signal"], json!(signal));
    assert_eq!(exit["observations_complete"], true, "{output:?}");
    assert!(
        final_sample[0]["elapsed_ns"].as_u64().unwrap() >= exit["child_wall_ns"].as_u64().unwrap()
    );
    assert!(
        final_sample[0]["elapsed_ns"].as_u64().unwrap() <= exit["elapsed_ns"].as_u64().unwrap()
    );
    assert!(exit["samples"].as_u64().expect("sample count") >= 1);
    assert_eq!(
        exit["wait4_cpu_scope"],
        "direct child and descendants reaped by it"
    );
    assert!(directory.path().join("run.host.host").is_dir());
}

#[kithara::test(platform = apple, native, flash(false), timeout(Long))]
#[case::utf8(false)]
#[case::non_utf8(true)]
fn sampling_keeps_original_arguments_and_non_utf8_environment(#[case] raw: bool) {
    let directory = tempfile::tempdir().expect("evidence directory");
    let path = directory.path().join("run");
    let bytes = if raw {
        vec![0xff, b' ', b'x']
    } else {
        b"argument with spaces".to_vec()
    };
    let argument = OsString::from_vec(bytes.clone());
    let mut command = observer(&path);
    command
        .args(["/bin/sh", "-c", "printf '%s' \"$1\"", "child"])
        .arg(&argument);
    if raw {
        command.env("CRITERION_HOME", OsString::from_vec(vec![0xff]));
    }
    let output = execute(&mut command);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(output.stdout, bytes);
    timing(&output);
    let observations = records(&path);
    let start = record(&observations, "start");
    let expected = if raw {
        json!({"unix_bytes": bytes})
    } else {
        json!("argument with spaces")
    };
    assert_eq!(start["command"][4], expected);
    assert_eq!(
        record(&observations, "exit")["observations_complete"],
        true,
        "{output:?}"
    );
}

#[kithara::test(platform = apple, native, flash(false), timeout(Long))]
fn an_invalid_output_path_never_starts_the_child() {
    let directory = tempfile::tempdir().expect("evidence directory");
    let path = directory
        .path()
        .join("missing-parent")
        .join(OsString::from_vec(vec![b'r', 0xff]));
    assert!(!path.parent().unwrap().exists());
    let marker = directory.path().join("child-started");
    let output = execute(observer(&path).arg("/usr/bin/touch").arg(&marker));
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert!(!marker.exists());
    assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 0);
    assert!(!String::from_utf8_lossy(&output.stderr).contains("KITHARA_NATIVE_TIMING "));
}

#[kithara::test(platform = apple, native, flash(false), timeout(Long))]
fn observation_failure_kills_and_reaps_only_the_owned_child() {
    let directory = tempfile::tempdir().expect("evidence directory");
    let path = directory.path().join("failure.jsonl");
    let output = execute(
        observer(&path)
            .args([
                "/bin/sh",
                "-c",
                "mv \"$1.host\" \"$1.moved\"; exec /bin/sleep 60",
                "child",
            ])
            .arg(&path),
    );
    assert_eq!(output.status.signal(), Some(9), "{output:?}");
    timing(&output);
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("KITHARA_NATIVE_OBSERVATION_INCOMPLETE")
    );
    let observations = records(&path);
    let pid = i32::try_from(
        record(&observations, "start")["child_pid"]
            .as_u64()
            .expect("owned child PID"),
    )
    .expect("native PID");
    assert_eq!(kill(Pid::from_raw(pid), None), Err(Errno::ESRCH));
    let exit = record(&observations, "exit");
    assert_eq!(exit["signal"], 9);
    assert_eq!(exit["observations_complete"], false);
}

#[kithara::test(platform = apple, native, flash(false), timeout(Long))]
fn incomplete_initialization_can_retry_without_overwriting_existing_data() {
    let directory = tempfile::tempdir().expect("evidence directory");
    let path = directory.path().join("run.host");
    let host = directory.path().join("run.host.host");
    fs::create_dir(&host).expect("preexisting raw directory");
    fs::write(host.join("original"), b"evidence").expect("original evidence");
    let failed = execute(observer(&path).arg("/usr/bin/true"));
    assert!(!failed.status.success());
    assert!(!path.exists());
    assert_eq!(
        fs::read(host.join("original")).expect("retained evidence"),
        b"evidence"
    );
    fs::rename(&host, directory.path().join("preexisting")).expect("retain preexisting directory");
    let output = execute(observer(&path).arg("/usr/bin/true"));
    assert!(output.status.success(), "{output:?}");
    let original = fs::read(&path).expect("completed evidence");
    let refused = execute(observer(&path).arg("/usr/bin/true"));
    assert!(!refused.status.success());
    assert_eq!(fs::read(&path).expect("unchanged evidence"), original);
}

#[kithara::test(platform = apple, native, flash(false), timeout(Long))]
fn a_missing_child_releases_unpublished_output_paths() {
    let directory = tempfile::tempdir().expect("evidence directory");
    let path = directory.path().join("missing.jsonl");
    let output = execute(observer(&path).arg("/kithara-no-such-measured-command"));
    assert!(!output.status.success());
    assert!(!path.exists());
    assert!(!directory.path().join("missing.jsonl.host").exists());
    assert!(!String::from_utf8_lossy(&output.stderr).contains("KITHARA_NATIVE_TIMING "));
}
