use std::{
    env,
    fs::{self, File},
    io::{BufReader, ErrorKind, Read as _},
    path::{Path, PathBuf},
    process::ExitStatus,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};
use cargo_metadata::{Message, TargetKind};
use clap::{Args, Subcommand};
use kithara_devtools_context::{
    common::process::{ProcessError, ProcessRequest, run_process},
    consts as context_consts, io,
    lock::FileLock,
};
use serde::Deserialize;
use tempfile::TempDir;

use super::{
    collector::{
        CallbackTailCollector, dtrace_recorder_error, dtrace_script, dtrace_word,
        parse_dtrace_drops, parse_dtrace_events_bounded, render_markdown, run_verdict_controls,
        verify_event_log,
    },
    model::{
        CallbackTailObservation, CallbackTailReport, CollectionMethod, CollectionProvenance,
        LabProfileOutcome, PcmCheckStatus, PcmEvidence, VerdictStatus,
    },
};
use crate::{consts, evidence};

#[derive(Debug, Args)]
pub struct CallbackTailArgs {
    #[command(subcommand)]
    command: CallbackTailCommand,
}

#[derive(Debug, Subcommand)]
enum CallbackTailCommand {
    /// Run deterministic verdict and failure controls.
    Controls,
    /// Print the `DTrace` script that records the callback operations.
    Script,
    /// Require an exact count of complete callback intervals in a `DTrace` event log.
    VerifyEvents {
        #[arg(long)]
        log: PathBuf,
        #[arg(long)]
        diagnostics: PathBuf,
        #[arg(long)]
        intervals: u64,
    },
    /// Admit the native outer callback boundary and its enabled raw emitter
    /// under `RTSan` and `DTrace`; this is what `just test rtsan-callback-tail` runs.
    RtsanAdmit,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
pub(super) struct ProbeReceipt {
    pub(super) device_available: bool,
    #[serde(default)]
    pub(super) pcm_ok: bool,
}

#[derive(Deserialize)]
struct RawProbeReceipt {
    device_available: bool,
    device_name: Option<String>,
    pcm_ok: bool,
    error: Option<String>,
    #[serde(default)]
    sample_rate: Option<u32>,
    #[serde(default)]
    frames: Option<u64>,
    #[serde(default)]
    non_finite: Option<u64>,
    #[serde(default)]
    clipped: Option<u64>,
    #[serde(default)]
    peak: Option<f32>,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct EventLogBounds {
    pub(super) max_bytes: u64,
    pub(super) max_events: usize,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum CollectorStatus {
    Clean,
    NonZero(Option<i32>),
    TimedOut,
}

enum RunOutcome {
    Missing(String),
    TimedOut,
    Exited(ExitStatus),
}

enum PrepareOutcome {
    Ready(PathBuf),
    Unavailable(String),
    Failed(String),
}

pub(super) struct SupervisedRunner<'a> {
    pub(super) root: &'a Path,
    pub(super) log_dir: &'a Path,
    pub(super) deadline: Instant,
}

impl SupervisedRunner<'_> {
    fn run_captured(
        &self,
        tag: &str,
        program: &str,
        args: &[&str],
        stdout_path: &Path,
        stderr_path: &Path,
    ) -> Result<RunOutcome> {
        let timeout = remaining_budget(self.deadline, tag)?;
        let arg_strings: Vec<String> = args.iter().map(|arg| (*arg).to_owned()).collect();
        match run_process(&ProcessRequest {
            program,
            args: &arg_strings,
            cwd: self.root,
            stdout_path,
            stderr_path,
            timeout,
        }) {
            Ok(outcome) if outcome.timed_out => Ok(RunOutcome::TimedOut),
            Ok(outcome) => Ok(RunOutcome::Exited(outcome.status)),
            Err(ProcessError::MissingExecutable(msg)) => Ok(RunOutcome::Missing(msg)),
            Err(ProcessError::Io(err)) => Err(err).with_context(|| format!("run {program}")),
        }
    }

