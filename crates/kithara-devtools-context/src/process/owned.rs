use std::{
    ffi::c_int,
    io::Read as _,
    process::{Child, Command, ExitStatus, Output, Stdio},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};
use signal_hook::{
    SigId,
    consts::signal::{SIGINT, SIGTERM},
    flag, low_level,
};

use super::consts;

#[cfg(unix)]
mod platform {
    use std::{
        os::unix::process::CommandExt as _,
        process::{Child, Command, ExitStatus},
        time::Duration,
    };

    use anyhow::{Context, Result};
    use nix::{
        errno::Errno,
        sys::signal::{Signal, killpg},
        unistd::Pid,
    };

    /// Children of a run get their own process group, including commands they spawn.
    pub fn isolate(command: &mut Command) {
        command.process_group(0);
    }

    pub(super) fn kill_owned(child: &mut Child) -> Result<()> {
        let pid = i32::try_from(child.id()).context("child process group id")?;
        match killpg(Pid::from_raw(pid), Signal::SIGKILL) {
            Ok(()) | Err(Errno::ESRCH) => Ok(()),
            Err(error) => kill_error(error, pid),
        }
    }

    #[cfg(target_os = "macos")]
    mod kill_result {
        use anyhow::{Context, Result};
        use nix::errno::Errno;

        pub(super) fn kill_error(error: Errno, pid: i32) -> Result<()> {
            if error == Errno::EPERM && super::super::super::macos::group_has_exited(pid)? {
                return Ok(());
            }
            Err(error).context("stopping owned process group")
        }
    }

    #[cfg(not(target_os = "macos"))]
    mod kill_result {
        use anyhow::{Context, Result};
        use nix::errno::Errno;

        pub(super) fn kill_error(error: Errno, _pid: i32) -> Result<()> {
            Err(error).context("stopping owned process group")
        }
    }

    use kill_result::kill_error;

    /// Asks the owned group to stop, and kills it if its leader is still running
    /// once `grace` is up.
    ///
    /// # Errors
    /// Returns an error if the group cannot be signaled, waited on, or reaped.
    pub fn terminate(child: &mut Child, grace: Duration) -> Result<ExitStatus> {
        let pid = i32::try_from(child.id()).context("child process group id")?;
        match killpg(Pid::from_raw(pid), Signal::SIGTERM) {
            Ok(()) | Err(Errno::ESRCH) => {}
            Err(error) => return Err(error).context("asking the owned group to stop"),
        }
        super::reap(child, grace, "terminated command")?
            .map_or_else(|| super::stop(child, "terminated command"), Ok)
    }
}

#[cfg(not(unix))]
mod platform {
    use std::{
        process::{Child, Command, ExitStatus},
        time::Duration,
    };

    use anyhow::{Context, Result, bail};

    use super::super::consts;

    pub fn isolate(_command: &mut Command) {}

    pub(super) fn kill_owned(child: &mut Child) -> Result<()> {
        let mut taskkill = Command::new("taskkill")
            .args(["/PID", &child.id().to_string(), "/T", "/F"])
            .spawn()
            .context("stopping owned process tree")?;
        let status = if let Some(status) = super::reap(&mut taskkill, consts::GRACE, "taskkill")? {
            status
        } else {
            taskkill.kill().context("stopping timed-out taskkill")?;
            super::reap(&mut taskkill, consts::GRACE, "taskkill")?
                .context("taskkill did not exit")?;
            bail!("taskkill exceeded its deadline");
        };
        if !status.success() && child.try_wait()?.is_none() {
            bail!("taskkill failed: {status}");
        }
        Ok(())
    }

    /// Windows has no request to stop a process tree, only the kill.
    ///
    /// # Errors
    /// Returns an error if the owned tree cannot be stopped or reaped.
    pub fn terminate(child: &mut Child, _grace: Duration) -> Result<ExitStatus> {
        super::stop(child, "terminated command")
    }
}

pub use platform::{isolate, terminate};

#[cfg(target_os = "macos")]
mod exit_probe {
    use std::process::Child;

    use anyhow::Result;

    pub(super) fn has_exited(child: &mut Child) -> Result<bool> {
        super::super::macos::has_exited(child)
    }
}

#[cfg(any(
    all(target_os = "linux", not(target_env = "uclibc")),
    target_os = "android",
    target_os = "freebsd",
    target_os = "haiku",
))]
mod exit_probe {
    use std::process::Child;

