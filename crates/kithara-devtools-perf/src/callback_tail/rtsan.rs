//! `RTSan` + `DTrace` admission for the native outer audio callback boundary and
//! its enabled raw USDT emitter.
//!
//! `just test rtsan-callback-tail` delegates here, so the whole flow is typed
//! Rust: the macOS/`dtrace`/symbolizer admission, the `RTSan` build, the Cargo
//! artifact lookup, the DOF section check, the nextest inventory, the positive
//! and negative `RTSan` controls, and the `KTH_CB` records each enabled run must
//! publish. A registered but disabled emitter, or a host where `dtrace` cannot
//! attach, records nothing and fails; there is no tracing fallback.

use std::{
    env,
    ffi::{OsStr, OsString},
    fs,
    io::{self, BufReader},
    path::{Path, PathBuf},
    process::{Command, ExitStatus},
    time::Duration,
};

use anyhow::{Context, Error, Result, anyhow, bail, ensure};
use cargo_metadata::{Message, TargetKind};
use kithara_devtools_context::common::process::{
    ProcessError, ProcessRequest, run_process_with_env,
};

use super::{
    collector::{dtrace_script, parse_dtrace_line, verify_event_log},
    model::RawProbeEvent,
};
use crate::consts;

/// Module path every admitted operation test lives under.
const TEST_MODULE: &str = "session::native_engine::cpal::tests::";
/// Package the `RTSan` lib-test binary and the nextest inventory come from.
const HOST_PACKAGE: &str = "kithara-host";
/// Cargo target name of the `RTSan` lib-test binary.
const HOST_TARGET_NAME: &str = "kithara_host";
/// Feature that puts the raw USDT wire into the binary under test.
const HOST_USDT_FEATURE: &str = "kithara-host/usdt";
/// Mach-O section that carries the provider's DOF.
const DOF_SECTION: &str = "sectname __dof_kithara";
/// Geometry every admitted case renders at.
const ADMITTED_RATE: u64 = 48_000;
const ADMITTED_CHANNELS: u64 = 2;
/// `SampleFormatCode` of the F32 device path.
const FORMAT_F32: u64 = 1;
/// `SampleFormatCode` of the I16 converted device path.
const FORMAT_I16: u64 = 3;

const BUILD_TIMEOUT: Duration = Duration::from_secs(1_800);
const LIST_TIMEOUT: Duration = Duration::from_secs(900);
const RUN_TIMEOUT: Duration = Duration::from_secs(1_800);
const PROBE_TIMEOUT: Duration = Duration::from_secs(120);
const COLLECT_TIMEOUT: Duration = Duration::from_secs(900);

/// The enabled records one admitted run must publish, interval by interval.
///
/// `end_subchunks` counts chunks whose samples reached the device buffer, so an
/// end record emitted before the trailing conversion closes publishes a smaller
/// count and is rejected here.
#[derive(Clone, Copy, Debug)]
pub(super) struct EnabledRecords {
    pub(super) format_code: u64,
    pub(super) begin_frames: &'static [u64],
    pub(super) end_subchunks: &'static [u64],
}

impl EnabledRecords {
    fn intervals(&self) -> u64 {
        u64::try_from(self.begin_frames.len()).unwrap_or(u64::MAX)
    }
}

/// One admitted operation test and the records its enabled run must publish.
#[derive(Clone, Copy, Debug)]
struct AdmittedCase {
    test: &'static str,
    records: EnabledRecords,
}

/// Positive cases: each runs under the `RTSan` guard and then again under
/// `dtrace`, where its event log must hold exactly these enabled records.
const POSITIVE_CASES: &[AdmittedCase] = &[
    AdmittedCase {
        test: "f32_output_callback_and_enabled_raw_emitter_are_rt_safe_without_permit",
        records: EnabledRecords {
            format_code: FORMAT_F32,
            begin_frames: &[128, 256, 512],
            end_subchunks: &[1, 1, 1],
        },
    },
    AdmittedCase {
        test: "converted_output_callback_covers_whole_invocation_and_is_rt_safe_without_permit",
        records: EnabledRecords {
            format_code: FORMAT_I16,
            begin_frames: &[512],
            end_subchunks: &[4],
        },
    },
    AdmittedCase {
        test: "converted_output_converts_a_trailing_partial_chunk_before_its_end_record",
        records: EnabledRecords {
            format_code: FORMAT_I16,
            begin_frames: &[500],
            end_subchunks: &[4],
        },
    },
    AdmittedCase {
        test: "enabled_raw_emitter_retains_underflow_inference_and_event_clock_controls",
        records: EnabledRecords {
            format_code: FORMAT_F32,
            begin_frames: &[480],
            end_subchunks: &[1],
        },
    },
];