    pub(super) fn run_checked(&self, tag: &str, program: &str, args: &[&str]) -> Result<Vec<u8>> {
        let stdout_path = self.log_dir.join(format!("{tag}.stdout.log"));
        let stderr_path = self.log_dir.join(format!("{tag}.stderr.log"));
        match self.run_captured(tag, program, args, &stdout_path, &stderr_path)? {
            RunOutcome::Missing(msg) => bail!("{tag}: {msg}"),
            RunOutcome::TimedOut => bail!("{tag}: {program} timed out"),
            RunOutcome::Exited(status) if !status.success() => {
                let stderr = fs::read_to_string(&stderr_path).unwrap_or_default();
                bail!("{tag}: {program} ({:?}): {}", status.code(), stderr.trim());
            }
            RunOutcome::Exited(_) => fs::read(&stdout_path)
                .with_context(|| format!("read {tag} stdout {}", stdout_path.display())),
        }
    }
}

pub(super) fn remaining_budget(deadline: Instant, step: &str) -> Result<Duration> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        bail!("budget expired before {step}");
    }
    Ok(remaining)
}

/// Dispatch CLI callback-tail commands.
/// # Errors
/// Returns an error if controls fail, an event log lacks the expected enabled
/// records, or the `RTSan` admission does not hold.
pub fn run(args: &CallbackTailArgs, root: &Path) -> Result<()> {
    match &args.command {
        CallbackTailCommand::Controls => {
            println!(
                "callback-tail verdict controls passed: {}",
                run_verdict_controls()?
            );
            Ok(())
        }
        CallbackTailCommand::Script => {
            println!("{}", dtrace_script());
            Ok(())
        }
        CallbackTailCommand::VerifyEvents {
            log,
            diagnostics,
            intervals,
        } => {
            let text = fs::read_to_string(log)
                .with_context(|| format!("read event log {}", log.display()))?;
            let diag = fs::read_to_string(diagnostics)
                .with_context(|| format!("read dtrace diagnostics {}", diagnostics.display()))?;
            verify_event_log(&text, &diag, *intervals)?;
            println!("callback-tail enabled records verified: {intervals} intervals");
            Ok(())
        }
        CallbackTailCommand::RtsanAdmit => super::rtsan::run_admission(root),
    }
}

/// Run the `audio-callback-tails` measurement profile and persist run artifacts.
/// # Errors
/// Returns an error when output paths or run ledgers cannot be written.
pub fn run_lab_profile(
    workspace_root: &Path,
    output_dir: &Path,
    revision: &str,
    timeout: Duration,
) -> Result<(LabProfileOutcome, FileLock)> {
    let (started, started_ms) = (Instant::now(), evidence::unix_ms()?);
    io::ensure_real_dir_within(workspace_root, output_dir, "callback-tail output")?;
    let (attempt_id, attempt_dir) = allocate_attempt_dir(output_dir, started_ms)?;
    let deadline = started + timeout;
    let scratch = TempDir::new_in(&attempt_dir).context("create scratch log dir")?;
    let runner = SupervisedRunner {
        root: workspace_root,
        log_dir: scratch.path(),
        deadline,
    };
    let dirty = runner
        .run_checked("git-status", "git", &["status", "--porcelain"])
        .is_ok_and(|bytes| !String::from_utf8_lossy(&bytes).trim().is_empty());
    let host = runner.run_checked("hostname", "hostname", &[]).map_or_else(
        |_| "unknown".into(),
        |bytes| String::from_utf8_lossy(&bytes).trim().to_owned(),
    );
    drop(scratch);

    let mut prov = CollectionProvenance::native(
        revision,
        dirty,
        format!("{}/{}/{host}", env::consts::OS, env::consts::ARCH),
    );
    let mut diags = Vec::new();
    let (obs, pcm_evidence) = collect_native(
        workspace_root,
        &attempt_dir,
        deadline,
        &mut prov,
        &mut diags,
    )?;
    let report = CallbackTailReport {
        attempt_id,
        started_unix_ms: started_ms,
        finished_unix_ms: evidence::unix_ms()?,
        provenance: prov,
        pcm_evidence,
        collector_diagnostics: diags,
        observation: obs,
    };
    let publish_lock = persist_report(output_dir, &attempt_dir, &report)?;
    let attempt_id = report.attempt_id;
    let note = report.observation.verdict.detail;
    let ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    let outcome = match report.observation.verdict.status {
        VerdictStatus::Pass => LabProfileOutcome::Pass {
            attempt_id,
            duration_ms: ms,
            note: Some(note),
        },
        VerdictStatus::Fail => LabProfileOutcome::Fail {
            attempt_id,
            duration_ms: ms,
            note,
        },
        VerdictStatus::Unavailable => LabProfileOutcome::Unavailable {
            attempt_id,
            duration_ms: ms,
            note,
        },
    };
    Ok((outcome, publish_lock))
}

