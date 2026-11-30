use std::{
    fs::{File, OpenOptions},
    io::{self, BufWriter, Write as _},
    mem::MaybeUninit,
    os::unix::process::ExitStatusExt as _,
    path::Path,
    process::{Child, ExitStatus},
    sync::mpsc::{self, Receiver, RecvTimeoutError, TryRecvError},
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, anyhow};
use nix::libc::{self, RUSAGE_INFO_V4, rusage_info_v4};
use serde_json::{Value, json};

use super::{command::wait_for_child, host};

pub(super) struct Sampler {
    output: BufWriter<File>,
    interval: Duration,
    samples: u64,
    host_directory: std::path::PathBuf,
    host_samples: usize,
}

impl Sampler {
    pub(super) fn create(path: &Path, interval: Duration) -> Result<Self> {
        let output = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
            .with_context(|| format!("create OS observations {}", path.display()))?;
        let host_directory = path.with_extension("host");
        std::fs::create_dir(&host_directory).context("create raw host observation directory")?;
        Ok(Self {
            output: BufWriter::new(output),
            interval,
            samples: 0,
            host_directory: host_directory.canonicalize()?,
            host_samples: 0,
        })
    }

    fn record(&mut self, value: &Value) -> Result<()> {
        serde_json::to_writer(&mut self.output, value).context("serialize OS observation")?;
        self.output.write_all(b"\n").context("write OS observation")
    }

    pub(super) fn wait(
        &mut self,
        child: &mut Child,
        started: Instant,
    ) -> Result<(ExitStatus, Duration, libc::rusage)> {
        self.record(&json!({
            "kind": "start",
            "schema_version": 1,
            "child_pid": child.id(),
            "observer_pid": std::process::id(),
            "criterion_home": std::env::var_os("CRITERION_HOME").map(std::path::PathBuf::from),
            "elapsed_ns": started.elapsed().as_nanos(),
            "sample_interval_ns": self.interval.as_nanos(),
            "clock": "observer_monotonic_since_before_spawn",
            "exit_poll_interval_ns": 1_000_000,
            "scope": "child process; excludes observer and external fixture server",
            "memory": "sampled OS RSS and physical footprint; not logical Rust live/peak",
        }))?;
        self.output.flush().context("publish owned child PID")?;
        let pid = child.id();
        let (stop, stopped) = mpsc::channel();
        let (failed, failures) = mpsc::channel();
        thread::scope(|scope| {
            let observer = scope.spawn(move || {
                let result = self.sample_until(pid, started, &stopped);
                if result.is_err() {
                    let _ = failed.send(());
                }
                result
            });
            let status = loop {
                if let Some(status) = wait_for_child(child, libc::WNOHANG)? {
                    break Ok(status);
                }
                if failures.recv_timeout(Duration::from_millis(1)) != Err(RecvTimeoutError::Timeout)
                {
                    child
                        .kill()
                        .context("stop owned child after OS observer failure")?;
                    wait_for_child(child, 0)?.context("reap stopped observed child")?;
                    break Err(anyhow!("OS observer failed; measured child stopped"));
                }
            };
            let elapsed = started.elapsed();
            drop(stop);
            let observations = observer
                .join()
                .map_err(|_| anyhow!("OS observer panicked"))?;
            observations.context("collect OS observations for the measured child")?;
            let (status, usage) = status?;
            Ok((status, elapsed, usage))
        })
    }

    fn sample_until(&mut self, pid: u32, started: Instant, stopped: &Receiver<()>) -> Result<()> {
        let mut host_at = Instant::now();
        self.host_sample(Some(pid), started)?;
        loop {
            if stopped.try_recv() == Err(TryRecvError::Disconnected) {
                return Ok(());
            }
            let sampled_at = started.elapsed();
            match usage(pid) {
                Ok(mut sample) => {
                    sample["kind"] = json!("sample");
                    sample["elapsed_ns"] = json!(sampled_at.as_nanos());
                    self.record(&sample)?;
                    self.samples += 1;
                }
                Err(error) => {
                    if error.raw_os_error() == Some(libc::ESRCH)
                        && stopped.recv_timeout(self.interval)
                            == Err(RecvTimeoutError::Disconnected)
                    {
                        return Ok(());
                    }
                    self.record(&json!({"kind": "error", "error": format!("{error:#}")}))?;
                    self.output.flush().context("retain OS observation error")?;
                    return Err(error.into());
                }
            }
            if stopped.recv_timeout(self.interval) == Err(RecvTimeoutError::Disconnected) {
                return Ok(());
            }
            if host_at.elapsed() >= Duration::from_secs(1) {
                self.host_sample(Some(pid), started)?;
                host_at = Instant::now();
            }
        }
    }

