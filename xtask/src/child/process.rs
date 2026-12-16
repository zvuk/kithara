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

use crate::consts;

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
    pub(crate) fn isolate(command: &mut Command) {
        command.process_group(0);
    }

    pub(super) fn kill_owned(child: &mut Child) -> Result<()> {
        let pid = i32::try_from(child.id()).context("child process group id")?;
        match killpg(Pid::from_raw(pid), Signal::SIGKILL) {
            Ok(()) | Err(Errno::ESRCH) => Ok(()),
            #[cfg(target_os = "macos")]
            Err(Errno::EPERM) if super::super::macos::group_has_exited(pid)? => Ok(()),
            Err(error) => Err(error).context("stopping owned process group"),
        }
    }

    /// Asks the owned group to stop, and kills it if its leader is still running
    /// once `grace` is up.
    pub(crate) fn terminate(child: &mut Child, grace: Duration) -> Result<ExitStatus> {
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

    use crate::consts;

    pub(crate) fn isolate(_command: &mut Command) {}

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
    pub(crate) fn terminate(child: &mut Child, _grace: Duration) -> Result<ExitStatus> {
        super::stop(child, "terminated command")
    }
}

pub(crate) use platform::{isolate, terminate};

#[cfg(target_os = "macos")]
mod exit_probe {
    use std::process::Child;

    use anyhow::Result;

    pub(super) fn has_exited(child: &mut Child) -> Result<bool> {
        super::super::macos::has_exited(child)
    }
}

#[cfg(not(target_os = "macos"))]
mod exit_probe {
    use std::process::Child;

    use anyhow::Result;

    pub(super) fn has_exited(child: &mut Child) -> Result<bool> {
        Ok(child.try_wait()?.is_some())
    }
}

pub(crate) fn spawn(command: &mut Command) -> Result<Child> {
    isolate(command);
    command.spawn().context("spawning owned command")
}

pub(crate) fn stop(child: &mut Child, what: &str) -> Result<ExitStatus> {
    platform::kill_owned(child).with_context(|| format!("stopping {what}"))?;
    reap(child, consts::GRACE, what)?.with_context(|| {
        format!(
            "{what} outlived the {}s stop grace",
            consts::GRACE.as_secs()
        )
    })
}

pub(crate) fn check(cancel: Option<&Cancel>) -> Result<()> {
    if let Some(signal) = cancel.and_then(Cancel::signal) {
        bail!("run cancelled by signal {signal}");
    }
    Ok(())
}

/// A deadline is required for control commands, while builds end on cancellation.
pub(crate) fn supervise(
    child: &mut Child,
    cancel: Option<&Cancel>,
    timeout: Option<Duration>,
) -> Result<ExitStatus> {
    supervise_observed(child, cancel, timeout, || Ok(()))
}

pub(crate) fn supervise_observed(
    child: &mut Child,
    cancel: Option<&Cancel>,
    timeout: Option<Duration>,
    mut observe: impl FnMut() -> Result<()>,
) -> Result<ExitStatus> {
    let started = Instant::now();
    loop {
        let proceeding = check(cancel)
            .and_then(|()| {
                if timeout.is_some_and(|limit| started.elapsed() >= limit) {
                    bail!("owned command exceeded its deadline");
                }
                Ok(())
            })
            .and_then(|()| observe());
        if let Err(error) = proceeding {
            let stopped = stop(child, "cancelled or timed-out command");
            return Err(match stopped {
                Ok(_) => error,
                Err(stop_error) => error.context(stop_error),
            });
        }
        match exit_probe::has_exited(child).context("waiting on owned command") {
            Ok(true) => {
                platform::kill_owned(child)?;
                return child.wait().context("reaping owned command");
            }
            Ok(false) => thread::sleep(consts::CHILD_POLL),
            Err(error) => {
                return Err(match stop(child, "failed command wait") {
                    Ok(_) => error,
                    Err(cleanup) => error.context(cleanup),
                });
            }
        }
    }
}

/// Limit stdout while the owned command runs; diagnostic stderr is discarded.
pub(crate) fn bounded_output(
    command: &mut Command,
    timeout: Duration,
    limit: usize,
) -> Result<Output> {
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

pub(crate) fn run(command: &mut Command, cancel: Option<&Cancel>) -> Result<ExitStatus> {
    check(cancel)?;
    supervise(&mut spawn(command)?, cancel, None)
}

/// Drain both pipes while the command runs, so a full pipe cannot prevent exit.
pub(crate) fn output(
    command: &mut Command,
    cancel: Option<&Cancel>,
    timeout: impl Into<Option<Duration>>,
) -> Result<Output> {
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
    let deadline = Instant::now() + grace;
    loop {
        if let Some(status) = child
            .try_wait()
            .with_context(|| format!("waiting on {what}"))?
        {
            return Ok(Some(status));
        }
        if Instant::now() >= deadline {
            return Ok(None);
        }
        thread::sleep(consts::CHILD_POLL);
    }
}

/// Record registered termination signals until the run has released its resources.
/// Dropping registrations does not restore default signal dispositions.
pub(crate) struct Cancel {
    pending: Arc<AtomicUsize>,
    registrations: Vec<SigId>,
}

impl Cancel {
    pub(crate) fn install() -> Result<Self> {
        Self::install_signals(&[SIGINT, SIGTERM])
    }

    pub(crate) fn install_signals(signals: &[c_int]) -> Result<Self> {
        let mut cancel = Self {
            pending: Arc::new(AtomicUsize::new(0)),
            registrations: Vec::with_capacity(signals.len()),
        };
        for &signal in signals {
            cancel.register(signal)?;
        }
        Ok(cancel)
    }

    pub(crate) fn signal(&self) -> Option<usize> {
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
    use crate::testing::signals;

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