fn collect_native(
    root: &Path,
    dir: &Path,
    deadline: Instant,
    prov: &mut CollectionProvenance,
    diags: &mut Vec<String>,
) -> Result<(CallbackTailObservation, Option<PcmEvidence>)> {
    let mut collector = CallbackTailCollector::new(
        consts::DEFAULT_MAX_INTERVALS,
        consts::DEFAULT_MAX_OPEN_STREAMS,
    );
    if !cfg!(target_os = "macos") || cfg!(miri) {
        prov.collection_method = CollectionMethod::UnsupportedPlatform;
        prov.producer_enabled = false;
        diags.push("unsupported platform for native macOS USDT/DTrace".into());
        return Ok((collector.into_observation(0, prov), None));
    }
    let scratch = TempDir::new_in(dir).context("create prepare scratch dir")?;
    let runner = SupervisedRunner {
        root,
        log_dir: scratch.path(),
        deadline,
    };
    let bin = match prepare_native(&runner) {
        PrepareOutcome::Ready(path) => path,
        PrepareOutcome::Unavailable(detail) => {
            prov.collection_method = CollectionMethod::Disabled;
            prov.producer_enabled = false;
            diags.push(detail);
            return Ok((collector.into_observation(0, prov), None));
        }
        PrepareOutcome::Failed(detail) => {
            diags.push(detail.clone());
            prov.collector_error = Some(detail);
            return Ok((collector.into_observation(0, prov), None));
        }
    };
    drop(scratch);

    let (ev_log, out_log, err_log) = (
        dir.join("dtrace.events.log"),
        dir.join("probe.stdout.json"),
        dir.join("dtrace.stderr.log"),
    );
    let script = dtrace_script();
    let probe_cmd = native_probe_command(&bin);
    let dtrace_args = [
        "-q",
        "-o",
        &ev_log.to_string_lossy(),
        "-n",
        &script,
        "-c",
        &probe_cmd,
    ];
    let runner = SupervisedRunner {
        root,
        log_dir: dir,
        deadline,
    };
    let status =
        match runner.run_captured("dtrace-collect", "dtrace", &dtrace_args, &out_log, &err_log) {
            Ok(RunOutcome::Exited(st)) if st.success() => CollectorStatus::Clean,
            Ok(RunOutcome::Exited(st)) => CollectorStatus::NonZero(st.code()),
            Ok(RunOutcome::TimedOut) => CollectorStatus::TimedOut,
            Ok(RunOutcome::Missing(msg)) => {
                prov.collection_method = CollectionMethod::Disabled;
                prov.producer_enabled = false;
                diags.push(msg);
                return Ok((collector.into_observation(0, prov), None));
            }
            Err(err) => {
                let msg = err.to_string();
                diags.push(msg.clone());
                prov.collector_error = Some(msg);
                return Ok((collector.into_observation(0, prov), None));
            }
        };

    let (receipt, pcm_evidence) = parse_probe_receipt(&out_log, prov, diags)
        .map_or((None, None), |(receipt, pcm)| (Some(receipt), pcm));
    apply_collector_outcome(status, receipt, prov, diags);
    let drops = read_dtrace_stderr(&err_log, prov, diags);
    feed_dtrace_events(&ev_log, &mut collector, prov, diags);
    Ok((collector.into_observation(drops, prov), pcm_evidence))
}

