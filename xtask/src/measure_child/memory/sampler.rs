use std::{
    ffi::OsString,
    fs::{self, File, OpenOptions},
    io::{self, BufWriter, Write as _},
    mem::MaybeUninit,
    os::unix::process::ExitStatusExt as _,
    panic::{AssertUnwindSafe, catch_unwind},
    path::{Path, PathBuf},
    process::{Child, ExitStatus},
    sync::mpsc::{self, Receiver, RecvTimeoutError, TryRecvError},
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, anyhow};
use nix::{
    libc::{self, RUSAGE_INFO_V4, rusage_info_v4},
    sys::signal::{Signal, kill},
    unistd::Pid,
};
use serde_json::{Value, json};

use super::{
    super::{
        command::{os_value, wait_for_child, wait_until_exit},
        host,
    },
    descendants,
};

pub(in crate::measure_child) struct Sampler {
    output: BufWriter<File>,
    output_path: PathBuf,
    interval: Duration,
    samples: u64,
    descendant_samples: u64,
    host_directory: PathBuf,
    host_samples: usize,
    host_created: bool,
    published: bool,
    start: Value,
}

impl Sampler {
    pub(in crate::measure_child) fn create(
        path: &Path,
        interval: Duration,
        command: &[OsString],
    ) -> Result<Self> {
        let command: Vec<_> = command.iter().map(|value| os_value(value)).collect();
        let start = json!({
            "kind": "start", "schema_version": 2,
            "observer_pid": std::process::id(), "command": command,
            "sample_interval_ns": interval.as_nanos(),
            "clock": "observer_monotonic_since_before_spawn",
            "scope": "direct child process; excludes observer and external fixture server",
            "memory": "OS RSS and footprint observations; final lifetime footprint before reap; not logical Rust heap",
            "memory_scope": "direct child and separately identified owned descendants",
            "max_descendants": descendants::consts::MAX_DESCENDANTS,
        });
        let output = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
            .with_context(|| format!("create OS observations {}", path.display()))?;
        let mut directory = path.as_os_str().to_os_string();
        directory.push(".host");
        let mut sampler = Self {
            output: BufWriter::new(output),
            output_path: path.to_owned(),
            interval,
            samples: 0,
            descendant_samples: 0,
            host_directory: PathBuf::from(directory),
            host_samples: 0,
            host_created: false,
            published: false,
            start,
        };
        fs::create_dir(&sampler.host_directory).context("create raw host observation directory")?;
        sampler.host_created = true;
        sampler.host_directory = sampler.host_directory.canonicalize()?;
        Ok(sampler)
    }

