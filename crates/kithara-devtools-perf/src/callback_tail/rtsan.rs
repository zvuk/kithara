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
    ffi::OsStr,
    fs,
    path::{Path, PathBuf},
    process::{Command, ExitStatus},
    time::Duration,
};

use anyhow::{Context, Error, Result, anyhow, bail, ensure};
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
    let backend = Backend::select()?;
    let rtsan_options = backend.runtime_options()?;
    let target = host_target()?;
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
    let jsonl = step.capture(
        "build",
        "cargo",
        &args,
        &build_env(&backend.flags),
        BUILD_TIMEOUT,
    )?;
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
        &build_env(&backend.flags),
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
        &run_env(&backend.flags, rtsan_options),
        RUN_TIMEOUT,
    )?;
    let log = step.read("positive", "stdout")?;
    print!("{log}");
    ensure!(
        status.success(),
        "positive RTSan controls did not pass:\n{}",
        step.read("positive", "stderr")?
    );
    for case in POSITIVE_CASES {
        let name = qualified(case.test);
        ensure!(
            executed_pass(&log, &name),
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
        &run_env(&backend.flags, rtsan_options),
        RUN_TIMEOUT,
    )?;
    let log = step.read("negative", "stdout")?;
    let stderr_log = step.read("negative", "stderr")?;
    print!("{log}{stderr_log}");
    ensure!(!status.success(), "negative RTSan control did not fail");
    ensure!(
        log.contains(&qualified(NEGATIVE_TEST)) || stderr_log.contains(&qualified(NEGATIVE_TEST)),
        "negative RTSan control did not execute"
    );
    ensure!(
        log.contains("ERROR: RealtimeSanitizer") || stderr_log.contains("ERROR: RealtimeSanitizer"),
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
/// admission must not accept it either.
fn reject_unregistered(
    step: &Step<'_>,
    binary: &Path,
    script: &str,
    backend: &Backend,
    rtsan_options: &str,
) -> Result<()> {
    let args = format!("--exact {} --nocapture", qualified(UNREGISTERED_TEST));
    let Ok(outcome) = attach(
        step,
        binary,
        script,
        &args,
        UNREGISTERED_TEST,
        backend,
        rtsan_options,
    ) else {
        println!(
            "callback-tail rejected an emitter that never registers (dtrace could not attach)"
        );
        return Ok(());
    };
    ensure!(
        verify_event_log(&outcome.events, &outcome.diag_log, 1).is_err(),
        "an unregistered emitter was admitted"
    );
    println!("callback-tail rejected an emitter that never registers");
    Ok(())
}

struct AttachOutcome {
    events: String,
    run_log: String,
    diag_log: String,
    records: Vec<RawProbeEvent>,
}

/// Run one operation test under `dtrace` against the RTSan-built binary.
fn attach(
    step: &Step<'_>,
    binary: &Path,
    script: &str,
    test_args: &str,
    tag: &str,
    backend: &Backend,
    rtsan_options: &str,
) -> Result<AttachOutcome> {
    let events_path = step.logs.join(format!("{tag}.events.log"));
    let events_arg = events_path.to_string_lossy().into_owned();
    let command = format!("'{}' {test_args}", binary.display());
    let args = vec![
        "-q".to_owned(),
        "-o".to_owned(),
        events_arg,
        "-n".to_owned(),
        script.to_owned(),
        "-c".to_owned(),
        command,
    ];
    let status = step.status(
        tag,
        "dtrace",
        &args,
        &run_env(&backend.flags, rtsan_options),
        COLLECT_TIMEOUT,
    )?;
    let run_log = step.read(tag, "stdout")?;
    let diag_log = step.read(tag, "stderr")?;
    ensure!(
        status.success(),
        "dtrace could not attach: enabled emitter unavailable for {tag}:\n{run_log}\n{diag_log}"
    );
    let events = fs::read_to_string(&events_path)
        .with_context(|| format!("read event log {}", events_path.display()))?;
    let mut records = Vec::new();
    for line in events.lines() {
        if let Some(event) = parse_dtrace_line(line)? {
            records.push(event);
        }
    }
    Ok(AttachOutcome {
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
/// geometry the case does not declare, an interleaved or inverted interval, or
/// any stream-error record.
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
    let [_, seq, frames, rate, packed] = begin.args;
    let [_, end_seq, end_frames, flags, _] = end.args;
    let label = format!("interval {index}");
    ensure!(begin.ts <= end.ts, "{label}: end precedes begin");
    if let Some(previous) = previous_end {
        ensure!(previous <= begin.ts, "{label}: intervals interleave");
    }
    ensure!(
        seq == end_seq && frames == end_frames,
        "{label}: begin/end sequence or frames differ"
    );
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

/// Read the executable of one Cargo test artifact out of `--message-format=json`
/// output. Lines that are not a matching artifact are ignored.
///
/// # Errors
///
/// Returns an error when no matching artifact exists or several do.
pub(super) fn parse_lib_test_executable(jsonl: &[u8], target_name: &str) -> Result<PathBuf> {
    let mut found: Option<PathBuf> = None;
    for line in jsonl.split(|byte| *byte == b'\n') {
        if line.is_empty() {
            continue;
        }
        let Ok(value) = serde_json::from_slice::<serde_json::Value>(line) else {
            continue;
        };
        if value.get("reason").and_then(serde_json::Value::as_str) != Some("compiler-artifact") {
            continue;
        }
        let named = value
            .get("target")
            .and_then(|target| target.get("name"))
            .and_then(serde_json::Value::as_str)
            == Some(target_name);
        let test_profile = value
            .get("profile")
            .and_then(|profile| profile.get("test"))
            .and_then(serde_json::Value::as_bool)
            == Some(true);
        let Some(executable) = value.get("executable").and_then(serde_json::Value::as_str) else {
            continue;
        };
        if !(named && test_profile) {
            continue;
        }
        ensure!(
            found.is_none(),
            "cargo reported multiple `{target_name}` test executables"
        );
        found = Some(PathBuf::from(executable));
    }
    found.with_context(|| format!("cargo did not report a `{target_name}` test executable"))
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
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    fs::metadata(path).is_ok_and(|meta| meta.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn is_executable(path: &Path) -> bool {
    path.is_file()
}

/// True when some line of `log` reports `test` as a passing case.
fn executed_pass(log: &str, test: &str) -> bool {
    log.lines()
        .any(|line| line.contains("PASS") && line.contains(test))
}

fn build_env(flags: &str) -> Vec<(&'static str, &OsStr)> {
    vec![
        ("RUSTFLAGS", OsStr::new(flags)),
        ("RUSTDOCFLAGS", OsStr::new(flags)),
    ]
}

fn run_env<'a>(flags: &'a str, rtsan_options: &'a str) -> Vec<(&'static str, &'a OsStr)> {
    vec![
        ("RUSTFLAGS", OsStr::new(flags)),
        ("RUSTDOCFLAGS", OsStr::new(flags)),
        ("RTSAN_OPTIONS", OsStr::new(rtsan_options)),
        ("RUST_BACKTRACE", OsStr::new("0")),
    ]
}

/// Which `RTSan` backend the run uses, and how it is built and run.
struct Backend {
    toolchain: Option<String>,
    flags: String,
    symbolizer: Option<PathBuf>,
}

impl Backend {
    fn select() -> Result<Self> {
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
                })
            }
            "standalone" => Ok(Self {
                toolchain: None,
                flags: "--cfg rtsan --cfg rtsan_standalone".to_owned(),
                symbolizer,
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
        environment: &[(&str, &OsStr)],
        timeout: Duration,
    ) -> Result<ExitStatus> {
        let stdout_path = self.logs.join(format!("{tag}.stdout.log"));
        let stderr_path = self.logs.join(format!("{tag}.stderr.log"));
        let outcome = run_process_with_env(
            &ProcessRequest {
                program,
                args,
                cwd: self.root,
                stdout_path: &stdout_path,
                stderr_path: &stderr_path,
                timeout,
            },
            environment,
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
        environment: &[(&str, &OsStr)],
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