/// The deliberately forbidden allocation: it must abort under the guard, both
/// on its own and again with the emitter enabled.
const NEGATIVE_TEST: &str =
    "deliberate_forbidden_allocation_in_callback_fixture_aborts_under_rtsan";
const NEGATIVE_RECORDS: EnabledRecords = EnabledRecords {
    format_code: FORMAT_F32,
    begin_frames: &[128],
    end_subchunks: &[1],
};

/// A registered emitter that runs no invocation: zero records must be rejected.
const SILENT_TEST: &str = "a_registered_emitter_publishes_no_record_without_an_invocation";
/// An emitter that never registers: it cannot be enabled at all.
const UNREGISTERED_TEST: &str = "an_unsupported_pause_disables_pausing_for_the_stream";

/// Run the whole admission flow from `root`.
///
/// # Errors
///
/// Returns an error when the host is unsupported, a control does not execute,
/// the guard does not abort, or an enabled run does not publish the expected
/// records.
pub(super) fn run_admission(root: &Path) -> Result<()> {
    ensure!(
        env::consts::OS == "macos",
        "rtsan-callback-tail requires macOS + USDT"
    );
    ensure!(
        tool_path("dtrace").is_some(),
        "rtsan-callback-tail requires `dtrace` to admit the enabled emitter"
    );
    let target = host_target()?;
    let backend = Backend::select(&target)?;
    let rtsan_options = backend.runtime_options()?;
    let logs = tempfile::TempDir::new().context("create admission log dir")?;
    let step = Step {
        root,
        logs: logs.path(),
    };
    let binary = build_test_binary(&step, &backend, &target)?;
    check_inventory(&step, &backend, &target)?;
    run_positive(&step, &backend, &target, &rtsan_options)?;
    run_negative(&step, &backend, &target, &rtsan_options)?;
    admit_enabled_records(&step, &binary, &backend, &rtsan_options)?;
    println!("rtsan-callback-tail admitted the enabled raw emitter");
    Ok(())
}

fn qualified(test: &str) -> String {
    format!("{TEST_MODULE}{test}")
}

fn admit_enabled_records(
    step: &Step<'_>,
    binary: &Path,
    backend: &Backend,
    rtsan_options: &str,
) -> Result<()> {
    let script = dtrace_script();
    for case in POSITIVE_CASES {
        admit_case(step, binary, &script, case, backend, rtsan_options)?;
    }
    run_enabled_negative(step, binary, &script, backend, rtsan_options)?;
    reject_zero_records(step, binary, &script, backend, rtsan_options)?;
    reject_unregistered(step, binary, &script, backend, rtsan_options)?;
    Ok(())
}

fn admit_case(
    step: &Step<'_>,
    binary: &Path,
    script: &str,
    case: &AdmittedCase,
    backend: &Backend,
    rtsan_options: &str,
) -> Result<()> {
    let outcome = attach(
        step,
        binary,
        script,
        &format!("--exact {} --nocapture", qualified(case.test)),
        case.test,
        backend,
        rtsan_options,
    )?;
    ensure!(
        outcome.run_log.contains("test result: ok. 1 passed"),
        "enabled run of {} did not pass under RTSan:\n{}\n{}",
        case.test,
        outcome.run_log,
        outcome.diag_log
    );
    verify_event_log(&outcome.events, &outcome.diag_log, case.records.intervals())
        .with_context(|| format!("enabled records of {}", case.test))?;
    verify_enabled_records(&outcome.events, &case.records)
        .with_context(|| format!("enabled-record geometry of {}", case.test))?;
    println!(
        "callback-tail enabled records verified: {} ({} intervals)",
        case.test,
        case.records.intervals()
    );
    Ok(())
}

