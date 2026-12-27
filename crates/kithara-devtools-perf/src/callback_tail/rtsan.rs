use std::{
    env,
    ffi::{OsStr, OsString},
    fs,
    io::BufReader,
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

const TEST_MODULE: &str = "session::native_engine::cpal::tests::";
const HOST_PACKAGE: &str = "kithara-host";
const HOST_TARGET_NAME: &str = "kithara_host";
const HOST_USDT_FEATURE: &str = "kithara-host/usdt";
const DOF_SECTION: &str = "sectname __dof_kithara";
const ADMITTED_RATE: u64 = 48_000;
const ADMITTED_CHANNELS: u64 = 2;
const FORMAT_F32: u64 = 1;
const FORMAT_I16: u64 = 3;

const BUILD_TIMEOUT: Duration = Duration::from_secs(1_800);
const LIST_TIMEOUT: Duration = Duration::from_secs(900);
const RUN_TIMEOUT: Duration = Duration::from_secs(1_800);
const PROBE_TIMEOUT: Duration = Duration::from_secs(120);
const COLLECT_TIMEOUT: Duration = Duration::from_secs(900);

/// Expected enabled records; `end_subchunks` counts chunks written to the device.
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

#[derive(Clone, Copy, Debug)]
struct AdmittedCase {
    test: &'static str,
    records: EnabledRecords,
}

/// Positive cases run under `RTSan` and then `dtrace`.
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

/// Forbidden allocation that must abort under the guard.
const NEGATIVE_TEST: &str =
    "deliberate_forbidden_allocation_in_callback_fixture_aborts_under_rtsan";
const NEGATIVE_RECORDS: EnabledRecords = EnabledRecords {
    format_code: FORMAT_F32,
    begin_frames: &[128],
    end_subchunks: &[1],
};

const SILENT_TEST: &str = "a_registered_emitter_publishes_no_record_without_an_invocation";
const NO_REGISTRATION_TEST: &str = "an_unsupported_pause_disables_pausing_for_the_stream";

/// Runs the admission flow from `root`.
///
/// # Errors
/// Fails on unsupported host, failed controls, missed abort, or record mismatch.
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
    preflight_recorder(&step)?;
    let binary = build_test_binary(&step, &backend, &target)?;
    check_inventory(&step, &backend, &target)?;
    run_positive(&step, &backend, &target, &rtsan_options)?;
    run_negative(&step, &backend, &target, &rtsan_options)?;
    run_supervised_negative(&step, &binary, &backend, &rtsan_options)?;
    admit_enabled_records(&step, &binary, &backend, &rtsan_options)?;
    println!("rtsan-callback-tail admitted the enabled raw emitter");
    Ok(())
}

fn qualified(test: &str) -> String {
    format!("{TEST_MODULE}{test}")
}

/// Requires a recorder that initializes in this execution context before the build.
fn preflight_recorder(step: &Step<'_>) -> Result<()> {
    let args = [
        "-q".to_owned(),
        "-n".to_owned(),
        "BEGIN { exit(0); }".to_owned(),
    ];
    let status = step.status("preflight", "dtrace", &args, &[], PROBE_TIMEOUT)?;
    let stdout = step.read("preflight", "stdout")?;
    let stderr = step.read("preflight", "stderr")?;
    ensure!(
        status.success(),
        "rtsan-callback-tail requires an authorized dtrace recorder: {status}\n{stdout}\n{stderr}"
    );
    ensure!(
        !recorder_error(&stderr),
        "the dtrace preflight reported a recorder error:\n{stdout}\n{stderr}"
    );
    Ok(())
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
    reject_no_registration(step, binary, &script, backend, rtsan_options)?;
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
    for test in [NEGATIVE_TEST, SILENT_TEST, NO_REGISTRATION_TEST] {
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
        aborted_on_allocation(&stdout, &stderr),
        "negative RTSan control did not abort on the allocation fixture"
    );
    Ok(())
}

