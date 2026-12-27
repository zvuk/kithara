use std::{
    fs::File,
    io::{self, Error, ErrorKind, Read as _, Seek as _, SeekFrom, Write as _},
    thread,
    time::Instant,
};

use fs4::{FileExt, TryLockError};
use tracing_minimal::{info, warn};

use crate::consts;

/// What a caller about to wait on a lock says about the wait.
#[derive(Clone, Copy, Debug)]
pub struct Wait<'a> {
    /// What the caller is waiting for, as a reader of the log names it.
    pub subject: &'a str,
    /// Who the caller is, recorded in the lock file while it holds it.
    pub holder: &'a str,
}

/// Advisory `flock` released on drop; logs waiting heartbeats and lock duration.
#[derive(Debug)]
pub struct FileLock {
    file: File,
    recorded: bool,
}

impl FileLock {
    /// Get exclusive lock and record `wait.holder` (write errors are logged only).
    /// # Errors
    /// Returns an error if locking fails.
    pub fn exclusive(file: File, wait: &Wait<'_>) -> io::Result<Self> {
        Self::exclusive_with_check(file, wait, || Ok(()))
    }

    /// Get exclusive lock, running `check` before each try.
    /// # Errors
    /// Returns checkpoint or locking errors.
    pub fn exclusive_with_check<F>(file: File, wait: &Wait<'_>, check: F) -> io::Result<Self>
    where
        F: FnMut() -> io::Result<()>,
    {
        acquire(
            &file,
            wait.subject,
            <File as FileExt>::try_lock,
            None,
            check,
        )?;
        let lock = Self {
            file,
            recorded: true,
        };
        if let Err(error) = lock.record(wait.holder) {
            warn!(
                "took {} without recording its holder, so a waiter cannot name it: {error}",
                wait.subject
            );
        }
        Ok(lock)
    }

    fn record(&self, holder: &str) -> io::Result<()> {
        let mut file = &self.file;
        file.set_len(0)?;
        file.seek(SeekFrom::Start(0))?;
        write!(file, "holder={holder}\nsince={}\n", unix_now_secs())
    }

    /// Get shared lock and clear any stale dead-holder record.
    /// # Errors
    /// Returns an error if locking fails.
    pub fn shared(file: File, subject: &str) -> io::Result<Self> {
        Self::take_shared(file, subject, None, || Ok(()))
    }

    /// Get shared lock before `deadline`.
    /// # Errors
    /// Returns `TimedOut` at `deadline` or a locking error.
    pub fn shared_until(file: File, subject: &str, deadline: Instant) -> io::Result<Self> {
        Self::take_shared(file, subject, Some(deadline), || Ok(()))
    }

    /// Get shared lock, running `check` before each try.
    /// # Errors
    /// Returns checkpoint or locking errors.
    pub fn shared_with_check<F>(file: File, subject: &str, check: F) -> io::Result<Self>
    where
        F: FnMut() -> io::Result<()>,
    {
        Self::take_shared(file, subject, None, check)
    }

    fn take_shared<F>(
        file: File,
        subject: &str,
        deadline: Option<Instant>,
        check: F,
    ) -> io::Result<Self>
    where
        F: FnMut() -> io::Result<()>,
    {
        let lock = Self::shared_without_record(file, subject, deadline, check)?;
        if let Err(error) = clear_record(&lock.file) {
            warn!("took {subject}, but a dead holder's record stays in its lock file: {error}");
        }
        Ok(lock)
    }

    pub(crate) fn shared_without_record<F>(
        file: File,
        subject: &str,
        deadline: Option<Instant>,
        check: F,
    ) -> io::Result<Self>
    where
        F: FnMut() -> io::Result<()>,
    {
        acquire(
            &file,
            subject,
            <File as FileExt>::try_lock_shared,
            deadline,
            check,
        )?;
        Ok(Self {
            file,
            recorded: false,
        })
    }

    /// Try to take an exclusive lock without blocking.
    /// # Errors
    /// Returns [`TryLockError::WouldBlock`] if held.
    pub fn try_exclusive(file: File) -> Result<Self, TryLockError> {
        FileExt::try_lock(&file)?;
        Ok(Self {
            file,
            recorded: false,
        })
    }

    /// Try to take a shared lock without blocking.
    /// # Errors
    /// Returns [`TryLockError::WouldBlock`] if held exclusively.
    pub fn try_shared(file: File) -> Result<Self, TryLockError> {
        FileExt::try_lock_shared(&file)?;
        Ok(Self {
            file,
            recorded: false,
        })
    }
}

fn clear_record(file: &File) -> io::Result<()> {
    if file.metadata()?.len() > 0 {
        file.set_len(0)?;
    }
    Ok(())
}

impl Drop for FileLock {
    fn drop(&mut self) {
        if self.recorded {
            let _ = self.file.set_len(0);
        }
        let _ = FileExt::unlock(&self.file);
    }
}

fn acquire(
    file: &File,
    subject: &str,
    attempt: fn(&File) -> Result<(), TryLockError>,
    deadline: Option<Instant>,
    mut check: impl FnMut() -> io::Result<()>,
) -> io::Result<()> {
    let started = Instant::now();
    let mut announced: Option<Instant> = None;
    loop {
        check()?;
        match attempt(file) {
            Ok(()) => break,
            Err(TryLockError::WouldBlock) => {}
            Err(TryLockError::Error(error)) => return Err(error),
        }
        if announced.is_none_or(|at| at.elapsed() >= consts::LOCK_WAIT_HEARTBEAT) {
            warn!(
                "waiting for {subject} ({} s so far), held by {}",
                started.elapsed().as_secs(),
                holder_of(file)
            );
            announced = Some(Instant::now());
        }
        let pause = match deadline {
            None => consts::LOCK_WAIT_POLL,
            Some(deadline) => match deadline.checked_duration_since(Instant::now()) {
                Some(left) if !left.is_zero() => left.min(consts::LOCK_WAIT_POLL),
                _ => {
                    return Err(Error::new(
                        ErrorKind::TimedOut,
                        format!(
                            "{subject} still held by {} after {} s",
                            holder_of(file),
                            started.elapsed().as_secs()
                        ),
                    ));
                }
            },
        };
        thread::sleep(pause);
    }
    if announced.is_some() {
        info!("took {subject} after {} s", started.elapsed().as_secs());
    }
    Ok(())
}

fn holder_of(file: &File) -> String {
    read_record(file).map_or_else(
        |error| format!("a holder whose record is unreadable ({error})"),
        |text| {
            let field = |name: &str| {
                text.lines()
                    .find_map(|line| line.strip_prefix(name)?.strip_prefix('='))
            };
            let since = field("since").and_then(|since| since.parse::<u64>().ok());
            field("holder").zip(since).map_or_else(
                || {
                    "a holder that left no record (shared and non-waiting holders write none)"
                        .to_owned()
                },
                |(holder, since)| {
                    format!("{holder} for {} s", unix_now_secs().saturating_sub(since))
                },
            )
        },
    )
}

fn read_record(mut file: &File) -> io::Result<String> {
    let mut text = String::new();
    file.seek(SeekFrom::Start(0))?;
    file.read_to_string(&mut text)?;
    Ok(text)
}

fn unix_now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[cfg(test)]
mod tests {
    use std::{
        fs::{self, File, OpenOptions},
        io,
        sync::{Arc, Condvar, Mutex},
        thread,
    };

