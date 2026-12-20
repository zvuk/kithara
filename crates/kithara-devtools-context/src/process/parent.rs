use std::{
    process::{Child, ExitStatus},
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use nix::{
    errno::Errno,
    sys::signal::{Signal, killpg},
    unistd::{Pid, getppid},
};

use super::{Cancel, process::supervise_controlled};

/// Supervise a command while its parent remains alive.
///
/// # Errors
/// Returns a wait, cancellation, or parent-exit error.
pub fn supervise_parent(
    child: &mut Child,
    parent: u32,
    cancel: &Cancel,
    grace: Duration,
) -> Result<ExitStatus> {
    let outcome = supervise_controlled(
        child,
        Some(cancel),
        None,
        || {
            let current = u32::try_from(getppid().as_raw()).context("parent process id")?;
            anyhow::ensure!(current == parent, "command parent exited");
            Ok(())
        },
        |child| {
            let signal = match cancel.signal() {
                Some(signal) => Signal::try_from(i32::try_from(signal)?)?,
                None => Signal::SIGTERM,
            };
            terminate(child, signal, grace)
        },
    )?;
    Ok(outcome.status)
}

pub(super) fn terminate(child: &mut Child, signal: Signal, grace: Duration) -> Result<ExitStatus> {
    let process = child.id();
    signal_group(process, signal)?;
    let deadline = Instant::now() + grace;
    let mut status = None;
    loop {
        if status.is_none() {
            status = child.try_wait().context("reap cancelled command")?;
        }
        if !process_group_exists(process)? {
            return status.map_or_else(|| child.wait().context("reap cancelled command"), Ok);
        }
        if Instant::now() >= deadline {
            signal_group(process, Signal::SIGKILL)?;
            let status = status.map_or_else(|| child.wait().context("reap killed command"), Ok)?;
            wait_for_group_exit(process, grace)?;
            return Ok(status);
        }
        thread::sleep(super::consts::CHILD_POLL);
    }
}

fn wait_for_group_exit(process: u32, grace: Duration) -> Result<()> {
    let deadline = Instant::now() + grace;
    while process_group_exists(process)? {
        if Instant::now() >= deadline {
            bail!("killed owned process group did not exit");
        }
        thread::sleep(super::consts::CHILD_POLL);
    }
    Ok(())
}

#[cfg(target_os = "macos")]
mod platform {
    use anyhow::{Context, Result};

    pub(super) fn process_group_exists(process: u32) -> Result<bool> {
        let process = i32::try_from(process).context("convert owned process group id")?;
        super::super::macos::group_has_exited(process).map(|exited| !exited)
    }
}

#[cfg(not(target_os = "macos"))]
mod platform {
    use anyhow::{Context, Result};
    use nix::{errno::Errno, sys::signal::kill, unistd::Pid};

    pub(super) fn process_group_exists(process: u32) -> Result<bool> {
        let process = i32::try_from(process).context("convert owned process group id")?;
        let group = process
            .checked_neg()
            .context("negate owned process group id")?;
        match kill(Pid::from_raw(group), None) {
            Ok(()) | Err(Errno::EPERM) => Ok(true),
            Err(Errno::ESRCH) => Ok(false),
            Err(error) => Err(error).context("probe owned process group"),
        }
    }
}

use platform::process_group_exists;

fn signal_group(process: u32, signal: Signal) -> Result<()> {
    let process = i32::try_from(process).context("convert owned process id")?;
    match killpg(Pid::from_raw(process), signal) {
        Ok(()) | Err(Errno::ESRCH) => Ok(()),
        Err(error) => Err(error).context("signal owned process group"),
    }
}