/// Build the `RTSan` lib-test binary and return its executable path.
fn build_test_binary(step: &Step<'_>, backend: &Backend, target: &str) -> Result<PathBuf> {
    let args = backend.cargo_args(&[
        "test",
        "--no-run",
        "--message-format=json",
        "-p",
        HOST_PACKAGE,
        "--lib",
        "--features",
        HOST_USDT_FEATURE,
        "--target",
        target,
    ]);
    let jsonl = step.capture("build", "cargo", &args, &backend.build_env(), BUILD_TIMEOUT)?;
    let binary = parse_lib_test_executable(jsonl.as_bytes(), HOST_TARGET_NAME)?;
    ensure!(
        binary.is_file(),
        "RTSan lib-test binary {} does not exist",
        binary.display()
    );
    let binary_arg = binary.to_string_lossy().into_owned();
    let dof = step.capture(
        "dof",
        "otool",
        &["-l".to_owned(), binary_arg],
        &[],
        PROBE_TIMEOUT,
    )?;
    ensure!(
        dof.contains(DOF_SECTION),
        "missing {DOF_SECTION} DOF section in {}",
        binary.display()
    );
    Ok(binary)
}

fn check_inventory(step: &Step<'_>, backend: &Backend, target: &str) -> Result<()> {
    let args = backend.cargo_args(&[
        "nextest",
        "list",
        "--profile",
        "rtsan",
        "-p",
        HOST_PACKAGE,
        "--lib",
        "--features",
        HOST_USDT_FEATURE,
        "--target",
        target,
        "--run-ignored=all",
    ]);
    let inventory = step.capture(
        "inventory",
        "cargo",
        &args,
        &backend.build_env(),
        LIST_TIMEOUT,
    )?;
    for case in POSITIVE_CASES {
        ensure!(
            inventory.contains(&qualified(case.test)),
            "missing test: {}",
            case.test
        );
    }
    for test in [NEGATIVE_TEST, SILENT_TEST, UNREGISTERED_TEST] {
        ensure!(inventory.contains(&qualified(test)), "missing test: {test}");
    }
    Ok(())
}

fn run_positive(
    step: &Step<'_>,
    backend: &Backend,
    target: &str,
    rtsan_options: &str,
) -> Result<()> {
    let mut args = backend.nextest_run_args(target);
    for case in POSITIVE_CASES {
        args.push(case.test.to_owned());
    }
    let status = step.status(
        "positive",
        "cargo",
        &args,
        &backend.run_env(rtsan_options),
        RUN_TIMEOUT,
    )?;
    // nextest writes its status lines to stderr, so both streams are read.
    let stdout = step.read("positive", "stdout")?;
    let stderr = step.read("positive", "stderr")?;
    print!("{stdout}{stderr}");
    ensure!(
        status.success(),
        "positive RTSan controls did not pass:\n{stdout}\n{stderr}"
    );
    for case in POSITIVE_CASES {
        let name = qualified(case.test);
        ensure!(
            executed_pass(&stdout, &name) || executed_pass(&stderr, &name),
            "positive control did not execute: {}",
            case.test
        );
    }
    Ok(())
}

fn run_negative(
    step: &Step<'_>,
    backend: &Backend,
    target: &str,
    rtsan_options: &str,
) -> Result<()> {
    let mut args = backend.nextest_run_args(target);
    args.push("--run-ignored=only".to_owned());
    args.push(NEGATIVE_TEST.to_owned());
    let status = step.status(
        "negative",
        "cargo",
        &args,
        &backend.run_env(rtsan_options),
        RUN_TIMEOUT,
    )?;
    let stdout = step.read("negative", "stdout")?;
    let stderr = step.read("negative", "stderr")?;
    print!("{stdout}{stderr}");
    ensure!(!status.success(), "negative RTSan control did not fail");
    ensure!(
        stdout.contains(&qualified(NEGATIVE_TEST)) || stderr.contains(&qualified(NEGATIVE_TEST)),
        "negative RTSan control did not execute"
    );
    ensure!(
        stdout.contains("ERROR: RealtimeSanitizer") || stderr.contains("ERROR: RealtimeSanitizer"),
        "negative RTSan control did not abort under RealtimeSanitizer"
    );
    Ok(())
}