    pub(in crate::measure_child) fn finish(
        &mut self,
        status: ExitStatus,
        started: Instant,
        elapsed: Duration,
        user: Duration,
        system: Duration,
        observation_error: Option<&anyhow::Error>,
    ) -> Result<()> {
        let host = self.host_sample(None, started);
        let observation_error = observation_error.or_else(|| host.as_ref().err());
        self.record(&json!({
            "kind": "exit", "elapsed_ns": started.elapsed().as_nanos(),
            "child_wall_ns": elapsed.as_nanos(),
            "wait4_user_ns": user.as_nanos(), "wait4_system_ns": system.as_nanos(),
            "wait4_cpu_scope": "direct child and descendants reaped by it",
            "exit_code": status.code(), "signal": status.signal(),
            "samples": self.samples, "host_samples": self.host_samples,
            "descendant_samples": self.descendant_samples,
            "observations_complete": observation_error.is_none(),
            "observation_error": observation_error.map(|error| format!("{error:#}")),
        }))?;
        self.output.flush().context("retain OS observations")?;
        host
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

    fn record(&mut self, value: &Value) -> Result<()> {
        serde_json::to_writer(&mut self.output, value).context("serialize OS observation")?;
        self.output.write_all(b"\n").context("write OS observation")
    }

    fn sample_until(&mut self, pid: u32, started: Instant, stopped: &Receiver<()>) -> Result<()> {
        let mut host_at = Instant::now();
        if stopped.try_recv() == Err(TryRecvError::Disconnected) {
            return Ok(());
        }
        self.host_sample(Some(pid), started)?;
        loop {
            if stopped.try_recv() == Err(TryRecvError::Disconnected) {
                return Ok(());
            }
            let mut sample = usage(pid)?;
            sample["kind"] = json!("sample");
            sample["phase"] = json!("periodic");
            sample["elapsed_ns"] = json!(started.elapsed().as_nanos());
            sample["sample_sequence"] = json!(self.samples);
            let root_start = sample["process_start_abstime"]
                .as_u64()
                .context("direct child kernel identity unavailable")?;
            self.record(&sample)?;
            for descendant in descendants::snapshot(pid, root_start, self.samples, started)? {
                if descendant["kind"] == "descendant_sample" {
                    self.descendant_samples += 1;
                }
                self.record(&descendant)?;
            }
            self.samples += 1;
            if stopped.recv_timeout(self.interval) == Err(RecvTimeoutError::Disconnected) {
                return Ok(());
            }
            if host_at.elapsed() >= Duration::from_secs(1) {
                self.host_sample(Some(pid), started)?;
                host_at = Instant::now();
            }
        }
    }

    pub(in crate::measure_child) fn wait(
        &mut self,
        child: &mut Child,
        started: Instant,
    ) -> Result<(ExitStatus, Duration, libc::rusage, Result<()>)> {
        let pid = child.id();
        let native_pid = Pid::from_raw(i32::try_from(pid).context("measured child PID")?);
        let mut start = self.start.take();
        start["child_pid"] = json!(pid);
        start["elapsed_ns"] = json!(started.elapsed().as_nanos());
        self.record(&start)?;
        self.output.flush().context("publish owned child PID")?;
        self.published = true;
        let (stop, stopped) = mpsc::channel();
        let (status, elapsed, cpu, observations, final_usage) = thread::scope(|scope| {
            let sampler = &mut *self;
            let observer = thread::Builder::new()
                .name("native-observer".into())
                .spawn_scoped(scope, move || {
                    let result = catch_unwind(AssertUnwindSafe(|| {
                        sampler.sample_until(pid, started, &stopped)
                    }))
                    .map_err(|_| anyhow!("OS observer panicked"))
                    .and_then(std::convert::identity);
                    if result.is_err() {
                        // The main thread keeps this PID unreaped until this worker joins.
                        let _ = kill(native_pid, Signal::SIGKILL);
                    }
                    result
                })
                .context("start OS observer")?;
            let exited = wait_until_exit(child);
            let elapsed = started.elapsed();
            drop(stop);
            let observations = observer
                .join()
                .map_err(|_| anyhow!("OS observer panicked"))?;
            exited?;
            let sampled_at = started.elapsed();
            let final_usage = usage(pid).map(|mut sample| {
                sample["elapsed_ns"] = json!(sampled_at.as_nanos());
                sample
            });
            let (status, cpu) = wait_for_child(child)?;
            Ok::<_, anyhow::Error>((status, elapsed, cpu, observations, final_usage))
        })?;
        let retained = final_usage
            .map_err(anyhow::Error::from)
            .and_then(|mut sample| {
                sample["kind"] = json!("sample");
                sample["phase"] = json!("final_after_exit_before_reap");
                sample["sample_sequence"] = json!(self.samples);
                self.record(&sample)?;
                self.samples += 1;
                Ok(())
            });
        Ok((status, elapsed, cpu, observations.and(retained)))
    }
}

impl Drop for Sampler {
    fn drop(&mut self) {
        if self.published {
            return;
        }
        if let Err(error) = fs::remove_file(&self.output_path)
            && error.kind() != io::ErrorKind::NotFound
        {
            tracing::warn!(%error, "remove unpublished OS observation file");
        }
        if self.host_created
            && let Err(error) = fs::remove_dir_all(&self.host_directory)
        {
            tracing::warn!(%error, "remove unpublished host observation directory");
        }
    }
}

pub(super) fn usage(pid: u32) -> io::Result<Value> {
    let pid =
        i32::try_from(pid).map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;
    let mut usage = MaybeUninit::<rusage_info_v4>::zeroed();
    // SAFETY: V4 writes the aligned V4 record; the caller retains this PID until all reads finish.
    let result = unsafe { libc::proc_pid_rusage(pid, RUSAGE_INFO_V4, usage.as_mut_ptr().cast()) };
    if result != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the initialized buffer contains the V4 record from successful proc_pid_rusage.
    let usage = unsafe { usage.assume_init() };
    Ok(json!({
        "process_user_ns": usage.ri_user_time, "process_system_ns": usage.ri_system_time,
        "cpu_scope": "sampled process only",
        "rss_bytes": usage.ri_resident_size,
        "physical_footprint_bytes": usage.ri_phys_footprint,
        "lifetime_peak_physical_footprint_bytes": usage.ri_lifetime_max_phys_footprint,
        "process_start_abstime": usage.ri_proc_start_abstime,
    }))
}

#[cfg(test)]
mod tests {
    use kithara_test_utils::kithara;