/// Requires the built binary itself to abort on the fixture under a supervised run.
fn run_supervised_negative(
    step: &Step<'_>,
    binary: &Path,
    backend: &Backend,
    rtsan_options: &str,
) -> Result<()> {
    let program = binary.to_string_lossy().into_owned();
    let args = [
        "--exact".to_owned(),
        qualified(NEGATIVE_TEST),
        "--nocapture".to_owned(),
        "--ignored".to_owned(),
    ];
    let status = step.status(
        "supervised-negative",
        &program,
        &args,
        &backend.run_env(rtsan_options),
        RUN_TIMEOUT,
    )?;
    let stdout = step.read("supervised-negative", "stdout")?;
    let stderr = step.read("supervised-negative", "stderr")?;
    ensure!(
        !status.success(),
        "the supervised negative control completed instead of aborting:\n{stdout}\n{stderr}"
    );
    ensure!(
        aborted_on_allocation(&stdout, &stderr),
        "the supervised negative control did not abort on the allocation fixture:\n{stdout}\n{stderr}"
    );
    println!("callback-tail supervised negative control aborted on the allocation fixture");
    Ok(())
}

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
        aborted_on_allocation(&outcome.run_log, &outcome.diag_log),
        "the enabled negative control did not report an attributed allocation violation:\n{}\n{}",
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
    println!(
        "callback-tail enabled negative control recorded its interval and the fixture violation"
    );
    Ok(())
}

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
    verify_event_log(&outcome.events, &outcome.diag_log, 0)
        .context("the zero-record control must collect an empty log without loss")?;
    println!("callback-tail rejected an emitter with zero enabled records");
    Ok(())
}

/// Rejects a run without an explicit registration call; a recorder fault is not evidence.
fn reject_no_registration(
    step: &Step<'_>,
    binary: &Path,
    script: &str,
    backend: &Backend,
    rtsan_options: &str,
) -> Result<()> {
    let args = format!("--exact {} --nocapture", qualified(NO_REGISTRATION_TEST));
    let run = attach(
        step,
        binary,
        script,
        &args,
        NO_REGISTRATION_TEST,
        backend,
        rtsan_options,
    )?;
    ensure!(
        run.run_log.contains("test result: ok. 1 passed"),
        "the no-registration control did not pass:\n{}\n{}",
        run.run_log,
        run.diag_log
    );
    ensure!(
        run.records.is_empty(),
        "the no-registration control recorded {} callbacks",
        run.records.len()
    );
    verify_event_log(&run.events, &run.diag_log, 0)
        .context("the no-registration control must collect an empty log without loss")?;
    println!("callback-tail rejected a run without an explicit registration call");
    Ok(())
}

struct DtraceRun {
    status: ExitStatus,
    events: String,
    run_log: String,
    diag_log: String,
    records: Vec<RawProbeEvent>,
}

/// Escapes one `dtrace -c` word (`dtrace` splits without a shell).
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

/// Runs under `dtrace`; caller interprets non-zero exit status.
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
    ensure!(
        !recorder_error(&diag_log),
        "dtrace reported an error while recording {tag}:\n{run_log}\n{diag_log}"
    );
    let events = read_event_log(&events_path)
        .with_context(|| format!("after {tag}\n{run_log}\n{diag_log}"))?;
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

/// True when `dtrace` reported its own error; a zero exit status does not exclude one.
pub(super) fn recorder_error(diagnostics: &str) -> bool {
    const RECORDER_ERRORS: &[&str] = &[
        "error on enabled probe ID",
        "failed to establish drop handler",
        "failed to initialize dtrace",
        "invalid probe specifier",
        "processing aborted",
        "requires additional privileges",
    ];
    diagnostics.lines().any(|line| {
        let mut tokens = line.split_whitespace();
        tokens.next() == Some("dtrace:")
            && RECORDER_ERRORS.iter().any(|marker| line.contains(*marker))
    })
}