/// The forbidden allocation must still abort while the emitter is enabled, and
/// the invocation that precedes it must still have published its records.
fn run_enabled_negative(
    step: &Step<'_>,
    binary: &Path,
    script: &str,
    backend: &Backend,
    rtsan_options: &str,
) -> Result<()> {
    let outcome = attach(
        step,
        binary,
        script,
        &format!("--exact {} --nocapture --ignored", qualified(NEGATIVE_TEST)),
        NEGATIVE_TEST,
        backend,
        rtsan_options,
    )?;
    ensure!(
        outcome.run_log.contains("ERROR: RealtimeSanitizer")
            || outcome.diag_log.contains("ERROR: RealtimeSanitizer"),
        "the enabled negative control did not abort under RealtimeSanitizer:\n{}\n{}",
        outcome.run_log,
        outcome.diag_log
    );
    verify_event_log(
        &outcome.events,
        &outcome.diag_log,
        NEGATIVE_RECORDS.intervals(),
    )
    .context("enabled records of the negative control")?;
    verify_enabled_records(&outcome.events, &NEGATIVE_RECORDS)
        .context("enabled-record geometry of the negative control")?;
    println!("callback-tail enabled negative control aborted with its interval recorded");
    Ok(())
}

/// A registered emitter that runs no invocation records nothing, and zero
/// records must never be admitted as an enabled callback interval.
fn reject_zero_records(
    step: &Step<'_>,
    binary: &Path,
    script: &str,
    backend: &Backend,
    rtsan_options: &str,
) -> Result<()> {
    let outcome = attach(
        step,
        binary,
        script,
        &format!("--exact {} --nocapture", qualified(SILENT_TEST)),
        SILENT_TEST,
        backend,
        rtsan_options,
    )?;
    ensure!(
        outcome.run_log.contains("test result: ok. 1 passed"),
        "zero-record control did not pass:\n{}\n{}",
        outcome.run_log,
        outcome.diag_log
    );
    ensure!(
        outcome.records.is_empty(),
        "the zero-record control recorded {} callbacks",
        outcome.records.len()
    );
    ensure!(
        verify_event_log(&outcome.events, &outcome.diag_log, 1).is_err(),
        "an emitter without enabled records was admitted"
    );
    println!("callback-tail rejected an emitter with zero enabled records");
    Ok(())
}

/// An emitter that never registers cannot be enabled at all, so the same
/// admission must not accept it either. Only a `dtrace` that refused the probe
/// description counts as that rejection; a timeout, an unreadable log or a
/// traced command that did run is an error.
fn reject_unregistered(
    step: &Step<'_>,
    binary: &Path,
    script: &str,
    backend: &Backend,
    rtsan_options: &str,
) -> Result<()> {
    let args = format!("--exact {} --nocapture", qualified(UNREGISTERED_TEST));
    let run = run_dtrace(
        step,
        binary,
        script,
        &args,
        UNREGISTERED_TEST,
        backend,
        rtsan_options,
    )?;
    if !run.status.success() {
        ensure!(
            !run.run_log.contains("test result"),
            "dtrace ran {UNREGISTERED_TEST} and still failed:\n{}\n{}",
            run.run_log,
            run.diag_log
        );
        println!(
            "callback-tail rejected an emitter that never registers (dtrace could not attach)"
        );
        return Ok(());
    }
    ensure!(
        run.run_log.contains("test result: ok. 1 passed"),
        "unregistered control did not pass:\n{}\n{}",
        run.run_log,
        run.diag_log
    );
    ensure!(
        run.records.is_empty(),
        "the unregistered control recorded {} callbacks",
        run.records.len()
    );
    ensure!(
        verify_event_log(&run.events, &run.diag_log, 1).is_err(),
        "an unregistered emitter was admitted"
    );
    println!("callback-tail rejected an emitter that never registers");
    Ok(())
}

