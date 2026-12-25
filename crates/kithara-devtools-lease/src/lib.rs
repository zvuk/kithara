use std::{
    fs::{self, File, OpenOptions},
    io,
    io::{Error, ErrorKind},
    path::{self, Path, PathBuf},
    process::{Child, Command, ExitStatus},
    sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, SyncSender},
    thread::{Builder, JoinHandle},
    time::{Duration, Instant, SystemTime},
};

use fs4::TryLockError;
use same_file::Handle;
use tracing_minimal::warn;

pub mod consts;
pub mod lock;

use crate::lock::FileLock;

/// Lease filename protecting a build directory during compilation and execution.
pub const FILE: &str = ".devtools-job-lease";

/// Heartbeat file refreshed while a build lease is held.
pub const HEARTBEAT: &str = ".devtools-job-heartbeat";

/// Shared lock claim on a build directory.
#[derive(Debug)]
pub struct Lease {
    directory: PathBuf,
    file: String,
    heartbeat_file: String,
    heartbeat: Option<Heartbeat>,
    lock: Option<FileLock>,
    probe: File,
}

/// A reclaim's hold on a build directory: no lease can be taken while it lives.
#[derive(Debug)]
pub struct Eviction {
    _lock: FileLock,
}

#[derive(Debug)]
struct Heartbeat {
    failures: Receiver<Error>,
    stop: Sender<()>,
    beating: JoinHandle<()>,
}

/// Claim a shared lease on `directory` until the guard drops.
/// # Errors
/// Returns I/O errors or wait timeout.
pub fn hold(directory: &Path) -> io::Result<Lease> {
    Protocol::default().hold(directory)
}

/// Names the lease and heartbeat files for one protocol.
#[derive(Clone, Copy, Debug)]
pub struct Protocol<'a> {
    prefix: &'a str,
}

impl Default for Protocol<'_> {
    fn default() -> Self {
        Self::new(".devtools-job")
    }
}

impl<'a> Protocol<'a> {
    /// Append `-lease` and `-heartbeat` to `prefix`.
    #[must_use]
    pub const fn new(prefix: &'a str) -> Self {
        Self { prefix }
    }

    /// Hold a shared lease until the guard drops.
    ///
    /// # Errors
    /// Returns an error if the prefix, directory, or lock is invalid.
    pub fn hold(self, directory: &Path) -> io::Result<Lease> {
        self.hold_within(directory, consts::LEASE_WAIT)
    }

    /// Run a command while its directory lease remains healthy.
    ///
    /// # Errors
    /// Returns lease, launch, wait, or heartbeat errors after stopping the child.
    pub fn run(self, directory: &Path, command: &mut Command) -> io::Result<ExitStatus> {
        let lease = self.hold(directory)?;
        let mut child = command.spawn()?;
        lease.wait(&mut child)
    }

    /// Take an exclusive eviction lock if no holder is active.
    ///
    /// # Errors
    /// Returns file or lock errors.
    pub fn evict(self, directory: &Path) -> io::Result<Option<Eviction>> {
        let file = self.filename("lease")?;
        let path = directory.join(file);
        fence(open(&path)?, &path)
    }

    fn filename(self, suffix: &str) -> io::Result<String> {
        if self.prefix.is_empty() || self.prefix.contains(['/', '\\']) {
            return Err(Error::new(ErrorKind::InvalidInput, "invalid lease prefix"));
        }
        Ok(format!("{}-{suffix}", self.prefix))
    }

    fn hold_within(self, directory: &Path, bound: Duration) -> io::Result<Lease> {
        let deadline = Instant::now() + bound;
        loop {
            fs::create_dir_all(directory)?;
            let path = path::absolute(directory)?.join(self.filename("lease")?);
            if let Some(lease) =
                take_named(open(&path)?, &path, deadline, self.filename("heartbeat")?)?
            {
                return Ok(lease);
            }
        }
    }
}

fn take_named(
    file: File,
    path: &Path,
    deadline: Instant,
    heartbeat_file: String,
) -> io::Result<Option<Lease>> {
    let probe = file.try_clone()?;
    let subject = format!("the build directory lease {}", path.display());
    let lock = FileLock::shared_until(file, &subject, deadline)?;
    if !still_at(&probe, path)? {
        return Ok(None);
    }
    probe.set_modified(SystemTime::now())?;
    let directory = path
        .parent()
        .ok_or_else(|| Error::other(format!("{} names no directory", path.display())))?
        .to_path_buf();
    Ok(Some(Lease {
        heartbeat: Some(Heartbeat::start(directory.join(&heartbeat_file))?),
        file: path
            .file_name()
            .ok_or_else(|| Error::other("lease has no filename"))?
            .to_string_lossy()
            .into_owned(),
        heartbeat_file,
        directory,
        lock: Some(lock),
        probe,
    }))
}

