use std::{
    collections::{BTreeMap, btree_map::Entry},
    env,
    ffi::{OsStr, OsString},
    fs,
    io::{self, BufReader, Write},
    path::{Path, PathBuf},
    process::{Command, ExitStatus},
    str::Lines,
    time::Duration,
};

use anyhow::{Context, Error, Result, anyhow, bail, ensure};
use cargo_metadata::{Message, TargetKind};
use kithara_devtools_context::common::process::{
    ProcessError, ProcessRequest, run_process_with_env,
};

use super::{
    collector::{
        dtrace_recorder_error, dtrace_script, dtrace_word, parse_dtrace_drops, parse_dtrace_events,
        verify_event_log,
    },
    model::RawProbeEvent,
};
use crate::consts;

#[derive(Clone, Copy, Debug)]
pub(super) struct ExpectedInterval {
    pub(super) format_code: u64,
    pub(super) frames: u64,
    pub(super) seq: u64,
    pub(super) subchunks: u64,
    pub(super) stream_group: u8,
}

impl ExpectedInterval {
    const fn on_stream(stream_group: u8, format_code: u64, frames: u64, subchunks: u64) -> Self {
        Self {
            format_code,
            frames,
            seq: 1,
            subchunks,
            stream_group,
        }
    }

    const fn single(format_code: u64, frames: u64, seq: u64, subchunks: u64) -> Self {
        Self {
            format_code,
            frames,
            seq,
            subchunks,
            stream_group: 0,
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct AdmittedCase {
    intervals: &'static [ExpectedInterval],
    test: &'static str,
}

impl AdmittedCase {
    const NEGATIVE: Self = Self {
        intervals: &[ExpectedInterval::single(
            consts::RTSAN_FORMAT_F32,
            128,
            1,
            1,
        )],
        test: "deliberate_forbidden_allocation_in_callback_fixture_aborts_under_rtsan",
    };

    const POSITIVE: &[Self] = &[
        Self {
            intervals: &[
                ExpectedInterval::single(consts::RTSAN_FORMAT_F32, 128, 1, 1),
                ExpectedInterval::single(consts::RTSAN_FORMAT_F32, 256, 2, 1),
                ExpectedInterval::single(consts::RTSAN_FORMAT_F32, 512, 3, 1),
            ],
            test: "f32_output_callback_and_enabled_raw_emitter_are_rt_safe_without_permit",
        },
        Self {
            intervals: &[ExpectedInterval::single(
                consts::RTSAN_FORMAT_I16,
                512,
                1,
                4,
            )],
            test: "converted_output_callback_covers_whole_invocation_and_is_rt_safe_without_permit",
        },
        Self {
            intervals: &[ExpectedInterval::single(
                consts::RTSAN_FORMAT_I16,
                500,
                1,
                4,
            )],
            test: "converted_output_converts_a_trailing_partial_chunk_before_its_end_record",
        },
        Self {
            intervals: &[ExpectedInterval::single(
                consts::RTSAN_FORMAT_F32,
                480,
                1,
                1,
            )],
            test: "enabled_raw_emitter_retains_underflow_inference_and_event_clock_controls",
        },
        Self {
            intervals: &[
                ExpectedInterval::on_stream(0, consts::RTSAN_FORMAT_F32, 256, 1),
                ExpectedInterval::on_stream(1, consts::RTSAN_FORMAT_I16, 500, 4),
            ],
            test: "start_with_play_registers_probes_off_rt_before_first_callback_runs",
        },
    ];

    fn interval_count(&self) -> u64 {
        u64::try_from(self.intervals.len()).unwrap_or(u64::MAX)
    }

    fn verify_records(&self, run: &DtraceRun) -> Result<()> {
        verify_event_log(&run.events, &run.diag_log, self.interval_count())
            .with_context(|| format!("enabled records of {}", self.test))?;
        verify_enabled_records(&run.events, self.intervals)
            .with_context(|| format!("enabled-record geometry of {}", self.test))
    }
}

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
    writeln!(
        io::stdout().lock(),
        "rtsan-callback-tail admitted the enabled raw emitter"
    )?;
    Ok(())
}

fn qualified(test: &str) -> String {
    format!("{}{test}", consts::RTSAN_TEST_MODULE)
}

fn preflight_recorder(step: &Step<'_>) -> Result<()> {
    let args = [
        "-q".to_owned(),
        "-n".to_owned(),
        "BEGIN { exit(0); }".to_owned(),
    ];
    step.record("preflight", &args, &[], consts::RTSAN_PROBE_TIMEOUT)
        .context("rtsan-callback-tail requires an authorized dtrace recorder")?;
    Ok(())
}

fn admit_enabled_records(
    step: &Step<'_>,
    binary: &Path,
    backend: &Backend,
    rtsan_options: &str,
) -> Result<()> {
    let script = dtrace_script();
    for case in AdmittedCase::POSITIVE {
        admit_case(step, binary, &script, case, backend, rtsan_options)?;
    }
    run_enabled_negative(step, binary, &script, backend, rtsan_options)?;
    for test in [
        consts::RTSAN_SILENT_TEST,
        consts::RTSAN_NO_REGISTRATION_TEST,
    ] {
        let run = attach(
            step,
            binary,
            &script,
            &format!("--exact {} --nocapture", qualified(test)),
            test,
            backend,
            rtsan_options,
        )?;
        run.require_pass(test)?;
        verify_event_log(&run.events, &run.diag_log, 0)
            .with_context(|| format!("{test} must collect an empty log without loss"))?;
        writeln!(
            io::stdout().lock(),
            "callback-tail verified an empty control: {test}"
        )?;
    }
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
    outcome.require_pass(case.test)?;
    case.verify_records(&outcome)?;
    writeln!(
        io::stdout().lock(),
        "callback-tail enabled records verified: {} ({} intervals)",
        case.test,
        case.interval_count()
    )?;
    Ok(())
}

fn build_test_binary(step: &Step<'_>, backend: &Backend, target: &str) -> Result<PathBuf> {
    let args = backend.cargo_args(&[
        "test",
        "--no-run",
        "--message-format=json",
        "-p",
        consts::RTSAN_HOST_PACKAGE,
        "--lib",
        "--features",
        consts::RTSAN_HOST_USDT_FEATURE,
        "--target",
        target,
    ]);
    let jsonl = step.capture(
        "build",
        "cargo",
        &args,
        &backend.build_env(),
        consts::RTSAN_BUILD_TIMEOUT,
    )?;
    let binary = parse_lib_test_executable(jsonl.as_bytes(), consts::RTSAN_HOST_TARGET_NAME)?;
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
        consts::RTSAN_PROBE_TIMEOUT,
    )?;
    ensure!(
        dof.contains(consts::RTSAN_DOF_SECTION),
        "missing {} DOF section in {}",
        consts::RTSAN_DOF_SECTION,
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
        consts::RTSAN_HOST_PACKAGE,
        "--lib",
        "--features",
        consts::RTSAN_HOST_USDT_FEATURE,
        "--target",
        target,
        "--run-ignored=all",
    ]);
    let inventory = step.capture(
        "inventory",
        "cargo",
        &args,
        &backend.build_env(),
        consts::RTSAN_LIST_TIMEOUT,
    )?;
    for case in AdmittedCase::POSITIVE {
        ensure!(
            inventory.contains(&qualified(case.test)),
            "missing test: {}",
            case.test
        );
    }
    for test in [
        AdmittedCase::NEGATIVE.test,
        consts::RTSAN_SILENT_TEST,
        consts::RTSAN_NO_REGISTRATION_TEST,
    ] {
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
    for case in AdmittedCase::POSITIVE {
        args.push(case.test.to_owned());
    }
    let status = step.status(
        "positive",
        "cargo",
        &args,
        &backend.run_env(rtsan_options),
        consts::RTSAN_RUN_TIMEOUT,
    )?;
    let stdout = step.read("positive", "stdout")?;
    let stderr = step.read("positive", "stderr")?;
    write!(io::stdout().lock(), "{stdout}{stderr}")?;
    ensure!(
        status.success(),
        "positive RTSan controls did not pass:\n{stdout}\n{stderr}"
    );
    for case in AdmittedCase::POSITIVE {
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
    args.push("--failure-output=immediate".to_owned());
    args.push(AdmittedCase::NEGATIVE.test.to_owned());
    let status = step.status(
        "negative",
        "cargo",
        &args,
        &backend.run_env(rtsan_options),
        consts::RTSAN_RUN_TIMEOUT,
    )?;
    let stdout = step.read("negative", "stdout")?;
    let stderr = step.read("negative", "stderr")?;
    write!(io::stdout().lock(), "{stdout}{stderr}")?;
    ensure!(!status.success(), "negative RTSan control did not fail");
    let name = qualified(AdmittedCase::NEGATIVE.test);
    ensure!(
        stdout.contains(&name) || stderr.contains(&name),
        "negative RTSan control did not execute"
    );
    ensure!(
        attributed_allocation(&stdout, &stderr),
        "negative RTSan control did not abort on the allocation fixture"
    );
    Ok(())
}

fn run_supervised_negative(
    step: &Step<'_>,
    binary: &Path,
    backend: &Backend,
    rtsan_options: &str,
) -> Result<()> {
    let program = binary.to_string_lossy().into_owned();
    let args = [
        "--exact".to_owned(),
        qualified(AdmittedCase::NEGATIVE.test),
        "--nocapture".to_owned(),
        "--ignored".to_owned(),
    ];
    let status = step.status(
        "supervised-negative",
        &program,
        &args,
        &backend.run_env(rtsan_options),
        consts::RTSAN_RUN_TIMEOUT,
    )?;
    let stdout = step.read("supervised-negative", "stdout")?;
    let stderr = step.read("supervised-negative", "stderr")?;
    ensure!(
        !status.success(),
        "the supervised negative control completed instead of aborting:\n{stdout}\n{stderr}"
    );
    ensure!(
        attributed_allocation(&stdout, &stderr),
        "the supervised negative control did not abort on the allocation fixture:\n{stdout}\n{stderr}"
    );
    writeln!(
        io::stdout().lock(),
        "callback-tail supervised negative control aborted on the allocation fixture"
    )?;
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
        &format!(
            "--exact {} --nocapture --ignored",
            qualified(AdmittedCase::NEGATIVE.test)
        ),
        AdmittedCase::NEGATIVE.test,
        backend,
        rtsan_options,
    )?;
    ensure!(
        attributed_allocation(&outcome.run_log, &outcome.diag_log),
        "the enabled negative control did not report an attributed allocation violation:\n{}\n{}",
        outcome.run_log,
        outcome.diag_log
    );
    AdmittedCase::NEGATIVE.verify_records(&outcome)?;
    writeln!(
        io::stdout().lock(),
        "callback-tail enabled negative control recorded its interval and the fixture violation"
    )?;
    Ok(())
}

struct DtraceRun {
    events: String,
    run_log: String,
    diag_log: String,
}

impl DtraceRun {
    fn require_pass(&self, test: &str) -> Result<()> {
        ensure!(
            self.run_log.contains("test result: ok. 1 passed"),
            "enabled run of {test} did not pass under RTSan:\n{}\n{}",
            self.run_log,
            self.diag_log
        );
        Ok(())
    }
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
    let (run_log, diag_log) = step.record(
        tag,
        &args,
        &backend.run_env(rtsan_options),
        consts::RTSAN_COLLECT_TIMEOUT,
    )?;
    let events = read_event_log(&events_path)
        .with_context(|| format!("after {tag}\n{run_log}\n{diag_log}"))?;
    Ok(DtraceRun {
        events,
        run_log,
        diag_log,
    })
}

pub(super) fn check_recorder(status: ExitStatus, diagnostics: &str) -> Result<()> {
    ensure!(status.success(), "dtrace failed with {status}");
    ensure!(
        dtrace_recorder_error(diagnostics).is_none(),
        "dtrace reported a recorder error"
    );
    ensure!(
        parse_dtrace_drops(diagnostics) == 0,
        "dtrace dropped records"
    );
    Ok(())
}

fn allocation_header(line: &str) -> bool {
    let Some(prefix) = line
        .trim()
        .strip_suffix("ERROR: RealtimeSanitizer: unsafe-library-call")
    else {
        return false;
    };
    prefix.is_empty()
        || prefix
            .strip_prefix("==")
            .and_then(|s| s.strip_suffix("=="))
            .is_some_and(|pid| !pid.is_empty() && pid.bytes().all(|d| d.is_ascii_digit()))
}

fn intercepted_allocation(line: &str) -> bool {
    let name = line
        .trim()
        .strip_prefix("Intercepted call to real-time unsafe function `")
        .and_then(|rest| rest.strip_suffix("` in real-time context!"));
    matches!(
        name,
        Some(
            "malloc"
                | "calloc"
                | "realloc"
                | "aligned_alloc"
                | "posix_memalign"
                | "operator new"
                | "operator new[]"
                | "__rust_alloc"
                | "__rust_realloc"
        )
    )
}

fn names_fixture(symbol: &str) -> bool {
    const FIXTURE: &str = "forbidden_allocation_fixture";
    const HASH_LEN: usize = 16;
    let name = symbol
        .rsplit_once("::h")
        .filter(|(_, hash)| hash.len() == HASH_LEN && hash.bytes().all(|b| b.is_ascii_hexdigit()))
        .map_or(symbol, |(path, _)| path);
    name == FIXTURE
        || name
            .strip_prefix(consts::RTSAN_HOST_TARGET_NAME)
            .and_then(|path| path.strip_prefix("::"))
            .and_then(|path| path.strip_prefix(consts::RTSAN_TEST_MODULE))
            == Some(FIXTURE)
}

fn fixture_stack(lines: &mut Lines<'_>) -> bool {
    for (index, line) in lines.enumerate() {
        let mut fields = line.split_whitespace();
        let number = fields.next().and_then(|field| field.strip_prefix('#'));
        let address = fields.next().and_then(|field| field.strip_prefix("0x"));
        if !number.is_some_and(|n| {
            n.bytes().all(|b| b.is_ascii_digit()) && n.parse::<usize>() == Ok(index)
        }) || !address.is_some_and(|a| !a.is_empty() && a.bytes().all(|b| b.is_ascii_hexdigit()))
        {
            return false;
        }
        match fields.next() {
            Some("in") => {
                let Some(symbol) = fields.next() else {
                    return false;
                };
                if names_fixture(symbol) {
                    return true;
                }
            }
            Some(module) if !module.starts_with('(') => return false,
            _ => {}
        }
    }
    false
}

/// Require one contiguous `RTSan` report and no completed libtest run.
pub(super) fn attributed_allocation(stdout: &str, stderr: &str) -> bool {
    let mut found = false;
    for log in [stdout, stderr] {
        if log.contains("test result:") {
            return false;
        }
        let mut lines = log.lines();
        while let Some(header) = lines.find(|line| line.contains("ERROR: RealtimeSanitizer")) {
            if found
                || !allocation_header(header)
                || !lines.next().is_some_and(intercepted_allocation)
                || !fixture_stack(&mut lines)
            {
                return false;
            }
            found = true;
        }
    }
    found
}

pub(super) fn read_event_log(path: &Path) -> Result<String> {
    fs::read_to_string(path).with_context(|| format!("read event log {}", path.display()))
}

/// Checks `KTH_CB` interval count, geometry, stream binding, and ordering.
///
/// # Errors
/// Fails on count, geometry, ordering, foreign-stream, or stream-error records.
pub(super) fn verify_enabled_records(log: &str, expect: &[ExpectedInterval]) -> Result<()> {
    let rows = parse_dtrace_events(log)?;
    let begins = records_of(&rows, consts::OP_OUTPUT_CALLBACK_BEGIN);
    let ends = records_of(&rows, consts::OP_OUTPUT_CALLBACK_END);
    ensure!(
        begins.len() + ends.len() == rows.len(),
        "expected only callback begin and end records"
    );
    ensure!(
        begins.len() == expect.len() && ends.len() == expect.len(),
        "expected {} begin/end records, got {}/{}",
        expect.len(),
        begins.len(),
        ends.len()
    );
    let mut group_to_stream: BTreeMap<u8, u64> = BTreeMap::new();
    let mut stream_to_group: BTreeMap<u64, u8> = BTreeMap::new();
    let mut previous_end: Option<u64> = None;
    for (index, ((begin, end), want)) in begins
        .iter()
        .zip(ends.iter())
        .zip(expect.iter())
        .enumerate()
    {
        let stream = begin.args[0];
        match group_to_stream.entry(want.stream_group) {
            Entry::Occupied(bound) => {
                let bound_stream = *bound.get();
                ensure!(
                    bound_stream == stream,
                    "interval {index}: foreign stream {stream} != {bound_stream}"
                );
            }
            Entry::Vacant(slot) => {
                ensure!(
                    stream_to_group.insert(stream, want.stream_group).is_none(),
                    "interval {index}: distinct stream group {} reused stream {stream}",
                    want.stream_group
                );
                slot.insert(stream);
            }
        }
        check_interval(index, begin, end, *want, previous_end)?;
        previous_end = Some(end.ts);
    }
    Ok(())
}

fn records_of(rows: &[RawProbeEvent], op: u64) -> Vec<&RawProbeEvent> {
    rows.iter().filter(|event| event.op == op).collect()
}

fn check_interval(
    index: usize,
    begin: &RawProbeEvent,
    end: &RawProbeEvent,
    expect: ExpectedInterval,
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
    ensure!(
        seq == expect.seq,
        "{label}: sequence {seq} != {}",
        expect.seq
    );
    ensure!(
        frames == expect.frames,
        "{label}: begin frames {frames} != {}",
        expect.frames
    );
    ensure!(
        rate == consts::RTSAN_ADMITTED_RATE,
        "{label}: begin rate {rate} != {}",
        consts::RTSAN_ADMITTED_RATE
    );
    let channels = (packed >> consts::CALLBACK_GEOMETRY_CHANNELS_SHIFT)
        & consts::CALLBACK_GEOMETRY_FORMAT_MASK;
    let format = packed & consts::CALLBACK_GEOMETRY_FORMAT_MASK;
    ensure!(
        channels == consts::RTSAN_ADMITTED_CHANNELS,
        "{label}: begin channels {channels} != {}",
        consts::RTSAN_ADMITTED_CHANNELS
    );
    ensure!(
        format == expect.format_code,
        "{label}: begin format {format} != {}",
        expect.format_code
    );
    let subchunks = flags >> consts::CALLBACK_END_SUBCHUNKS_SHIFT;
    ensure!(
        subchunks == expect.subchunks,
        "{label}: end subchunks {subchunks} != {}",
        expect.subchunks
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
        const EXECUTE_BITS: u32 = 0o111;
        fs::metadata(path).is_ok_and(|meta| meta.permissions().mode() & EXECUTE_BITS != 0)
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
    log.lines().any(|line| {
        let mut fields = line.split_whitespace();
        fields.next() == Some("PASS") && fields.next_back() == Some(test)
    })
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
        let mut options = "symbolize=1:handle_segv=1:handle_abort=1:print_stacktrace=1:color=never:halt_on_error=1".to_owned();
        if let Some(symbolizer) = &self.symbolizer {
            options.push_str(":external_symbolizer_path=");
            options.push_str(&symbolizer.to_string_lossy());
        } else {
            ensure!(
                tool_path("atos").is_some(),
                "rtsan-callback-tail: no symbolizer for a violation report"
            );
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
            "--color=never",
            "--status-level=pass",
            "--retries=0",
            "--profile",
            "rtsan",
            "-p",
            consts::RTSAN_HOST_PACKAGE,
            "--lib",
            "--features",
            consts::RTSAN_HOST_USDT_FEATURE,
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

struct Step<'run> {
    root: &'run Path,
    logs: &'run Path,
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

    fn record(
        &self,
        tag: &str,
        args: &[String],
        environment: &[(String, OsString)],
        timeout: Duration,
    ) -> Result<(String, String)> {
        let status = self.status(tag, "dtrace", args, environment, timeout)?;
        let stdout = self.read(tag, "stdout")?;
        let stderr = self.read(tag, "stderr")?;
        check_recorder(status, &stderr)
            .with_context(|| format!("dtrace failed during {tag}: {status}\n{stdout}\n{stderr}"))?;
        Ok((stdout, stderr))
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