    use anyhow::{Context, Result};
    use nix::{
        errno::Errno,
        sys::wait::{Id, WaitPidFlag, WaitStatus, waitid},
        unistd::Pid,
    };

    /// Keep the leader PID reserved until the group receives its final signal.
    pub(super) fn has_exited(child: &mut Child) -> Result<bool> {
        let pid = Pid::from_raw(i32::try_from(child.id()).context("owned process id")?);
        let flags = WaitPidFlag::WEXITED | WaitPidFlag::WNOHANG | WaitPidFlag::WNOWAIT;
        loop {
            match waitid(Id::Pid(pid), flags) {
                Err(Errno::EINTR) => {}
                result => {
                    return Ok(matches!(
                        result?,
                        WaitStatus::Exited(..) | WaitStatus::Signaled(..)
                    ));
                }
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use std::process::Command;

        use super::*;
        use crate::process::spawn;

        #[test]
        fn exit_probe_keeps_the_leader_waitable_until_group_cleanup() {
            let mut child = spawn(Command::new("sh").args(["-c", "exit 7"])).unwrap();
            let pid = Pid::from_raw(i32::try_from(child.id()).unwrap());
            let flags = WaitPidFlag::WEXITED | WaitPidFlag::WNOWAIT;
            let exited = WaitStatus::Exited(pid, 7);
            assert_eq!(waitid(Id::Pid(pid), flags).unwrap(), exited);

            assert!(has_exited(&mut child).unwrap());
            let pending = waitid(Id::Pid(pid), flags | WaitPidFlag::WNOHANG);
            assert_eq!(child.wait().unwrap().code(), Some(7));
            assert_eq!(pending.unwrap(), exited);
        }
    }
}

#[cfg(not(any(
    target_os = "macos",
    all(target_os = "linux", not(target_env = "uclibc")),
    target_os = "android",
    target_os = "freebsd",
    target_os = "haiku",
)))]
mod exit_probe {
    use std::process::Child;

    use anyhow::Result;

    pub(super) fn has_exited(child: &mut Child) -> Result<bool> {
        Ok(child.try_wait()?.is_some())
    }
}

/// Starts `command` in its own process group.
///
/// # Errors
/// Returns an error if the command cannot start.
pub fn spawn(command: &mut Command) -> Result<Child> {
    isolate(command);
    command.spawn().context("spawning owned command")
}

/// Kills the owned group of `child` and reaps it.
///
/// # Errors
/// Returns an error if the group cannot be killed.
/// Returns an error if `child` outlives the stop grace.
pub fn stop(child: &mut Child, what: &str) -> Result<ExitStatus> {
    platform::kill_owned(child).with_context(|| format!("stopping {what}"))?;
    reap(child, consts::GRACE, what)?.with_context(|| {
        format!(
            "{what} outlived the {}s stop grace",
            consts::GRACE.as_secs()
        )
    })
}

/// Checks whether `cancel` has a pending signal.
///
/// # Errors
/// Returns an error if `cancel` recorded a signal.
pub fn check(cancel: Option<&Cancel>) -> Result<()> {
    if let Some(signal) = cancel.and_then(Cancel::signal) {
        bail!("run cancelled by signal {signal}");
    }
    Ok(())
}

/// A deadline is required for control commands, while builds end on cancellation.
///
/// # Errors
/// Returns an error if the command is cancelled or exceeds `timeout`.
/// Returns an error if the command cannot be waited on or stopped.
pub fn supervise(
    child: &mut Child,
    cancel: Option<&Cancel>,
    timeout: Option<Duration>,
) -> Result<ExitStatus> {
    supervise_observed(child, cancel, timeout, || Ok(()))
}

/// Supervises `child` and runs `observe` while it lives.
///
/// # Errors
/// Returns an error if `observe` fails, the command is cancelled, or it exceeds
/// `timeout`.
/// Returns an error if the command cannot be waited on or stopped.
pub fn supervise_observed<O>(
    child: &mut Child,
    cancel: Option<&Cancel>,
    timeout: Option<Duration>,
    observe: O,
) -> Result<ExitStatus>
where
    O: FnMut() -> Result<()>,
{
    let outcome = supervise_controlled(child, cancel, timeout, observe, |child| {
        stop(child, "cancelled or timed-out command")
    })?;
    ensure!(!outcome.timed_out, "owned command exceeded its deadline");
    Ok(outcome.status)
}

/// The exit status and elapsed time of a supervised command.
#[derive(Debug)]
pub struct ProcessOutcome {
    pub duration: Duration,
    pub status: ExitStatus,
    pub timed_out: bool,
}