/// One `dtrace` run against the RTSan-built binary, before its status is read.
struct DtraceRun {
    status: ExitStatus,
    events: String,
    run_log: String,
    diag_log: String,
    records: Vec<RawProbeEvent>,
}

/// Escape one word of a `dtrace -c` command. `dtrace` splits that string
/// itself and runs no shell, so quoting a word would reach `exec` literally.
pub(super) fn dtrace_word(word: &str) -> String {
    let mut escaped = String::with_capacity(word.len());
    for ch in word.chars() {
        if matches!(ch, '\\' | ' ' | '\t' | '\n' | '\r' | '\x0b' | '\x0c') {
            escaped.push('\\');
        }
        escaped.push(ch);
    }
    escaped
}

/// Build the `-c` command `dtrace` runs for one operation test.
pub(super) fn dtrace_command(binary: &Path, test_args: &str) -> String {
    format!("{} {test_args}", dtrace_word(&binary.to_string_lossy()))
}

fn attach(
    step: &Step<'_>,
    binary: &Path,
    script: &str,
    test_args: &str,
    tag: &str,
    backend: &Backend,
    rtsan_options: &str,
) -> Result<DtraceRun> {
    let run = run_dtrace(step, binary, script, test_args, tag, backend, rtsan_options)?;
    ensure!(
        run.status.success(),
        "dtrace could not attach: enabled emitter unavailable for {tag}:\n{}\n{}",
        run.run_log,
        run.diag_log
    );
    Ok(run)
}

/// Run one operation test under `dtrace`. Only a spawn failure, a timeout, an
/// unreadable log or a malformed record fails here; a non-zero `dtrace` status
/// is the caller's to interpret.
fn run_dtrace(
    step: &Step<'_>,
    binary: &Path,
    script: &str,
    test_args: &str,
    tag: &str,
    backend: &Backend,
    rtsan_options: &str,
) -> Result<DtraceRun> {
    let events_path = step.logs.join(format!("{tag}.events.log"));
    let events_arg = events_path.to_string_lossy().into_owned();
    let args = vec![
        "-q".to_owned(),
        "-o".to_owned(),
        events_arg,
        "-n".to_owned(),
        script.to_owned(),
        "-c".to_owned(),
        dtrace_command(binary, test_args),
    ];
    let status = step.status(
        tag,
        "dtrace",
        &args,
        &backend.run_env(rtsan_options),
        COLLECT_TIMEOUT,
    )?;
    let run_log = step.read(tag, "stdout")?;
    let diag_log = step.read(tag, "stderr")?;
    let events = match fs::read_to_string(&events_path) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => String::new(),
        Err(error) => {
            return Err(
                Error::new(error).context(format!("read event log {}", events_path.display()))
            );
        }
    };
    let mut records = Vec::new();
    for line in events.lines() {
        if let Some(event) = parse_dtrace_line(line)? {
            records.push(event);
        }
    }
    Ok(DtraceRun {
        status,
        events,
        run_log,
        diag_log,
        records,
    })
}

/// Verify the enabled `KTH_CB` records of one admitted run: interval count,
/// per-interval geometry, and begin/end ordering.
///
/// # Errors
///
/// Returns an error when the log holds a different number of intervals, a
/// geometry the case does not declare, an interleaved or inverted interval, a
/// pair from another stream, an out-of-order sequence, or any stream-error
/// record.
pub(super) fn verify_enabled_records(log: &str, expect: &EnabledRecords) -> Result<()> {
    let rows = parse_rows(log)?;
    let begins = records_of(&rows, consts::OP_OUTPUT_CALLBACK_BEGIN);
    let ends = records_of(&rows, consts::OP_OUTPUT_CALLBACK_END);
    let errors = records_of(&rows, consts::OP_OUTPUT_STREAM_ERROR).len();
    ensure!(errors == 0, "{errors} stream error records");
    ensure!(
        begins.len() == expect.begin_frames.len() && ends.len() == expect.end_subchunks.len(),
        "expected {} begin/end records, got {}/{}",
        expect.begin_frames.len(),
        begins.len(),
        ends.len()
    );
    let mut previous_end: Option<u64> = None;
    for (index, (begin, end)) in begins.iter().zip(ends.iter()).enumerate() {
        check_interval(index, begin, end, expect, previous_end)?;
        previous_end = Some(end.ts);
    }
    Ok(())
}