pub(super) fn read_dtrace_stderr(
    err_log: &Path,
    prov: &mut CollectionProvenance,
    diags: &mut Vec<String>,
) -> u64 {
    let text = match fs::read_to_string(err_log) {
        Ok(text) => text,
        Err(err) => {
            let msg = format!("read dtrace stderr {}: {err}", err_log.display());
            diags.push(msg.clone());
            prov.collector_error.get_or_insert(msg);
            return 0;
        }
    };
    if let Some(marker) = dtrace_recorder_error(&text) {
        let msg = format!("dtrace reported a recorder error: {marker}");
        diags.push(msg.clone());
        prov.collector_error.get_or_insert(msg);
    }
    parse_dtrace_drops(&text)
}

pub(super) fn native_probe_command(bin: &Path) -> String {
    format!(
        "{} --duration-ms {}",
        dtrace_word(&bin.to_string_lossy()),
        consts::PROFILE_DURATION_MS
    )
}

pub(super) fn native_build_args() -> Vec<String> {
    vec![
        "build".to_owned(),
        "--profile".to_owned(),
        consts::PROFILE_BUILD_PROFILE.to_owned(),
        "-p".to_owned(),
        consts::PROFILE_BUILD_PACKAGE.to_owned(),
        "--bin".to_owned(),
        consts::PROBE_BIN_NAME.to_owned(),
        "--features".to_owned(),
        consts::PROFILE_BUILD_FEATURES.join(","),
        "--message-format=json".to_owned(),
        "--quiet".to_owned(),
    ]
}

fn read_bounded_event_log(ev_log: &Path, max_bytes: u64) -> Result<(String, bool)> {
    let file = File::open(ev_log)?;
    let mut buf = Vec::new();
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut buf)?;
    if u64::try_from(buf.len()).unwrap_or(u64::MAX) > max_bytes {
        return Ok((String::new(), true));
    }
    let text = String::from_utf8(buf).context("decode dtrace event log as UTF-8")?;
    Ok((text, false))
}

pub(super) fn feed_dtrace_events(
    ev_log: &Path,
    collector: &mut CallbackTailCollector,
    prov: &mut CollectionProvenance,
    diags: &mut Vec<String>,
) {
    feed_dtrace_events_with_bounds(
        ev_log,
        EventLogBounds {
            max_bytes: consts::MAX_EVENT_LOG_BYTES,
            max_events: consts::MAX_PARSED_EVENTS,
        },
        collector,
        prov,
        diags,
    );
}

pub(super) fn feed_dtrace_events_with_bounds(
    ev_log: &Path,
    bounds: EventLogBounds,
    collector: &mut CallbackTailCollector,
    prov: &mut CollectionProvenance,
    diags: &mut Vec<String>,
) {
    let (raw, byte_overflow) = match read_bounded_event_log(ev_log, bounds.max_bytes) {
        Ok(res) => res,
        Err(err) => {
            if prov.device_available {
                let msg = format!("read dtrace event log {}: {err}", ev_log.display());
                diags.push(msg.clone());
                prov.collector_error.get_or_insert(msg);
            }
            return;
        }
    };
    if byte_overflow {
        collector.record_capacity_drop(1);
        diags.push(format!(
            "dtrace event log exceeded {}-byte bound",
            bounds.max_bytes
        ));
        return;
    }
    match parse_dtrace_events_bounded(&raw, bounds.max_events) {
        Ok((events, overflow)) => {
            for ev in events {
                collector.push(ev);
            }
            if overflow > 0 {
                collector.record_capacity_drop(overflow);
                diags.push(format!(
                    "dtrace event log exceeded {}-event bound ({overflow} dropped)",
                    bounds.max_events
                ));
            }
        }
        Err(err) => {
            let msg = format!("dtrace event parse failed: {err}");
            diags.push(msg.clone());
            prov.collector_error.get_or_insert(msg);
        }
    }
}