pub(crate) fn wait_foreground(child: &mut Child, timeout: Duration) -> Result<ProcessOutcome> {
    let started = Instant::now();
    let status = reap(child, timeout, "foreground command")?;
    let timed_out = status.is_none();
    let status = match status {
        Some(status) => status,
        None => {
            child.kill().context("stop timed-out foreground command")?;
            child.wait().context("reap timed-out foreground command")?
        }
    };
    Ok(ProcessOutcome {
        status,
        duration: started.elapsed(),
        timed_out,
    })
}

pub(super) fn supervise_controlled(
    child: &mut Child,
    cancel: Option<&Cancel>,
    timeout: Option<Duration>,
    mut observe: impl FnMut() -> Result<()>,
    mut cleanup: impl FnMut(&mut Child) -> Result<ExitStatus>,
) -> Result<ProcessOutcome> {
    let started = Instant::now();
    loop {
        let proceeding = check(cancel).and_then(|()| observe());
        if let Err(error) = proceeding {
            let stopped = cleanup(child);
            return Err(match stopped {
                Ok(_) => error,
                Err(stop_error) => error.context(stop_error),
            });
        }
        match exit_probe::has_exited(child).context("waiting on owned command") {
            Ok(true) => {
                let cleanup = platform::kill_owned(child);
                let status = child.wait().context("reaping owned command")?;
                cleanup?;
                return Ok(ProcessOutcome {
                    status,
                    duration: started.elapsed(),
                    timed_out: false,
                });
            }
            Ok(false) => {}
            Err(error) => {
                return Err(match cleanup(child) {
                    Ok(_) => error,
                    Err(cleanup) => error.context(cleanup),
                });
            }
        }
        if timeout.is_some_and(|limit| started.elapsed() >= limit) {
            return Ok(ProcessOutcome {
                status: cleanup(child)?,
                duration: started.elapsed(),
                timed_out: true,
            });
        }
        thread::sleep(consts::CHILD_POLL);
    }
}

/// Limit stdout while the owned command runs; diagnostic stderr is discarded.
///
/// # Errors
/// Returns an error if the command cannot start, exceeds `timeout`, or writes
/// more than `limit` bytes.
/// Returns an error if stdout cannot be read.
pub fn bounded_output(command: &mut Command, timeout: Duration, limit: usize) -> Result<Output> {
    let bound = u64::try_from(limit)?
        .checked_add(1)
        .context("output bound overflows")?;
    command.stdout(Stdio::piped()).stderr(Stdio::null());
    let mut child = spawn(command)?;
    let stdout = child.stdout.take().context("captured stdout")?;
    let (send, receive) = mpsc::channel();
    thread::spawn(move || {
        let mut bytes = Vec::new();
        let result = stdout.take(bound).read_to_end(&mut bytes).map(|_| bytes);
        let _ = send.send(result);
    });
    let mut captured = None;
    let status = supervise_observed(&mut child, None, Some(timeout), || {
        if captured.is_none() {
            match receive.try_recv() {
                Ok(result) => captured = Some(result?),
                Err(mpsc::TryRecvError::Empty) => {}
                Err(mpsc::TryRecvError::Disconnected) => {
                    bail!("command output reader disconnected")
                }
            }
        }
        ensure!(
            captured.as_ref().is_none_or(|bytes| bytes.len() <= limit),
            "command output exceeded its limit"
        );
        Ok(())
    })?;
    let stdout = match captured {
        Some(bytes) => bytes,
        None => receive
            .recv_timeout(consts::GRACE)
            .context("draining bounded stdout")??,
    };
    ensure!(stdout.len() <= limit, "command output exceeded its limit");
    Ok(Output {
        status,
        stdout,
        stderr: Vec::new(),
    })
}

/// Starts `command` and waits until it exits or `cancel` fires.
///
/// # Errors
/// Returns an error if the command cannot start or is cancelled.
/// Returns an error if the command cannot be waited on or stopped.
pub fn run(command: &mut Command, cancel: Option<&Cancel>) -> Result<ExitStatus> {
    check(cancel)?;
    supervise(&mut spawn(command)?, cancel, None)
}