    fn host_sample(&mut self, child_pid: Option<u32>, started: Instant) -> Result<()> {
        let sampled_at = started.elapsed();
        let mut record = host::observe(&self.host_directory, self.host_samples, child_pid)?;
        record["kind"] = json!("host");
        record["observation_started_ns"] = json!(sampled_at.as_nanos());
        record["elapsed_ns"] = json!(started.elapsed().as_nanos());
        self.record(&record)?;
        self.host_samples += 1;
        Ok(())
    }

    pub(super) fn finish(
        &mut self,
        status: ExitStatus,
        started: Instant,
        elapsed: Duration,
        user: Duration,
        system: Duration,
    ) -> Result<()> {
        self.host_sample(None, started)?;
        self.record(&json!({
            "kind": "exit",
            "elapsed_ns": started.elapsed().as_nanos(),
            "child_wall_ns": elapsed.as_nanos(),
            "user_ns": user.as_nanos(),
            "system_ns": system.as_nanos(),
            "exit_code": status.code(),
            "signal": status.signal(),
            "samples": self.samples,
        }))?;
        self.output.flush().context("retain OS observations")
    }
}

fn usage(pid: u32) -> io::Result<Value> {
    let pid =
        i32::try_from(pid).map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;
    let mut usage = MaybeUninit::<rusage_info_v4>::uninit();
    // SAFETY: V4 writes precisely rusage_info_v4 into the aligned output buffer.
    let result = unsafe { libc::proc_pid_rusage(pid, RUSAGE_INFO_V4, usage.as_mut_ptr().cast()) };
    if result != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: successful proc_pid_rusage initialized the complete V4 record.
    let usage = unsafe { usage.assume_init() };
    Ok(json!({
        "user_ns": usage.ri_user_time,
        "system_ns": usage.ri_system_time,
        "rss_bytes": usage.ri_resident_size,
        "physical_footprint_bytes": usage.ri_phys_footprint,
        "lifetime_peak_physical_footprint_bytes": usage.ri_lifetime_max_phys_footprint,
        "process_start_abstime": usage.ri_proc_start_abstime,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn os_observation_distinguishes_rss_and_physical_footprint() {
        let sample = usage(std::process::id()).unwrap();
        assert!(sample["rss_bytes"].as_u64().unwrap() > 0);
        assert!(sample["physical_footprint_bytes"].as_u64().unwrap() > 0);
        assert!(
            sample["lifetime_peak_physical_footprint_bytes"]
                .as_u64()
                .unwrap()
                >= sample["physical_footprint_bytes"].as_u64().unwrap()
        );
    }

    #[test]
    fn an_existing_observation_cannot_be_overwritten() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("samples.jsonl");
        std::fs::write(&path, b"original evidence").unwrap();
        assert!(Sampler::create(&path, Duration::from_millis(1)).is_err());
        assert_eq!(std::fs::read(path).unwrap(), b"original evidence");
    }

    #[test]
    fn an_observer_failure_stops_and_reaps_its_live_child() {
        let directory = tempfile::tempdir().unwrap();
        let mut sampler = Sampler::create(
            &directory.path().join("samples.jsonl"),
            Duration::from_millis(1),
        )
        .unwrap();
        std::fs::remove_dir(&sampler.host_directory).unwrap();
        let mut child = std::process::Command::new("/bin/sleep")
            .arg("5")
            .spawn()
            .unwrap();
        let started = Instant::now();
        assert!(sampler.wait(&mut child, started).is_err());
        assert!(
            started.elapsed() < Duration::from_secs(4),
            "observer failure waited for natural child exit"
        );
        assert!(
            matches!(child.try_wait(), Err(error) if error.raw_os_error() == Some(libc::ECHILD))
        );
    }
}