    use super::*;

    #[kithara::test(platform = apple)]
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
        assert_eq!(sample["cpu_scope"], "sampled process only");
    }

    #[kithara::test(platform = apple)]
    fn an_existing_observation_cannot_be_overwritten() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("samples.jsonl");
        fs::write(&path, b"original evidence").unwrap();
        assert!(Sampler::create(&path, Duration::from_millis(1), &[]).is_err());
        assert_eq!(fs::read(path).unwrap(), b"original evidence");
    }

    #[kithara::test(platform = apple)]
    fn initialization_cleans_its_own_file_and_preserves_a_preexisting_directory() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("run.host");
        let host = directory.path().join("run.host.host");
        fs::create_dir(&host).unwrap();
        fs::write(host.join("original"), b"evidence").unwrap();
        assert!(Sampler::create(&path, Duration::from_millis(1), &[]).is_err());
        assert!(!path.exists());
        assert_eq!(fs::read(host.join("original")).unwrap(), b"evidence");
    }

    #[kithara::test(platform = apple)]
    fn host_suffix_is_appended_to_the_complete_filename() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("run.host");
        let sampler = Sampler::create(&path, Duration::from_millis(1), &[]).unwrap();
        assert_eq!(
            sampler.host_directory,
            directory
                .path()
                .join("run.host.host")
                .canonicalize()
                .unwrap()
        );
        assert!(path.is_file());
        drop(sampler);
        assert!(!path.exists());
        assert!(!directory.path().join("run.host.host").exists());
        assert!(Sampler::create(&path, Duration::from_millis(1), &[]).is_ok());
    }

    #[kithara::test(platform = apple, native, flash(false), timeout(Duration::from_secs(20)))]
    #[kithara::hang_watchdog(timeout = Duration::from_secs(20))]
    #[case::success(0)]
    #[case::nonzero(7)]
    fn a_final_write_failure_does_not_replace_the_child_outcome(#[case] code: i32) {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("output.jsonl");
        let script = format!("exit {code}");
        let arguments = ["/bin/sh", "-c", &script].map(OsString::from);
        let mut sampler = Sampler::create(&path, Duration::from_millis(1), &arguments).unwrap();
        let started = Instant::now();
        let mut child = std::process::Command::new("/bin/sh")
            .args(["-c", &script])
            .spawn()
            .unwrap();
        let (status, elapsed, _, _) = sampler.wait(&mut child, started).unwrap();
        sampler.output = BufWriter::new(File::open(&path).unwrap());
        let mut write_failed = false;
        let result = super::super::super::command::finish_child(
            status,
            &json!({"child_pid":child.id()}),
            || {
                let written = sampler.finish(
                    status,
                    started,
                    elapsed,
                    Duration::ZERO,
                    Duration::ZERO,
                    None,
                );
                write_failed = written.is_err();
                written
            },
        );
        assert!(
            write_failed,
            "the final record must really fail on the read-only descriptor"
        );
        if code == 0 {
            result.unwrap();
        } else {
            let error = result.unwrap_err();
            assert_eq!(
                error
                    .downcast_ref::<kithara_devtools::verdict::ChildFailure>()
                    .unwrap()
                    .exit_code(),
                code
            );
        }
    }
}