/// Take an exclusive eviction lock if unheld and unmoved.
/// # Errors
/// Returns unexpected open or lock errors.
pub fn evict(directory: &Path) -> io::Result<Option<Eviction>> {
    Protocol::default().evict(directory)
}

fn fence(file: File, path: &Path) -> io::Result<Option<Eviction>> {
    let probe = file.try_clone()?;
    let lock = match FileLock::try_exclusive(file) {
        Ok(lock) => lock,
        Err(TryLockError::WouldBlock) => return Ok(None),
        Err(TryLockError::Error(error)) => return Err(error),
    };
    Ok(still_at(&probe, path)?.then_some(Eviction { _lock: lock }))
}

fn still_at(file: &File, path: &Path) -> io::Result<bool> {
    let current = match Handle::from_path(path) {
        Ok(current) => current,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };
    Ok(Handle::from_file(file.try_clone()?)? == current)
}

fn open(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(path)
}

impl Heartbeat {
    fn start(path: PathBuf) -> io::Result<Self> {
        beat(&path)?;
        let (stop, stopped) = mpsc::channel::<()>();
        let (failed, failures) = mpsc::sync_channel(1);
        let beating = Builder::new()
            .name("lease-heartbeat".to_owned())
            .spawn(move || {
                while let Err(RecvTimeoutError::Timeout) =
                    stopped.recv_timeout(consts::LEASE_HEARTBEAT)
                {
                    Self::refresh(&path, &failed);
                }
            })?;
        Ok(Self {
            failures,
            stop,
            beating,
        })
    }

    fn refresh(path: &Path, failed: &SyncSender<Error>) {
        if let Err(error) = beat(path) {
            warn!("lease heartbeat {} not refreshed: {error}", path.display());
            let _ = failed.try_send(error);
        }
    }

    fn check(&self) -> io::Result<()> {
        match self.failures.try_recv() {
            Ok(error) => Err(error),
            Err(mpsc::TryRecvError::Empty) => Ok(()),
            Err(mpsc::TryRecvError::Disconnected) => {
                Err(Error::other("lease heartbeat worker stopped"))
            }
        }
    }
}

impl Lease {
    fn wait(&self, child: &mut Child) -> io::Result<ExitStatus> {
        loop {
            let state = child.try_wait().and_then(|status| {
                if status.is_none() {
                    self.heartbeat
                        .as_ref()
                        .ok_or_else(|| Error::other("lease heartbeat is absent"))?
                        .check()?;
                }
                Ok(status)
            });
            match state {
                Ok(Some(status)) => return Ok(status),
                Ok(None) => std::thread::sleep(consts::CHILD_POLL),
                Err(error) => {
                    return match (child.kill(), child.wait()) {
                        (Ok(()), Ok(_)) => Err(error),
                        (stopped, reaped) => Err(Error::new(
                            error.kind(),
                            format!("{error}; stop child: {stopped:?}; reap child: {reaped:?}"),
                        )),
                    };
                }
            }
        }
    }
}

fn beat(path: &Path) -> io::Result<()> {
    open(path)?.set_modified(SystemTime::now())
}

impl Drop for Lease {
    fn drop(&mut self) {
        if let Some(Heartbeat { stop, beating, .. }) = self.heartbeat.take() {
            drop(stop);
            let _ = beating.join();
        }
        drop(self.lock.take());
        let lease = self.directory.join(&self.file);
        let fenced = self.probe.try_clone().and_then(|file| fence(file, &lease));
        if let Ok(Some(_last)) = fenced {
            if let Err(error) = self.probe.set_modified(SystemTime::now()) {
                warn!(path = %lease.display(), %error, "lease completion not recorded");
            }
            let _ = fs::remove_file(self.directory.join(&self.heartbeat_file));
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        fs, io, thread,
        time::{Duration, Instant, UNIX_EPOCH},
    };

    use tempfile::TempDir;

    use super::{FILE, HEARTBEAT, Protocol, evict, fence, hold, open};

    fn hold_within(directory: &std::path::Path, bound: Duration) -> io::Result<super::Lease> {
        Protocol::default().hold_within(directory, bound)
    }

    fn take(
        file: fs::File,
        path: &std::path::Path,
        deadline: Instant,
    ) -> io::Result<Option<super::Lease>> {
        super::take_named(file, path, deadline, HEARTBEAT.to_owned())
    }

    #[test]
    fn a_heartbeat_failure_stops_and_reaps_the_child() {
        use std::{
            io::BufRead as _,
            process::{Command, Stdio},
            sync::mpsc,
        };

        let temp = TempDir::new().unwrap();
        let mut lease = hold(temp.path()).unwrap();
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "tests::lease_child", "--ignored", "--nocapture"])
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let stdout = io::BufReader::new(child.stdout.take().unwrap());
        assert!(
            stdout
                .lines()
                .any(|line| line.unwrap().contains("lease child ready"))
        );
        let path = temp.path().join(HEARTBEAT);
        fs::remove_file(&path).unwrap();
        fs::create_dir(&path).unwrap();
        let (failed, failures) = mpsc::sync_channel(1);
        lease.heartbeat.as_mut().unwrap().failures = failures;
        super::Heartbeat::refresh(&path, &failed);

