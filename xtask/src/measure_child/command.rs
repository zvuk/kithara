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
    /// Interval between OS observations; peaks are sampled, not allocator peaks.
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
        .map(|path| memory::Sampler::create(path, Duration::from_millis(args.sample_interval_ms)))
        .transpose()?;
    let started = Instant::now();
    let mut child = Command::new(program)
        .args(arguments)
        .spawn()
        .context("execute measured child")?;
    let child_pid = child.id();
    #[cfg(target_os = "macos")]
    let (status, elapsed, usage) = if let Some(sampler) = samples.as_mut() {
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
        let (status, usage) =
            wait_for_child(&mut child, 0)?.context("measured child did not exit")?;
        (status, started.elapsed(), usage)
    };
    #[cfg(not(target_os = "macos"))]
    let (status, usage) = wait_for_child(&mut child, 0)?.context("measured child did not exit")?;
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
    if let Some(sampler) = samples.as_mut() {
        sampler.finish(status, started, elapsed, user, system)?;
    }
    eprintln!("KITHARA_NATIVE_TIMING {metrics}");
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

fn cpu_duration(time: libc::timeval) -> Result<Duration> {
    Ok(Duration::from_secs(u64::try_from(time.tv_sec)?)
        + Duration::from_micros(u64::try_from(time.tv_usec)?))
}

pub(super) fn wait_for_child(
    child: &mut std::process::Child,
    options: libc::c_int,
) -> Result<Option<(std::process::ExitStatus, libc::rusage)>> {
    let pid = i32::try_from(child.id()).context("measured child PID")?;
    loop {
        let mut status = 0;
        let mut usage = MaybeUninit::<libc::rusage>::uninit();
        // SAFETY: wait4 owns this child; both output pointers have the required size/alignment.
        let result = unsafe { libc::wait4(pid, &mut status, options, usage.as_mut_ptr()) };
        if result == pid {
            // SAFETY: successful wait4 initialized the complete usage record.
            return Ok(Some((std::process::ExitStatus::from_raw(status), unsafe {
                usage.assume_init()
            })));
        }
        if result == 0 {
            return Ok(None);
        }
        let error = std::io::Error::last_os_error();
        if error.kind() != std::io::ErrorKind::Interrupted {
            return Err(error).context("wait for measured child and its own CPU usage");
        }
    }
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use clap::Parser as _;

    use crate::Cli;

    #[test]
    fn process_memory_observation_keeps_child_flags_separate() {
        assert!(
            Cli::try_parse_from([
                "xtask",
                "measure-child",
                "--memory-samples",
                "samples.jsonl",
                "--sample-interval-ms",
                "10",
                "--",
                "/usr/bin/true",
                "--original-child-flag",
            ])
            .is_ok()
        );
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