pub(super) fn parse_probe_receipt(
    out_log: &Path,
    prov: &mut CollectionProvenance,
    diags: &mut Vec<String>,
) -> Option<(ProbeReceipt, Option<PcmEvidence>)> {
    let raw = fs::read_to_string(out_log).ok()?;
    let receipt = raw
        .lines()
        .rev()
        .filter_map(|line| serde_json::from_str::<RawProbeReceipt>(line).ok())
        .next()?;
    prov.device = receipt
        .device_name
        .map(|name| name.trim().to_owned())
        .filter(|name| !name.is_empty());
    prov.device_available = receipt.device_available;
    if receipt.device_available && prov.device.is_none() {
        diags.push("probe receipt missing actual output device identity".into());
    }
    let pcm_evidence =
        if let (Some(sample_rate), Some(frames), Some(non_finite), Some(clipped), Some(peak)) = (
            receipt.sample_rate,
            receipt.frames,
            receipt.non_finite,
            receipt.clipped,
            receipt.peak,
        ) {
            Some(PcmEvidence {
                peak,
                sample_rate,
                clipped,
                frames,
                non_finite,
            })
        } else {
            None
        };
    let pcm_valid = receipt.pcm_ok && pcm_evidence.is_some_and(PcmEvidence::is_consistent);
    prov.pcm_check = match (receipt.device_available, pcm_valid) {
        (false, _) => PcmCheckStatus::NotRun,
        (true, true) => PcmCheckStatus::Passed,
        (true, false) => {
            if receipt.pcm_ok {
                diags.push("probe receipt missing or inconsistent PCM evidence".into());
            }
            PcmCheckStatus::Failed
        }
    };
    if let Some(detail) = receipt.error {
        diags.push(format!("probe receipt: {detail}"));
    }
    Some((
        ProbeReceipt {
            device_available: receipt.device_available,
            pcm_ok: receipt.pcm_ok,
        },
        pcm_evidence,
    ))
}

pub(super) fn apply_collector_outcome(
    status: CollectorStatus,
    receipt: Option<ProbeReceipt>,
    prov: &mut CollectionProvenance,
    diags: &mut Vec<String>,
) {
    let err = match status {
        CollectorStatus::Clean => receipt
            .is_none()
            .then(|| "probe exited cleanly without a receipt".to_owned()),
        CollectorStatus::TimedOut => Some("dtrace timed out".to_owned()),
        CollectorStatus::NonZero(code) => {
            let expected = receipt.is_some_and(|r| {
                (!r.device_available && code == Some(consts::PROBE_EXIT_UNAVAILABLE))
                    || (r.device_available
                        && !r.pcm_ok
                        && code == Some(consts::PROBE_EXIT_PCM_FAILED))
            });
            (!expected).then(|| format!("dtrace exited with {code:?}"))
        }
    };
    if let Some(msg) = err {
        diags.push(msg.clone());
        prov.collector_error.get_or_insert(msg);
    }
}

pub(super) fn persist_report(
    out: &Path,
    attempt_dir: &Path,
    report: &CallbackTailReport,
) -> Result<FileLock> {
    io::ensure_real_dir_within(out, attempt_dir, "callback-tail attempt output")?;
    let lock = io::lock_publication(
        out,
        context_consts::CALLBACK_TAIL_PUBLISH_LOCK,
        "callback-tail publication",
    )?;
    let json = serde_json::to_vec_pretty(report).context("serialize callback-tail report")?;
    let md = render_markdown(report);
    let line = serde_json::to_string(report).context("serialize callback-tail ledger entry")?;
    for dir in [attempt_dir, out] {
        io::atomic_write(&dir.join("report.json"), &json)?;
        io::atomic_write(&dir.join("report.md"), md.as_bytes())?;
    }
    io::append_line_synced(&out.join("attempts.jsonl"), &line)?;
    Ok(lock)
}