    use fs4::TryLockError;
    use tempfile::TempDir;
    use tracing_subscriber::fmt::MakeWriter;

    use super::{FileLock, Wait};

    fn open(directory: &TempDir) -> File {
        OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(directory.path().join("lock"))
            .expect("open the lock file")
    }

    fn record(directory: &TempDir) -> String {
        fs::read_to_string(directory.path().join("lock")).expect("read the lock file")
    }

    #[test]
    fn a_checkpoint_can_cancel_before_an_uncontended_take() {
        let directory = TempDir::new().unwrap();
        let error = FileLock::exclusive_with_check(
            open(&directory),
            &Wait {
                subject: "checkpoint fixture",
                holder: "cancelled caller",
            },
            || Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled")),
        )
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Interrupted);
        assert!(FileLock::try_exclusive(open(&directory)).is_ok());
    }

    #[derive(Clone, Default)]
    struct Sink(Arc<(Mutex<Vec<u8>>, Condvar)>);

    impl Sink {
        fn subscriber(&self) -> impl tracing_minimal::Subscriber + Send + Sync + 'static {
            tracing_subscriber::fmt()
                .with_ansi(false)
                .without_time()
                .with_target(false)
                .with_writer(self.clone())
                .finish()
        }

        fn text(&self) -> String {
            let (buffer, _) = &*self.0;
            String::from_utf8_lossy(&buffer.lock().unwrap()).into_owned()
        }