/// One RealtimeSanitizer report: its header, intercepted call and consecutive frames.
struct SanitizerReport {
    header: String,
    intercepted: String,
    frames: Vec<Option<String>>,
}

/// Reads the intercepted function from a RealtimeSanitizer call line.
fn intercepted_function(line: &str) -> Option<String> {
    if !line.contains("in real-time context") {
        return None;
    }
    let after = line.split_once("function `")?.1;
    let name = after.split('`').next()?;
    (!name.is_empty()).then(|| name.to_owned())
}

/// True when a symbolized frame's final function identifier names the allocation fixture.
fn names_fixture(symbol: &str) -> bool {
    const FIXTURE: &str = "forbidden_allocation_fixture";
    const HASH_LEN: usize = 16;
    let mut segments: Vec<&str> = symbol.split("::").collect();
    if segments.len() > 1 {
        if let Some(hash) = segments
            .last()
            .copied()
            .and_then(|last| last.strip_prefix('h'))
        {
            if hash.len() == HASH_LEN && hash.chars().all(|digit| digit.is_ascii_hexdigit()) {
                segments.pop();
            }
        }
    }
    segments.last().is_some_and(|name| *name == FIXTURE)
}

/// True when a frame address token is `0x` followed by hexadecimal digits.
fn is_address(token: &str) -> bool {
    token.strip_prefix("0x").is_some_and(|digits| {
        !digits.is_empty() && digits.chars().all(|digit| digit.is_ascii_hexdigit())
    })
}

/// Closes the report under construction.
fn push_report(
    reports: &mut Vec<SanitizerReport>,
    header: &mut String,
    intercepted: &mut Option<String>,
    frames: &mut Vec<Option<String>>,
) {
    reports.push(SanitizerReport {
        header: std::mem::take(header),
        intercepted: intercepted.take().unwrap_or_default(),
        frames: std::mem::take(frames),
    });
}

/// Parses a log into single reports; only a continuing frame extends a stack.
fn sanitizer_reports(diagnostics: &str) -> Vec<SanitizerReport> {
    let mut reports = Vec::new();
    let mut header = String::new();
    let mut intercepted: Option<String> = None;
    let mut frames: Vec<Option<String>> = Vec::new();
    let mut next_index = 0_u32;
    let mut open = false;
    for line in diagnostics.lines() {
        if line.contains("ERROR: RealtimeSanitizer") {
            if open {
                push_report(&mut reports, &mut header, &mut intercepted, &mut frames);
            }
            header = line.to_owned();
            open = true;
            next_index = 0;
            continue;
        }
        if !open {
            continue;
        }
        if let Some(rest) = line.trim_start().strip_prefix('#') {
            let mut tokens = rest.split_whitespace();
            let index = tokens.next().and_then(|token| token.parse::<u32>().ok());
            let address = tokens.next().filter(|token| is_address(token));
            let symbol = match (address, tokens.next()) {
                (Some(_address), Some("in")) => tokens.next().map(str::to_owned),
                _ => None,
            };
            if intercepted.is_some() && address.is_some() && index == Some(next_index) {
                next_index += 1;
                frames.push(symbol);
            } else {
                push_report(&mut reports, &mut header, &mut intercepted, &mut frames);
                open = false;
            }
            continue;
        }
        if line.trim().is_empty() {
            push_report(&mut reports, &mut header, &mut intercepted, &mut frames);
            open = false;
            continue;
        }
        if let Some(name) = intercepted_function(line) {
            if intercepted.is_some() || !frames.is_empty() {
                push_report(&mut reports, &mut header, &mut intercepted, &mut frames);
                open = false;
            } else {
                intercepted = Some(name);
            }
            continue;
        }
        push_report(&mut reports, &mut header, &mut intercepted, &mut frames);
        open = false;
    }
    if open {
        push_report(&mut reports, &mut header, &mut intercepted, &mut frames);
    }
    reports
}