fn allocate_attempt_dir(out: &Path, unix_ms: u64) -> Result<(String, PathBuf)> {
    for seq in 0_u32.. {
        let id = format!("attempt-{unix_ms}-{seq}");
        let path = out.join(&id);
        match fs::create_dir(&path) {
            Ok(()) => return Ok((id, path)),
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e).context("create attempt dir"),
        }
    }
    unreachable!()
}

fn prepare_native(runner: &SupervisedRunner<'_>) -> PrepareOutcome {
    match preflight_dtrace(runner) {
        Ok(None) => {}
        Ok(Some(unavailable)) => return PrepareOutcome::Unavailable(unavailable),
        Err(err) => return PrepareOutcome::Failed(err.to_string()),
    }
    let build_args = native_build_args();
    let build_arg_refs: Vec<&str> = build_args.iter().map(String::as_str).collect();
    let build_out = match runner.run_checked("cargo-build", "cargo", &build_arg_refs) {
        Ok(bytes) => bytes,
        Err(err) => return PrepareOutcome::Failed(err.to_string()),
    };
    let bin = match parse_probe_executable(&build_out) {
        Ok(path) if path.is_file() => path,
        Ok(path) => {
            return PrepareOutcome::Failed(format!("missing built probe {}", path.display()));
        }
        Err(err) => return PrepareOutcome::Failed(err.to_string()),
    };
    let bin_arg = bin.to_string_lossy().into_owned();
    let otool_out = match runner.run_checked("otool", "otool", &["-l", &bin_arg]) {
        Ok(bytes) => bytes,
        Err(err) => return PrepareOutcome::Failed(err.to_string()),
    };
    let has_dof = String::from_utf8_lossy(&otool_out)
        .lines()
        .any(|line| line.split_whitespace().any(|tok| tok == "__dof_kithara"));
    if !has_dof {
        return PrepareOutcome::Failed("missing __dof_kithara section".into());
    }
    PrepareOutcome::Ready(bin)
}

fn preflight_dtrace(runner: &SupervisedRunner<'_>) -> Result<Option<String>> {
    let stdout_path = runner.log_dir.join("dtrace-preflight.stdout.log");
    let stderr_path = runner.log_dir.join("dtrace-preflight.stderr.log");
    match runner.run_captured(
        "dtrace-preflight",
        "dtrace",
        &["-q", "-n", "BEGIN { exit(0); }"],
        &stdout_path,
        &stderr_path,
    )? {
        RunOutcome::Missing(msg) => Ok(Some(msg)),
        RunOutcome::TimedOut => bail!("dtrace preflight timed out"),
        RunOutcome::Exited(status) if status.success() => Ok(None),
        RunOutcome::Exited(status) => {
            let stderr = fs::read_to_string(&stderr_path).unwrap_or_default();
            Ok(Some(format!(
                "dtrace ({:?}): {}",
                status.code(),
                stderr.trim()
            )))
        }
    }
}

pub(super) fn parse_probe_executable(cargo_json: &[u8]) -> Result<PathBuf> {
    let mut found = None;
    for message in Message::parse_stream(BufReader::new(cargo_json)) {
        let Message::CompilerArtifact(artifact) = message.context("parse cargo JSON message")?
        else {
            continue;
        };
        if !artifact.profile.test
            && artifact.target.kind == [TargetKind::Bin]
            && artifact.target.name == consts::PROBE_BIN_NAME
            && let Some(path) = artifact.executable
        {
            ensure!(
                found.is_none(),
                "cargo reported multiple `{}` executables",
                consts::PROBE_BIN_NAME
            );
            found = Some(PathBuf::from(path));
        }
    }
    found.with_context(|| {
        format!(
            "cargo did not report a `{}` binary executable",
            consts::PROBE_BIN_NAME
        )
    })
}