/// Drain both pipes while the command runs, so a full pipe cannot prevent exit.
///
/// # Errors
/// Returns an error if the command cannot start, is cancelled, or exceeds
/// `timeout`.
/// Returns an error if stdout or stderr cannot be drained.
pub fn output<T>(command: &mut Command, cancel: Option<&Cancel>, timeout: T) -> Result<Output>
where
    T: Into<Option<Duration>>,
{
    check(cancel)?;
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = spawn(command)?;
    let stdout = child.stdout.take().context("captured stdout")?;
    let stderr = child.stderr.take().context("captured stderr")?;
    let read = |mut stream: Box<dyn std::io::Read + Send>| {
        let (sender, receiver) = mpsc::channel();
        thread::spawn(move || {
            let mut bytes = Vec::new();
            let result = stream.read_to_end(&mut bytes).map(|_| bytes);
            let _ = sender.send(result);
        });
        receiver
    };
    let stdout = read(Box::new(stdout));
    let stderr = read(Box::new(stderr));
    let status = supervise(&mut child, cancel, timeout.into())?;
    let stdout = stdout
        .recv_timeout(consts::GRACE)
        .context("draining command stdout")??;
    let stderr = stderr
        .recv_timeout(consts::GRACE)
        .context("draining command stderr")??;
    Ok(Output {
        status,
        stdout,
        stderr,
    })
}

fn reap(child: &mut Child, grace: Duration, what: &str) -> Result<Option<ExitStatus>> {
    let started = Instant::now();
    loop {
        if let Some(status) = child
            .try_wait()
            .with_context(|| format!("waiting on {what}"))?
        {
            return Ok(Some(status));
        }
        if started.elapsed() >= grace {
            return Ok(None);
        }
        thread::sleep(consts::CHILD_POLL);
    }
}

/// Record registered termination signals until the run has released its resources.
/// Dropping registrations does not restore default signal dispositions.
pub struct Cancel {
    pending: Arc<AtomicUsize>,
    registrations: Vec<SigId>,
}

impl Cancel {
    /// Installs handlers for interrupt and terminate signals.
    ///
    /// # Errors
    /// Returns an error if a signal handler cannot be installed.
    pub fn install() -> Result<Self> {
        Self::install_signals(&[SIGINT, SIGTERM])
    }

    /// Installs handlers for `signals`.
    ///
    /// # Errors
    /// Returns an error if a signal number is out of range.
    /// Returns an error if a handler cannot be installed.
    pub fn install_signals(signals: &[c_int]) -> Result<Self> {
        let mut cancel = Self {
            pending: Arc::new(AtomicUsize::new(0)),
            registrations: Vec::with_capacity(signals.len()),
        };
        for &signal in signals {
            cancel.register(signal)?;
        }
        Ok(cancel)
    }

    #[must_use]
    pub fn signal(&self) -> Option<usize> {
        let signal = self.pending.load(Ordering::SeqCst);
        (signal != 0).then_some(signal)
    }

    fn register(&mut self, signal: c_int) -> Result<()> {
        let value = usize::try_from(signal).context("signal number out of range")?;
        let registration = flag::register_usize(signal, Arc::clone(&self.pending), value)
            .with_context(|| format!("installing the handler for signal {signal}"))?;
        self.registrations.push(registration);
        Ok(())
    }
}

impl Drop for Cancel {
    fn drop(&mut self) {
        for registration in self.registrations.drain(..) {
            low_level::unregister(registration);
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::process::tests::signals;

    #[test]
    fn wait_preserves_a_clean_exit_after_the_deadline() {
        let mut child = spawn(Command::new("sh").args(["-c", "exit 0"])).unwrap();
        let started = Instant::now();
        while !exit_probe::has_exited(&mut child).unwrap() {
            if started.elapsed() >= Duration::from_secs(5) {
                stop(&mut child, "exit regression test").unwrap();
                panic!("command did not exit");
            }
            thread::sleep(consts::CHILD_POLL);
        }

        let outcome = wait_foreground(&mut child, Duration::ZERO).unwrap();

        assert!(outcome.status.success());
        assert!(!outcome.timed_out);
    }

    #[test]
    fn partial_registration_failure_rolls_back_and_drop_unregisters_signals() {
        let _signals = signals();
        let mut cancel = Cancel::install_signals(&[SIGINT]).unwrap();
        assert_eq!(cancel.signal(), None);
        let registered = cancel.registrations.clone();
        assert_eq!(registered.len(), 1);
        assert!(cancel.register(-1).is_err());
        assert_eq!(cancel.registrations.len(), 1);
        drop(cancel);
        for id in registered {
            assert!(
                !low_level::unregister(id),
                "dropping Cancel must unregister every earlier signal handler"
            );
        }

        assert!(Cancel::install_signals(&[SIGTERM, -1]).is_err());
    }
}
