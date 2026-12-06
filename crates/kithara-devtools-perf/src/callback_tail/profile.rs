use std::{
    env,
    fs::{self, File, OpenOptions},
    io::{ErrorKind, Write as _},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use clap::{Args, Subcommand};
use serde::Deserialize;

use super::{
    collector::{
        CallbackTailCollector, dtrace_script, parse_dtrace_drops, parse_dtrace_line,
        render_markdown, run_verdict_controls,
    },
    model::{
        CallbackTailObservation, CallbackTailReport, CollectionMethod, CollectionProvenance,
        LabProfileOutcome, PcmCheckStatus, VerdictStatus,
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
}

#[derive(Deserialize)]
struct ProbeReceipt {
    device_available: bool,
    device_name: Option<String>,
    pcm_ok: bool,
    error: Option<String>,
}

/// Dispatch CLI callback-tail commands.
///
/// # Errors
///
/// Returns an error if controls fail.
pub fn run(args: &CallbackTailArgs) -> Result<()> {
    match &args.command {
        CallbackTailCommand::Controls => {
            println!(
                "callback-tail verdict controls passed: {}",
                run_verdict_controls()?
            );
            Ok(())
        }
    }
}

/// Execute the `audio-callback-tails` measurement profile and persist attempt artifacts.
///
/// # Errors
///
/// Returns an error when output paths or attempt ledgers cannot be written.
pub fn run_lab_profile(
    workspace_root: &Path,
    output_dir: &Path,
    revision: &str,
    timeout: Duration,
) -> Result<LabProfileOutcome> {
    let (started, started_ms) = (Instant::now(), evidence::unix_ms()?);
    fs::create_dir_all(output_dir).context("create callback-tail output dir")?;
    let (attempt_id, attempt_dir) = allocate_attempt_dir(output_dir, started_ms)?;
    let dirty = cmd_stdout(workspace_root, "git", &["status", "--porcelain"])
        .is_ok_and(|s| !s.trim().is_empty());
    let host = cmd_stdout(Path::new("."), "hostname", &[])
        .map_or_else(|_| "unknown".into(), |s| s.trim().to_owned());
    let mut prov = CollectionProvenance::native(
        revision,
        dirty,
        format!("{}/{}/{host}", env::consts::OS, env::consts::ARCH),
    );
    let mut diags = Vec::new();
    let obs = collect_native(
        workspace_root,
        &attempt_dir,
        started + timeout,
        &mut prov,
        &mut diags,
    )?;
    let report = CallbackTailReport {
        attempt_id,
        started_unix_ms: started_ms,
        finished_unix_ms: evidence::unix_ms()?,
        provenance: prov,
        collector_diagnostics: diags,
        observation: obs,
    };
    persist_report(output_dir, &attempt_dir, &report)?;
    let note = report.observation.verdict.detail;
    let ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    Ok(match report.observation.verdict.status {
        VerdictStatus::Pass => LabProfileOutcome::Pass {
            duration_ms: ms,
            note: Some(note),
        },
        VerdictStatus::Fail => LabProfileOutcome::Fail {
            duration_ms: ms,
            note,
        },
        VerdictStatus::Unavailable => LabProfileOutcome::Unavailable {
            duration_ms: ms,
            note,
        },
    })
}

fn collect_native(
    root: &Path,
    dir: &Path,
    deadline: Instant,
    prov: &mut CollectionProvenance,
    diags: &mut Vec<String>,
) -> Result<CallbackTailObservation> {
    let mut collector = CallbackTailCollector::new(
        consts::DEFAULT_MAX_INTERVALS,
        consts::DEFAULT_MAX_OPEN_STREAMS,
    );
    if !cfg!(target_os = "macos") || cfg!(miri) {
        prov.collection_method = CollectionMethod::UnsupportedPlatform;
        prov.producer_enabled = false;
        diags.push("unsupported platform for native macOS USDT/DTrace".into());
        return Ok(collector.into_observation(0, prov));
    }
    let bin = match prepare_native(root, deadline) {
        Ok(path) => path,
        Err(detail) => {
            prov.collection_method = CollectionMethod::Disabled;
            prov.producer_enabled = false;
            diags.push(detail.to_string());
            return Ok(collector.into_observation(0, prov));
        }
    };
    let (ev_log, out_log, err_log) = (
        dir.join("dtrace.events.log"),
        dir.join("probe.stdout.json"),
        dir.join("dtrace.stderr.log"),
    );
    let script = dtrace_script();
    let (out_f, err_f) = (
        Stdio::from(File::create(&out_log)?),
        Stdio::from(File::create(&err_log)?),
    );
    let mut child = Command::new("dtrace")
        .args(["-q", "-o"])
        .arg(&ev_log)
        .args(["-n"])
        .arg(&script)
        .arg("-c")
        .arg(&bin)
        .stdout(out_f)
        .stderr(err_f)
        .spawn()?;
    while child.try_wait()?.is_none() {
        if Instant::now() >= deadline {
            let _ = (child.kill(), child.wait());
            diags.push("dtrace timed out".into());
            break;
        }
        thread::sleep(Duration::from_millis(consts::POLL_INTERVAL_MS));
    }
    if let Ok(raw) = fs::read_to_string(&out_log)
        && let Some(r) = raw
            .lines()
            .rev()
            .filter_map(|l| serde_json::from_str::<ProbeReceipt>(l).ok())
            .next()
    {
        (prov.device, prov.device_available) = (r.device_name, r.device_available);
        prov.pcm_check = match (r.device_available, r.pcm_ok) {
            (false, _) => PcmCheckStatus::NotRun,
            (true, true) => PcmCheckStatus::Passed,
            (true, false) => PcmCheckStatus::Failed,
        };
        if let Some(detail) = r.error {
            diags.push(format!("probe receipt: {detail}"));
        }
    }
    for line in fs::read_to_string(&ev_log).unwrap_or_default().lines() {
        if let Some(ev) = parse_dtrace_line(line)? {
            collector.push(ev);
        }
    }
    Ok(collector.into_observation(
        parse_dtrace_drops(&fs::read_to_string(&err_log).unwrap_or_default()),
        prov,
    ))
}

pub(super) fn persist_report(
    out: &Path,
    attempt_dir: &Path,
    report: &CallbackTailReport,
) -> Result<()> {
    fs::create_dir_all(attempt_dir)?;
    let md = render_markdown(report);
    for dir in [attempt_dir, out] {
        evidence::write_json(&dir.join("report.json"), report)?;
        fs::write(dir.join("report.md"), &md)?;
    }
    let mut ledger = OpenOptions::new()
        .create(true)
        .append(true)
        .open(out.join("attempts.jsonl"))?;
    writeln!(ledger, "{}", serde_json::to_string(report)?)?;
    Ok(())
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

fn prepare_native(root: &Path, deadline: Instant) -> Result<PathBuf> {
    cmd_stdout(root, "dtrace", &["-q", "-n", "BEGIN { exit(0); }"])?;
    if Instant::now() >= deadline {
        bail!("budget expired before building probe");
    }
    let build = [
        "build",
        "--release",
        "-p",
        "kithara-integration-tests",
        "--bin",
        "callback_tail_probe",
        "--features",
        "all,usdt",
        "--quiet",
    ];
    cmd_stdout(root, "cargo", &build)?;
    let bin = root
        .join(env::var_os("CARGO_TARGET_DIR").unwrap_or_else(|| "target".into()))
        .join("release/callback_tail_probe");
    if !bin.is_file() {
        bail!("missing built probe {}", bin.display());
    }
    if !cmd_stdout(root, "otool", &["-l", &bin.to_string_lossy()])?
        .lines()
        .any(|l| l.split_whitespace().any(|t| t == "__dof_kithara"))
    {
        bail!("missing __dof_kithara section");
    }
    Ok(bin)
}

fn cmd_stdout(root: &Path, prog: &str, args: &[&str]) -> Result<String> {
    let out = Command::new(prog)
        .current_dir(root)
        .args(args)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .output()?;
    if !out.status.success() {
        bail!(
            "{prog} ({:?}): {}",
            out.status.code(),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}