fn parse_rows(log: &str) -> Result<Vec<RawProbeEvent>> {
    let mut rows = Vec::new();
    for line in log.lines() {
        if let Some(event) = parse_dtrace_line(line)? {
            rows.push(event);
        }
    }
    rows.sort_by_key(|event| event.ts);
    Ok(rows)
}

fn records_of(rows: &[RawProbeEvent], op: u64) -> Vec<&RawProbeEvent> {
    rows.iter().filter(|event| event.op == op).collect()
}

fn check_interval(
    index: usize,
    begin: &RawProbeEvent,
    end: &RawProbeEvent,
    expect: &EnabledRecords,
    previous_end: Option<u64>,
) -> Result<()> {
    let [stream, seq, frames, rate, packed] = begin.args;
    let [end_stream, end_seq, end_frames, flags, _] = end.args;
    let label = format!("interval {index}");
    ensure!(begin.ts <= end.ts, "{label}: end precedes begin");
    if let Some(previous) = previous_end {
        ensure!(previous <= begin.ts, "{label}: intervals interleave");
    }
    ensure!(
        stream == end_stream,
        "{label}: begin/end streams {stream}/{end_stream} differ"
    );
    ensure!(
        seq == end_seq && frames == end_frames,
        "{label}: begin/end sequence or frames differ"
    );
    let want_seq = u64::try_from(index + 1).unwrap_or(u64::MAX);
    ensure!(seq == want_seq, "{label}: sequence {seq} != {want_seq}");
    let want_frames = expect.begin_frames[index];
    ensure!(
        frames == want_frames,
        "{label}: begin frames {frames} != {want_frames}"
    );
    ensure!(
        rate == ADMITTED_RATE,
        "{label}: begin rate {rate} != {ADMITTED_RATE}"
    );
    let channels = (packed >> consts::CALLBACK_GEOMETRY_CHANNELS_SHIFT)
        & consts::CALLBACK_GEOMETRY_FORMAT_MASK;
    let format = packed & consts::CALLBACK_GEOMETRY_FORMAT_MASK;
    ensure!(
        channels == ADMITTED_CHANNELS,
        "{label}: begin channels {channels} != {ADMITTED_CHANNELS}"
    );
    ensure!(
        format == expect.format_code,
        "{label}: begin format {format} != {}",
        expect.format_code
    );
    let subchunks = flags >> consts::CALLBACK_END_SUBCHUNKS_SHIFT;
    let want_subchunks = expect.end_subchunks[index];
    ensure!(
        subchunks == want_subchunks,
        "{label}: end subchunks {subchunks} != {want_subchunks}"
    );
    Ok(())
}

/// Read the executable of one Cargo lib-test artifact out of
/// `--message-format=json` output.
///
/// # Errors
///
/// Returns an error when the stream does not parse, when no matching artifact
/// exists, or when several do.
pub(super) fn parse_lib_test_executable(jsonl: &[u8], target_name: &str) -> Result<PathBuf> {
    let mut found: Option<PathBuf> = None;
    for message in Message::parse_stream(BufReader::new(jsonl)) {
        let Message::CompilerArtifact(artifact) = message.context("parse cargo JSON message")?
        else {
            continue;
        };
        if !artifact.profile.test
            || artifact.target.kind != [TargetKind::Lib]
            || artifact.target.name != target_name
        {
            continue;
        }
        let Some(path) = artifact.executable else {
            continue;
        };
        ensure!(
            found.is_none(),
            "cargo reported multiple `{target_name}` test executables"
        );
        found = Some(PathBuf::from(path));
    }
    found.with_context(|| format!("cargo did not report a `{target_name}` test executable"))
}