        assert!(lease.wait(&mut child).is_err());
        assert!(!child.try_wait().unwrap().unwrap().success());
        assert!(evict(temp.path()).unwrap().is_none());
        drop(lease);
        assert!(evict(temp.path()).unwrap().is_some());
    }

    #[test]
    fn wait_keeps_an_exited_child_status_when_the_heartbeat_fails() {
        use std::{process::Command, sync::mpsc};

        let temp = TempDir::new().unwrap();
        let mut lease = hold(temp.path()).unwrap();
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "tests::lease_child_exits",
                "--ignored",
                "--nocapture",
            ])
            .spawn()
            .unwrap();
        assert_eq!(child.wait().unwrap().code(), Some(7));

        let path = temp.path().join(HEARTBEAT);
        fs::remove_file(&path).unwrap();
        fs::create_dir(&path).unwrap();
        let (failed, failures) = mpsc::sync_channel(1);
        lease.heartbeat.as_mut().unwrap().failures = failures;
        super::Heartbeat::refresh(&path, &failed);

        let status = lease
            .wait(&mut child)
            .expect("an exited child keeps its status after a heartbeat failure");
        assert_eq!(status.code(), Some(7));
        drop(lease);
    }

    #[test]
    #[ignore = "subprocess entrypoint"]
    fn lease_child() {
        use std::io::Write as _;
        println!("lease child ready");
        io::stdout().flush().unwrap();
        thread::sleep(Duration::from_secs(30));
    }

    #[test]
    #[ignore = "subprocess entrypoint"]
    fn lease_child_exits() {
        std::process::exit(7);
    }

    #[test]
    fn custom_protocol_holders_share_one_eviction_fence() {
        let temp = TempDir::new().unwrap();
        let protocol = Protocol::new(".build");
        let first = protocol.hold(temp.path()).unwrap();
        let second = protocol.hold(temp.path()).unwrap();
        assert!(temp.path().join(".build-lease").is_file());
        assert!(temp.path().join(".build-heartbeat").is_file());
        assert!(!temp.path().join(FILE).exists());
        assert!(protocol.evict(temp.path()).unwrap().is_none());
        drop(first);
        assert!(temp.path().join(".build-heartbeat").exists());
        drop(second);
        assert!(!temp.path().join(".build-heartbeat").exists());
        assert!(protocol.evict(temp.path()).unwrap().is_some());
    }

    #[test]
    fn a_prefix_cannot_escape_the_directory() {
        let temp = TempDir::new().unwrap();
        for prefix in ["", "../outside", "nested/file", "nested\\file"] {
            let protocol = Protocol::new(prefix);
            assert_eq!(
                protocol.hold(temp.path()).unwrap_err().kind(),
                io::ErrorKind::InvalidInput
            );
            assert_eq!(
                protocol.evict(temp.path()).unwrap_err().kind(),
                io::ErrorKind::InvalidInput
            );
        }
    }

    #[test]
    fn a_lease_names_a_directory_that_did_not_exist_yet() {
        let temp = TempDir::new().unwrap();
        let build = temp.path().join("target-stress");

        let lease = hold(&build).expect("claim a build directory before it is built into");

        assert!(build.join(FILE).is_file());
        drop(lease);
    }

    #[test]
    fn two_holders_of_one_directory_coexist() {
        let temp = TempDir::new().unwrap();

        let first = hold(temp.path()).expect("first holder");
        let second = hold(temp.path()).expect("a spawned harness run must not be refused");

        drop((first, second));
    }

    #[test]
    fn a_held_lease_beats() {
        let temp = TempDir::new().unwrap();

        let lease = hold(temp.path()).unwrap();

        assert!(temp.path().join(HEARTBEAT).is_file());
        drop(lease);
    }

    #[test]
    fn the_last_holder_takes_the_heartbeat_with_it() {
        let temp = TempDir::new().unwrap();
        let first = hold(temp.path()).unwrap();
        let second = hold(temp.path()).unwrap();
        let lease_file = open(&temp.path().join(FILE)).unwrap();
        let started = UNIX_EPOCH + Duration::from_secs(10);
        lease_file.set_modified(started).unwrap();

        drop(first);
        assert!(
            temp.path().join(HEARTBEAT).is_file(),
            "a holder still beats into the directory"
        );
        assert_eq!(lease_file.metadata().unwrap().modified().unwrap(), started);
        assert!(evict(temp.path()).unwrap().is_none());
        drop(second);

        assert!(
            !temp.path().join(HEARTBEAT).exists(),
            "a directory nobody holds reads as free at once, not after the heartbeat goes stale"
        );
        assert!(lease_file.metadata().unwrap().modified().unwrap() > started);
        assert!(evict(temp.path()).unwrap().is_some());
    }

    #[test]
    fn an_eviction_is_refused_while_a_lease_is_held() {
        let temp = TempDir::new().unwrap();
        let lease = hold(temp.path()).unwrap();

        assert!(evict(temp.path()).unwrap().is_none());
        drop(lease);
        assert!(evict(temp.path()).unwrap().is_some());
    }

    #[test]
    fn a_released_holder_does_not_touch_a_replacement_directory() {
        let temp = TempDir::new().unwrap();
        let build = temp.path().join("lane");
        let mut lease = hold(&build).unwrap();
        let heartbeat = lease.heartbeat.take().unwrap();
        drop(heartbeat.stop);
        heartbeat.beating.join().unwrap();
        drop(lease.lock.take());

        let eviction = evict(&build).unwrap().unwrap();
        fs::rename(&build, temp.path().join(".evicting-lane")).unwrap();
        fs::create_dir_all(&build).unwrap();
        let marker = open(&build.join(FILE)).unwrap();
        let heartbeat = open(&build.join(HEARTBEAT)).unwrap();
        let modified = UNIX_EPOCH + Duration::from_secs(10);
        marker.set_modified(modified).unwrap();
        heartbeat.set_modified(modified).unwrap();
        drop(eviction);

        drop(lease);

        assert_eq!(marker.metadata().unwrap().modified().unwrap(), modified);
        assert!(build.join(HEARTBEAT).is_file());
        assert_eq!(heartbeat.metadata().unwrap().modified().unwrap(), modified);
    }

    #[test]
    fn a_lease_waits_out_an_eviction() {
        let temp = TempDir::new().unwrap();
        let eviction = evict(temp.path())
            .unwrap()
            .expect("nobody leases the directory");
        let evictor = thread::spawn(move || {
            thread::sleep(Duration::from_millis(200));
            drop(eviction);
        });

        let lease = hold(temp.path());

        evictor.join().unwrap();
        lease.expect("a job waits for an eviction to let go instead of failing");
    }

    #[test]
    fn a_lease_not_taken_within_its_bound_fails() {
        let temp = TempDir::new().unwrap();
        let eviction = evict(temp.path())
            .unwrap()
            .expect("nobody leases the directory");

        let error = hold_within(temp.path(), Duration::from_millis(50))
            .expect_err("a job never builds unleased");

        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        drop(eviction);
    }

    #[test]
    fn a_lock_on_a_lease_moved_away_is_no_lease() {
        let temp = TempDir::new().unwrap();
        let build = temp.path().join("lane");
        fs::create_dir_all(&build).unwrap();
        let path = build.join(FILE);
        let waiting = open(&path).unwrap();
        fs::rename(&build, temp.path().join(".evicting-lane")).unwrap();
        fs::create_dir_all(&build).unwrap();

        let taken = take(waiting, &path, Instant::now()).unwrap();

        assert!(taken.is_none(), "a lock on the moved lease guards nothing");
    }

    #[test]
    fn an_eviction_lock_on_a_lease_moved_away_is_no_eviction() {
        let temp = TempDir::new().unwrap();
        let build = temp.path().join("lane");
        fs::create_dir_all(&build).unwrap();
        let path = build.join(FILE);
        let losing = open(&path).unwrap();
        fs::rename(&build, temp.path().join(".evicting-lane")).unwrap();
        fs::create_dir_all(&build).unwrap();

        let fenced = fence(losing, &path).unwrap();

        assert!(fenced.is_none(), "a lock on the moved lease fences nothing");
    }
}
