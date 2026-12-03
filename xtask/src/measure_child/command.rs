#[cfg(target_os = "macos")]
use std::os::unix::ffi::OsStrExt as _;
use std::{
    ffi::OsString,
    mem::MaybeUninit,
    os::unix::process::ExitStatusExt as _,
    process::Command,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use clap::Args;
use kithara_devtools::verdict::ChildFailure;
use nix::libc;

#[cfg(target_os = "macos")]
use super::memory;

#[derive(Debug, Args)]
pub(crate) struct MeasureChildArgs {
    /// Retain macOS process memory samples without overwriting an existing run.
    #[cfg(target_os = "macos")]
    #[arg(long)]
    memory_samples: Option<std::path::PathBuf>,
    /// Periodic OS observation interval; final lifetime footprint is retained before reaping.
    #[cfg(target_os = "macos")]
    #[arg(long, default_value_t = 50, value_parser = clap::value_parser!(u64).range(1..=60_000))]
    sample_interval_ms: u64,
    /// Executable and its original arguments.
    #[arg(required = true, num_args = 1.., trailing_var_arg = true, allow_hyphen_values = true)]
    command: Vec<OsString>,
}

pub(crate) fn run(args: &MeasureChildArgs) -> Result<()> {
    let (program, arguments) = args
        .command
        .split_first()
        .context("missing child command")?;
    #[cfg(target_os = "macos")]
    let mut samples = args
        .memory_samples
        .as_deref()
        .map(|path| {
            memory::Sampler::create(
                path,
                Duration::from_millis(args.sample_interval_ms),
                &args.command,
            )
        })
        .transpose()?;
    let started = Instant::now();
    let mut child = Command::new(program)
        .args(arguments)
        .spawn()
        .context("execute measured child")?;
    let child_pid = child.id();
    #[cfg(target_os = "macos")]
    let (status, elapsed, usage, observations) = if let Some(sampler) = samples.as_mut() {
        match sampler.wait(&mut child, started) {
            Ok(status) => status,
            Err(error) => {
                match child.try_wait() {
                    Ok(None) => {
                        child
                            .kill()
                            .context("stop child after observation failure")?;
                        child
                            .wait()
                            .context("reap child after observation failure")?;
                    }
                    Ok(Some(_)) => {}
                    Err(cleanup) if cleanup.raw_os_error() == Some(libc::ECHILD) => {}
                    Err(cleanup) => return Err(error.context(cleanup)),
                }
                return Err(error);
            }
        }
    } else {
        let (status, usage) = wait_for_child(&mut child)?;
        (status, started.elapsed(), usage, Ok(()))
    };
    #[cfg(not(target_os = "macos"))]
    let (status, usage) = wait_for_child(&mut child)?;
    #[cfg(not(target_os = "macos"))]
    let elapsed = started.elapsed();
    let user = cpu_duration(usage.ru_utime)?;
    let system = cpu_duration(usage.ru_stime)?;
    let metrics = serde_json::json!({
        "child_pid": child_pid,
        "wall_seconds": elapsed.as_secs_f64(),
        "user_seconds": user.as_secs_f64(),
        "system_seconds": system.as_secs_f64(),
    });
    #[cfg(target_os = "macos")]
    let finalize = || {
        samples.as_mut().map_or(Ok(()), |sampler| {
            let written = sampler.finish(
                status,
                started,
                elapsed,
                user,
                system,
                observations.as_ref().err(),
            );
            observations.and(written)
        })
    };
    #[cfg(not(target_os = "macos"))]
    let finalize = || Ok(());
    finish_child(status, &metrics, finalize)
}

pub(super) fn finish_child(
    status: std::process::ExitStatus,
    metrics: &serde_json::Value,
    finalize: impl FnOnce() -> Result<()>,
) -> Result<()> {
    eprintln!("KITHARA_NATIVE_TIMING {metrics}");
    if let Err(error) = finalize() {
        eprintln!("KITHARA_NATIVE_OBSERVATION_INCOMPLETE {error:#}");
    }
    if let Some(signal) = status.signal() {
        signal_hook::low_level::emulate_default_handler(signal)
            .context("preserve measured child signal")?;
        bail!("measured child signal did not terminate the observer");
    }
    if !status.success() {
        return Err(ChildFailure::inherited(
            "measured child".to_owned(),
            status.code(),
        ));
    }
    Ok(())
}

#[cfg(target_os = "macos")]
pub(super) fn os_value(value: &std::ffi::OsStr) -> serde_json::Value {
    value.to_str().map_or_else(
        || serde_json::json!({"unix_bytes": value.as_bytes()}),
        |value| serde_json::json!(value),
    )
}

fn cpu_duration(time: libc::timeval) -> Result<Duration> {
    Ok(Duration::from_secs(u64::try_from(time.tv_sec)?)
        + Duration::from_micros(u64::try_from(time.tv_usec)?))
}

pub(super) fn wait_for_child(
    child: &mut std::process::Child,
) -> Result<(std::process::ExitStatus, libc::rusage)> {
    let pid = i32::try_from(child.id()).context("measured child PID")?;
    loop {
        let mut status = 0;
        let mut usage = MaybeUninit::<libc::rusage>::zeroed();
        // SAFETY: both buffers are initialized and aligned; this caller owns the child.
        let result = unsafe { libc::wait4(pid, &mut status, 0, usage.as_mut_ptr()) };
        if result == pid {
            if libc::WIFEXITED(status) || libc::WIFSIGNALED(status) {
                // SAFETY: zero is a valid rusage; terminal wait4 may update its fields.
                return Ok((std::process::ExitStatus::from_raw(status), unsafe {
                    usage.assume_init()
                }));
            }
            continue;
        }
        let error = std::io::Error::last_os_error();
        if error.kind() != std::io::ErrorKind::Interrupted {
            return Err(error).context("wait for measured child and its own CPU usage");
        }
    }
}

#[cfg(target_os = "macos")]
pub(super) fn wait_until_exit(child: &std::process::Child) -> Result<()> {
    loop {
        let mut info = MaybeUninit::<libc::siginfo_t>::zeroed();
        // SAFETY: the aligned output buffer is valid; WNOWAIT leaves this owned PID unreaped.
        let result = unsafe {
            libc::waitid(
                libc::P_PID,
                child.id(),
                info.as_mut_ptr(),
                libc::WEXITED | libc::WNOWAIT,
            )
        };
        if result == 0 {
            return Ok(());
        }
        let error = std::io::Error::last_os_error();
        if error.kind() != std::io::ErrorKind::Interrupted {
            return Err(error).context("wait for measured child exit without reaping");
        }
    }
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use std::{ffi::OsString, path::PathBuf};

    use clap::Parser as _;
    use kithara_test_utils::kithara;

    use crate::{Cli, Command};

    #[kithara::test(platform = apple)]
    #[case::default_interval("samples.jsonl", None, 50)]
    #[case::explicit_interval("run.host", Some("10"), 10)]
    fn process_memory_observation_keeps_child_flags_separate(
        #[case] path: &str,
        #[case] interval: Option<&str>,
        #[case] expected_interval: u64,
    ) {
        let mut arguments = vec!["xtask", "measure-child", "--memory-samples", path];
        if let Some(interval) = interval {
            arguments.extend(["--sample-interval-ms", interval]);
        }
        arguments.extend([
            "--",
            "/usr/bin/true",
            "--original-child-flag",
            "argument with spaces",
        ]);
        let Command::MeasureChild(args) = Cli::try_parse_from(arguments).unwrap().command else {
            panic!("expected measure-child");
        };
        assert_eq!(args.memory_samples, Some(PathBuf::from(path)));
        assert_eq!(args.sample_interval_ms, expected_interval);
        assert_eq!(
            args.command,
            [
                "/usr/bin/true",
                "--original-child-flag",
                "argument with spaces"
            ]
            .map(OsString::from)
        );
    }

    #[kithara::test(platform = apple)]
    fn a_zero_observation_interval_is_rejected() {
        assert!(
            Cli::try_parse_from([
                "xtask",
                "measure-child",
                "--sample-interval-ms",
                "0",
                "--",
                "/usr/bin/true",
            ])
            .is_err()
        );
    }
}