/// Staged `RTSan` runtime file name for one host triple.
///
/// # Errors
///
/// Returns an error for a triple no staged runtime is named for.
pub(super) fn staged_library_name(target: &str) -> Result<&'static str> {
    match target {
        "x86_64-unknown-linux-gnu" => Ok("libclang_rt.rtsan_linux_x86_64.a"),
        "aarch64-unknown-linux-gnu" => Ok("libclang_rt.rtsan_linux_aarch64.a"),
        other if other.ends_with("-apple-darwin") => Ok("libclang_rt.rtsan_osx_dynamic.dylib"),
        other => bail!("rtsan-callback-tail: no staged runtime name for target '{other}'"),
    }
}

/// Resolve the staged runtime path the standalone backend links against.
///
/// # Errors
///
/// Returns an error when a staged directory names a runtime that is not there.
fn staged_lib_path(target: &str) -> Result<Option<String>> {
    if env::var_os("RTSAN_LIB_PATH").is_some() {
        return Ok(None);
    }
    let Some(dir) = env::var_os("KITHARA_RTSAN_LIB_DIR") else {
        return Ok(None);
    };
    let path = PathBuf::from(dir).join(staged_library_name(target)?);
    ensure!(
        path.is_file(),
        "rtsan-callback-tail: staged runtime missing at {}",
        path.display()
    );
    Ok(Some(path.to_string_lossy().into_owned()))
}

fn host_target() -> Result<String> {
    let version = Command::new("rustc")
        .arg("-vV")
        .output()
        .context("run rustc -vV")?;
    ensure!(
        version.status.success(),
        "rustc -vV failed: {}",
        String::from_utf8_lossy(&version.stderr)
    );
    String::from_utf8_lossy(&version.stdout)
        .lines()
        .find_map(|line| line.strip_prefix("host: ").map(str::to_owned))
        .context("rustc -vV did not report a host triple")
}

fn tool_path(name: &str) -> Option<PathBuf> {
    let path = env::var_os("PATH")?;
    env::split_paths(&path)
        .map(|dir| dir.join(name))
        .find(|candidate| candidate.is_file() && is_executable(candidate))
}

#[cfg(unix)]
mod platform {
    use std::{fs, os::unix::fs::PermissionsExt, path::Path};

    pub(super) fn is_executable(path: &Path) -> bool {
        fs::metadata(path).is_ok_and(|meta| meta.permissions().mode() & 0o111 != 0)
    }
}

#[cfg(not(unix))]
mod platform {
    use std::path::Path;

    pub(super) fn is_executable(path: &Path) -> bool {
        path.is_file()
    }
}

use platform::is_executable;

/// True when some line of `log` reports `test` as a passing case.
pub(super) fn executed_pass(log: &str, test: &str) -> bool {
    log.lines()
        .any(|line| line.contains("PASS") && line.contains(test))
}

/// Which `RTSan` backend the run uses, and how it is built and run.
pub(super) struct Backend {
    pub(super) toolchain: Option<String>,
    pub(super) flags: String,
    pub(super) symbolizer: Option<PathBuf>,
    pub(super) standalone: bool,
    pub(super) lib_path: Option<String>,
}

impl Backend {
    /// # Errors
    ///
    /// Returns an error for an unknown backend or a staged runtime that is not
    /// where its directory says.
    pub(super) fn select(target: &str) -> Result<Self> {
        let backend = env::var("KITHARA_RTSAN_BACKEND").unwrap_or_else(|_| "instrumented".into());
        let symbolizer = tool_path("llvm-symbolizer");
        match backend.as_str() {
            "instrumented" => {
                let toolchain =
                    env::var("KITHARA_NIGHTLY_TOOLCHAIN").unwrap_or_else(|_| "nightly".into());
                Ok(Self {
                    toolchain: Some(format!("+{toolchain}")),
                    flags: "-Zsanitizer=realtime --cfg rtsan".to_owned(),
                    symbolizer,
                    standalone: false,
                    lib_path: None,
                })
            }
            "standalone" => Ok(Self {
                toolchain: None,
                flags: "--cfg rtsan --cfg rtsan_standalone".to_owned(),
                symbolizer,
                standalone: true,
                lib_path: staged_lib_path(target)?,
            }),
            other => {
                bail!("rtsan-callback-tail: unknown backend `{other}` (instrumented | standalone)")
            }
        }
    }

