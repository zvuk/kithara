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

use super::{Cancel, owned::supervise_controlled};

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
    let started = Instant::now();
    loop {
        if !process_group_exists(process)? {
            return child.wait().context("reap cancelled command");
        }
        if started.elapsed() >= grace {
            signal_group(process, Signal::SIGKILL)?;
            let status = child.wait().context("reap killed command")?;
            wait_for_group_exit(process, grace)?;
            return Ok(status);
        }
        thread::sleep(super::consts::CHILD_POLL);
    }
}

fn wait_for_group_exit(process: u32, grace: Duration) -> Result<()> {
    let started = Instant::now();
    while process_group_exists(process)? {
        if started.elapsed() >= grace {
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

    #[cfg(any(target_os = "linux", target_os = "android"))]
    use super::procfs::has_live_member;

    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    fn has_live_member(_: i32) -> bool {
        true
    }

    pub(super) fn process_group_exists(process: u32) -> Result<bool> {
        let process = i32::try_from(process).context("convert owned process group id")?;
        let group = process
            .checked_neg()
            .context("negate owned process group id")?;
        match kill(Pid::from_raw(group), None) {
            Ok(()) => Ok(has_live_member(process)),
            Err(Errno::EPERM) => Ok(true),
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

#[cfg(any(target_os = "linux", target_os = "android"))]
mod procfs {
    use std::{fs, io};

    /// Keep the leader waitable. Signal zero also counts zombies.
    pub(super) fn has_live_member(group: i32) -> bool {
        scan(group).unwrap_or(true)
    }

    fn scan(group: i32) -> io::Result<bool> {
        let current = std::process::id().to_string();
        if fs::read_link("/proc/self")? != std::path::Path::new(&current) {
            return Ok(true);
        }
        for entry in fs::read_dir("/proc")? {
            let entry = entry?;
            let name = entry.file_name();
            if !name.as_encoded_bytes().iter().all(u8::is_ascii_digit) {
                continue;
            }
            let stat = match fs::read(entry.path().join("stat")) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                result => result?,
            };
            if live_member(&stat, group).unwrap_or(true) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn live_member(stat: &[u8], group: i32) -> Option<bool> {
        let fields = stat.rsplit(|byte| *byte == b')').next()?;
        let mut fields = fields.split(|byte| *byte == b' ').skip(1);
        let state = fields.next()?;
        let pgrp = std::str::from_utf8(fields.nth(1)?)
            .ok()?
            .parse::<i32>()
            .ok()?;
        Some(pgrp == group && !matches!(state, b"Z" | b"X" | b"x"))
    }

    #[cfg(test)]
    mod tests {
        use super::live_member;

        #[test]
        fn group_probe_skips_zombies_and_ignores_command_bytes() {
            assert_eq!(live_member(b"7 (a) \xff) S 1 7 0", 7), Some(true));
            assert_eq!(live_member(b"7 (sh) Z 1 7 0", 7), Some(false));
            assert_eq!(live_member(b"8 (sh) S 1 9 0", 7), Some(false));
        }
    }
}
