use std::{
    io::Write,
    sync::{
        atomic::{AtomicUsize, Ordering},
        mpsc,
    },
};

use kithara_platform::time::{Duration, WallInstant};

pub(crate) mod consts {
    pub(crate) const MAX_CAPTURE_WORKERS: usize = 4;
    pub(crate) const CAPACITY_NOTE: &str = "diagnostic capture skipped: worker limit reached";
    pub(super) const SPAWN_NOTE: &str = "diagnostic capture skipped: worker spawn failed";
}

// This pool owns the process-wide capture count. A worker retains its permit
// through blocked output, capture, and unwind. Relaxed ordering protects only
// the numeric bound; completion uses the channel, not this count.
static CAPTURES: CapturePool = CapturePool::new();

pub(crate) struct CapturePool {
    outstanding: AtomicUsize,
}

impl CapturePool {
    pub(crate) const fn new() -> Self {
        Self {
            outstanding: AtomicUsize::new(0),
        }
    }

    fn reserve(&'static self) -> Option<CapturePermit> {
        self.outstanding
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |count| {
                (count < consts::MAX_CAPTURE_WORKERS).then_some(count + 1)
            })
            .ok()
            .map(|_| CapturePermit(self))
    }

    pub(crate) fn collect(
        &'static self,
        budget: Duration,
        capture: impl FnOnce() + Send + 'static,
    ) -> Option<&'static str> {
        let started = WallInstant::now();
        let Some(permit) = self.reserve() else {
            return Some(consts::CAPACITY_NOTE);
        };
        let _exclusion = crate::memory::exclude_current_thread();
        let (done, completed) = mpsc::sync_channel(1);
        // spawn_excluded waits for startup. The timeout caller must never wait
        // for worker startup or join a worker blocked in output or capture.
        let worker = std::thread::Builder::new()
            .name("kithara-timeout-dump".to_owned())
            .spawn(move || {
                let _permit = permit;
                let _exclusion = crate::memory::exclude_current_thread();
                capture();
                let _ = done.send(());
            });
        if worker.is_err() {
            return Some(consts::SPAWN_NOTE);
        }
        if !budget.is_zero() {
            let _ = completed.recv_timeout(budget.saturating_sub(started.elapsed()));
        }
        None
    }
}

struct CapturePermit(&'static CapturePool);

impl Drop for CapturePermit {
    fn drop(&mut self) {
        self.0.outstanding.fetch_sub(1, Ordering::Relaxed);
    }
}

pub(crate) fn collect(
    budget: Duration,
    capture: impl FnOnce() + Send + 'static,
) -> Option<&'static str> {
    CAPTURES.collect(budget, capture)
}

// Call only on a capture worker. Stderr can block on either Rust's global lock
// or the OS sink. The abort thread never writes, waits, or joins this worker.
pub(crate) fn write_hard_timeout(diagnostic: &str) {
    let _ = writeln!(
        std::io::stderr(),
        "\n\x1b[1;31mHARD TIMEOUT\x1b[0m: {diagnostic}. Aborting process.\n",
    );
}