    fn runtime_options(&self) -> Result<String> {
        let mut options = "symbolize=1:handle_segv=1:handle_abort=1:print_stacktrace=1".to_owned();
        match &self.symbolizer {
            Some(symbolizer) => {
                options.push_str(":external_symbolizer_path=");
                options.push_str(&symbolizer.to_string_lossy());
            }
            None => ensure!(
                tool_path("atos").is_some(),
                "rtsan-callback-tail: no symbolizer for a violation report"
            ),
        }
        Ok(options)
    }

    fn cargo_args(&self, args: &[&str]) -> Vec<String> {
        let mut owned = Vec::with_capacity(args.len() + 1);
        if let Some(toolchain) = &self.toolchain {
            owned.push(toolchain.clone());
        }
        owned.extend(args.iter().map(|arg| (*arg).to_owned()));
        owned
    }

    fn nextest_run_args(&self, target: &str) -> Vec<String> {
        self.cargo_args(&[
            "nextest",
            "run",
            "--profile",
            "rtsan",
            "-p",
            HOST_PACKAGE,
            "--lib",
            "--features",
            HOST_USDT_FEATURE,
            "--target",
            target,
        ])
    }

    /// Environment a build or an inventory listing runs with. Both carry the
    /// same standalone staging, so Cargo does not rebuild between them.
    pub(super) fn build_env(&self) -> Vec<(String, OsString)> {
        let mut env = vec![
            ("RUSTFLAGS".to_owned(), OsString::from(&self.flags)),
            ("RUSTDOCFLAGS".to_owned(), OsString::from(&self.flags)),
        ];
        if self.standalone {
            env.push(("RTSAN_ENABLE".to_owned(), OsString::from("1")));
        }
        if let Some(lib) = &self.lib_path {
            env.push(("RTSAN_LIB_PATH".to_owned(), OsString::from(lib)));
        }
        env
    }

    /// Environment an `RTSan` test run or a traced run executes with.
    pub(super) fn run_env(&self, rtsan_options: &str) -> Vec<(String, OsString)> {
        let mut env = self.build_env();
        env.push(("RTSAN_OPTIONS".to_owned(), OsString::from(rtsan_options)));
        env.push(("RUST_BACKTRACE".to_owned(), OsString::from("0")));
        env
    }
}

/// One captured child process of the admission flow.
struct Step<'a> {
    root: &'a Path,
    logs: &'a Path,
}

impl Step<'_> {
    fn status(
        &self,
        tag: &str,
        program: &str,
        args: &[String],
        environment: &[(String, OsString)],
        timeout: Duration,
    ) -> Result<ExitStatus> {
        let stdout_path = self.logs.join(format!("{tag}.stdout.log"));
        let stderr_path = self.logs.join(format!("{tag}.stderr.log"));
        let pairs: Vec<(&str, &OsStr)> = environment
            .iter()
            .map(|(key, value)| (key.as_str(), value.as_os_str()))
            .collect();
        let outcome = run_process_with_env(
            &ProcessRequest {
                program,
                args,
                cwd: self.root,
                stdout_path: &stdout_path,
                stderr_path: &stderr_path,
                timeout,
            },
            &pairs,
        )
        .map_err(|error| match error {
            ProcessError::MissingExecutable(name) => {
                anyhow!("rtsan-callback-tail requires `{name}` on PATH")
            }
            ProcessError::Io(error) => Error::new(error).context(format!("run {program}")),
        })?;
        ensure!(!outcome.timed_out, "{tag}: {program} timed out");
        Ok(outcome.status)
    }

    fn capture(
        &self,
        tag: &str,
        program: &str,
        args: &[String],
        environment: &[(String, OsString)],
        timeout: Duration,
    ) -> Result<String> {
        let status = self.status(tag, program, args, environment, timeout)?;
        let stdout = self.read(tag, "stdout")?;
        ensure!(
            status.success(),
            "{tag}: {program} failed:\n{stdout}\n{}",
            self.read(tag, "stderr")?
        );
        Ok(stdout)
    }

    fn read(&self, tag: &str, stream: &str) -> Result<String> {
        let path = self.logs.join(format!("{tag}.{stream}.log"));
        fs::read_to_string(&path).with_context(|| format!("read {}", path.display()))
    }
}