/// Reads the violation classification from a RealtimeSanitizer report header.
fn violation_kind(header: &str) -> Option<&str> {
    let (_, tail) = header.split_once("RealtimeSanitizer: ")?;
    let kind = tail.trim();
    (!kind.is_empty()).then_some(kind)
}

/// Requires one unsafe-library-call report that intercepts an allocation and has a fixture frame.
pub(super) fn allocation_violation(diagnostics: &str) -> bool {
    const CALL_KIND: &str = "unsafe-library-call";
    const ALLOCATIONS: &[&str] = &[
        "malloc",
        "calloc",
        "realloc",
        "aligned_alloc",
        "posix_memalign",
        "operator new",
        "operator new[]",
        "__rust_alloc",
        "__rust_realloc",
    ];
    sanitizer_reports(diagnostics).iter().any(|report| {
        violation_kind(&report.header) == Some(CALL_KIND)
            && ALLOCATIONS.contains(&report.intercepted.as_str())
            && report
                .frames
                .iter()
                .flatten()
                .any(|symbol| names_fixture(symbol))
    })
}

/// Requires an attributed allocation report and no completed libtest summary.
pub(super) fn aborted_on_allocation(primary: &str, secondary: &str) -> bool {
    (allocation_violation(primary) || allocation_violation(secondary))
        && !primary.contains("test result:")
        && !secondary.contains("test result:")
}

/// Reads one recorded event log; a missing file is not an empty collection.
pub(super) fn read_event_log(path: &Path) -> Result<String> {
    fs::read_to_string(path).with_context(|| format!("read event log {}", path.display()))
}

/// Checks `KTH_CB` interval count, geometry, and ordering.
///
/// # Errors
/// Fails on count, geometry, ordering, foreign-stream, or stream-error records.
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
    if let Some(first) = begins.first() {
        let stream = first.args[0];
        ensure!(
            begins.iter().all(|event| event.args[0] == stream),
            "foreign stream records in one fixture"
        );
    }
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

/// Fails on bad JSON, zero matches, or more than one match.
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

/// Staged `RTSan` runtime filename for `target`.
///
/// # Errors
/// Fails for unknown host triples.
pub(super) fn staged_library_name(target: &str) -> Result<&'static str> {
    match target {
        "x86_64-unknown-linux-gnu" => Ok("libclang_rt.rtsan_linux_x86_64.a"),
        "aarch64-unknown-linux-gnu" => Ok("libclang_rt.rtsan_linux_aarch64.a"),
        other if other.ends_with("-apple-darwin") => Ok("libclang_rt.rtsan_osx_dynamic.dylib"),
        other => bail!("rtsan-callback-tail: no staged runtime name for target '{other}'"),
    }
}

/// Resolves the staged runtime path.
///
/// # Errors
/// Fails if the directory names a missing runtime.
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
        .find(|candidate| candidate.is_file() && platform::is_executable(candidate))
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

pub(super) fn executed_pass(log: &str, test: &str) -> bool {
    log.lines()
        .any(|line| line.contains("PASS") && line.contains(test))
}

pub(super) struct Backend {
    pub(super) toolchain: Option<String>,
    pub(super) flags: String,
    pub(super) symbolizer: Option<PathBuf>,
    pub(super) standalone: bool,
    pub(super) lib_path: Option<String>,
}

impl Backend {
    /// # Errors
    /// Fails on unknown backend or missing staged runtime.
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

    /// Shared env for build and inventory listing.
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

    pub(super) fn run_env(&self, rtsan_options: &str) -> Vec<(String, OsString)> {
        let mut env = self.build_env();
        env.push(("RTSAN_OPTIONS".to_owned(), OsString::from(rtsan_options)));
        env.push(("RUST_BACKTRACE".to_owned(), OsString::from("0")));
        env
    }
}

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