        fn wait_for(&self, needle: &str) -> String {
            let (buffer, logged) = &*self.0;
            let mut bytes = buffer.lock().unwrap();
            loop {
                let found = String::from_utf8_lossy(&bytes)
                    .lines()
                    .find(|line| line.contains(needle))
                    .map(str::to_owned);
                if let Some(line) = found {
                    return line;
                }
                bytes = logged.wait(bytes).unwrap();
            }
        }
    }

    impl io::Write for Sink {
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }

        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            let (buffer, logged) = &*self.0;
            buffer.lock().unwrap().extend_from_slice(bytes);
            logged.notify_all();
            Ok(bytes.len())
        }
    }

    impl<'a> MakeWriter<'a> for Sink {
        type Writer = Self;

        fn make_writer(&'a self) -> Self::Writer {
            self.clone()
        }
    }

    fn contend(
        sink: &Sink,
        file: File,
        subject: &'static str,
    ) -> thread::JoinHandle<io::Result<()>> {
        let sink = sink.clone();
        thread::spawn(move || {
            tracing_minimal::subscriber::with_default(sink.subscriber(), || {
                FileLock::exclusive(
                    file,
                    &Wait {
                        subject,
                        holder: "job-b",
                    },
                )
                .map(drop)
            })
        })
    }

    #[test]
    fn a_holder_refuses_a_second_exclusive_request() {
        let directory = TempDir::new().expect("temporary directory");
        let held = FileLock::try_shared(open(&directory)).expect("take the lock");

        assert!(matches!(
            FileLock::try_exclusive(open(&directory)),
            Err(TryLockError::WouldBlock)
        ));
        drop(held);
    }

    #[test]
    fn an_uncontended_exclusive_lock_is_silent_and_records_its_holder_while_held() {
        let directory = TempDir::new().expect("temporary directory");
        let sink = Sink::default();

        let held = tracing_minimal::subscriber::with_default(sink.subscriber(), || {
            FileLock::exclusive(
                open(&directory),
                &Wait {
                    subject: "the test lock",
                    holder: "job-a",
                },
            )
        })
        .expect("take the lock");

        let written = record(&directory);
        assert!(written.starts_with("holder=job-a\nsince="), "{written}");
        assert_eq!(sink.text(), "");
        drop(held);
        assert_eq!(record(&directory), "");
    }

    #[test]
    fn a_wait_on_shared_holders_says_they_left_no_record() {
        let directory = TempDir::new().expect("temporary directory");
        fs::write(
            directory.path().join("lock"),
            "holder=a-job-that-died\nsince=1\n",
        )
        .expect("leave a stale record");
        let reader = FileLock::shared(open(&directory), "the journal").expect("take the lock");
        let sink = Sink::default();
        let waiter = contend(&sink, open(&directory), "the test lock");

        let waiting = sink.wait_for("waiting for the test lock");
        assert!(
            waiting.contains("held by a holder that left no record"),
            "{waiting}"
        );
        drop(reader);
        waiter.join().unwrap().expect("take the released lock");
    }

    #[cfg(unix)]
    mod native {
        use std::{
            process::Command,
            sync::atomic::{AtomicBool, Ordering},
        };

        use super::*;

        #[test]
        fn a_contended_lock_names_its_holder_and_reports_the_take() {
            let directory = TempDir::new().expect("temporary directory");
            let first = FileLock::exclusive(
                open(&directory),
                &Wait {
                    subject: "the first lock",
                    holder: "job-a",
                },
            )
            .expect("take the lock");
            let sink = Sink::default();
            let waiter = contend(&sink, open(&directory), "the test lock");

            let waiting = sink.wait_for("waiting for the test lock");
            assert!(waiting.contains("held by job-a for "), "{waiting}");
            drop(first);
            waiter.join().unwrap().expect("take the released lock");

            let text = sink.text();
            assert!(text.contains("took the test lock after "), "{text}");
        }

        #[test]
        fn a_released_lock_is_free_while_children_are_being_spawned() {
            let directory = TempDir::new().expect("temporary directory");
            let stop = Arc::new(AtomicBool::new(false));
            let spawner = {
                let stop = Arc::clone(&stop);
                thread::spawn(move || {
                    while !stop.load(Ordering::Relaxed) {
                        let mut child = Command::new("/bin/sh")
                            .args(["-c", "exit 0"])
                            .spawn()
                            .expect("spawn a child");
                        child.wait().expect("reap the child");
                    }
                })
            };

            let mut still_held = 0;
            for _ in 0..2_000 {
                match FileLock::try_shared(open(&directory)) {
                    Ok(held) => drop(held),
                    Err(_) => still_held += 1,
                }
                match FileLock::try_exclusive(open(&directory)) {
                    Ok(held) => drop(held),
                    Err(_) => still_held += 1,
                }
            }
            stop.store(true, Ordering::Relaxed);
            spawner.join().expect("join the spawner");

            assert_eq!(
                still_held, 0,
                "a lock nobody holds must not read as held to the next asker"
            );
        }
    }

    #[test]
    fn a_lock_it_cannot_record_in_still_holds() {
        let directory = TempDir::new().expect("temp dir");
        drop(open(&directory));
        let read_only = File::open(directory.path().join("lock")).expect("open read-only");

        let _held = FileLock::exclusive(
            read_only,
            &Wait {
                subject: "the journal",
                holder: "job-a",
            },
        )
        .expect("the lock is taken without its record");

        assert!(matches!(
            FileLock::try_exclusive(open(&directory)),
            Err(TryLockError::WouldBlock)
        ));
    }

    #[test]
    fn a_stale_record_it_cannot_clear_still_gives_the_shared_lock() {
        let directory = TempDir::new().expect("temp dir");
        fs::write(directory.path().join("lock"), "holder=job-dead\nsince=1\n")
            .expect("leave a record");
        let read_only = File::open(directory.path().join("lock")).expect("open read-only");

        let _reader = FileLock::shared(read_only, "the journal")
            .expect("the shared lock is taken without clearing the record");

        assert!(matches!(
            FileLock::try_exclusive(open(&directory)),
            Err(TryLockError::WouldBlock)
        ));
    }
}
