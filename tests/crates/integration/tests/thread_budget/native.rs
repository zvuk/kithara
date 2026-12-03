#[cfg(target_os = "macos")]
use std::sync::{Arc, Barrier};
use std::{
    num::NonZeroUsize,
    sync::mpsc::{self, RecvTimeoutError, Sender},
    thread::{self, JoinHandle},
};

#[cfg(target_os = "macos")]
use dispatch2::{DispatchQoS, DispatchQueue, GlobalQueueIdentifier};
use kithara::{
    platform::{
        thread::{active_named_thread_count, sleep as thread_sleep, spawn_pool_thread},
        time::{Duration, WallInstant},
    },
    worker::{DispatcherConfig, OwnedPoolConfig, TaskConfig, Worker, WorkerConfig},
};
use kithara_integration_tests::kithara;
use kithara_test_utils::test::native_thread_count;
use tracing::info;

use super::consts::QUIESCE_WATCHDOG;
#[cfg(target_os = "macos")]
use super::consts::RUNTIME_THREADS;

pub(super) struct ThreadBudget {
    before: usize,
    stop: Sender<Command>,
    monitor: JoinHandle<(usize, usize, usize)>,
}

enum Command {
    Sample(Sender<()>),
    Stop,
}

impl ThreadBudget {
    /// Sample application threads after the OS-owned executor is ready.
    pub(super) fn start() -> Self {
        #[cfg(target_os = "macos")]
        warm_system_executor();
        let (stop, stopped) = mpsc::channel();
        let (ready, started) = mpsc::channel();
        let monitor = thread::spawn(move || {
            let before = thread_count();
            let mut peak = before;
            ready.send(before).expect("report sampler ready");
            loop {
                let command = stopped.recv_timeout(Duration::from_millis(1));
                let current = thread_count();
                peak = peak.max(current);
                match command {
                    Err(RecvTimeoutError::Timeout) => {}
                    Ok(Command::Sample(done)) => {
                        done.send(()).expect("report native sample complete");
                    }
                    Ok(Command::Stop) | Err(RecvTimeoutError::Disconnected) => {
                        return (before, peak, current);
                    }
                }
            }
        });
        let before = started
            .recv_timeout(Duration::from_secs(2))
            .expect("native thread sampler must start");
        info!(before, "native thread budget started");
        Self {
            before,
            stop,
            monitor,
        }
    }

    pub(super) fn observe(&self) {
        let (done, sampled) = mpsc::channel();
        self.stop
            .send(Command::Sample(done))
            .expect("request native thread sample");
        sampled
            .recv_timeout(Duration::from_secs(2))
            .expect("native thread sample must complete");
    }

    /// Enforce the sampled peak and wait for native thread and TLS teardown.
    pub(super) fn finish(self, growth: usize) {
        info!(
            before = self.before,
            current = thread_count(),
            growth,
            "native thread budget draining"
        );
        let deadline = WallInstant::now() + QUIESCE_WATCHDOG;
        loop {
            let current = thread_count();
            if current <= self.before {
                break;
            }
            assert!(
                WallInstant::now() < deadline,
                "native threads did not exit: before={}, current={current}",
                self.before
            );
            thread_sleep(Duration::from_millis(1));
        }
        let (before, peak, after) = self.stop();
        info!(before, peak, after, growth, "native thread budget");
        assert!(
            peak <= before + growth,
            "native thread budget exceeded: before={before}, peak={peak}, growth={growth}"
        );
        assert!(
            after <= before,
            "native threads leaked: before={before}, after={after}"
        );
    }

    fn stop(self) -> (usize, usize, usize) {
        self.stop
            .send(Command::Stop)
            .expect("stop native thread sampler");
        self.monitor.join().expect("native thread sampler")
    }
}

#[cfg(target_os = "macos")]
fn warm_system_executor() {
    let queue = DispatchQueue::global_queue(GlobalQueueIdentifier::QualityOfService(
        DispatchQoS::Default,
    ));
    let ready = Arc::new(Barrier::new(RUNTIME_THREADS + 1));
    for _ in 0..RUNTIME_THREADS {
        let ready = Arc::clone(&ready);
        queue.exec_async(move || {
            ready.wait();
            ready.wait();
        });
    }
    ready.wait();
    ready.wait();
}

fn thread_count() -> usize {
    native_thread_count().expect("read native thread count")
}

#[kithara::test(native, serial, flash(false))]
fn thread_budget_observes_pool_and_untracked_native_threads() {
    let budget = ThreadBudget::start();
    let before = active_named_thread_count();
    let (pool_release, pool_wait) = mpsc::channel();
    let (pool_ready, pool_started) = mpsc::channel();
    let pool = spawn_pool_thread("budget-pool-control", move || {
        pool_ready.send(()).expect("report pool thread ready");
        pool_wait.recv().expect("release pool thread");
    });
    let (raw_release, raw_wait) = mpsc::channel();
    let (raw_ready, raw_started) = mpsc::channel();
    let raw = thread::spawn(move || {
        raw_ready.send(()).expect("report raw thread ready");
        raw_wait.recv().expect("release raw thread");
    });
    pool_started.recv().expect("pool thread must start");
    raw_started.recv().expect("raw thread must start");
    assert_eq!(active_named_thread_count(), before);
    let (baseline, peak, current) = budget.stop();
    assert!(peak >= baseline + 2, "sampler missed native pool growth");
    assert!(current >= baseline + 2, "controls must still be alive");
    pool_release.send(()).expect("release pool control");
    raw_release.send(()).expect("release raw control");
    pool.join().expect("join pool control");
    raw.join().expect("join raw control");
}

#[kithara::test(native, serial, flash(false))]
#[case::one(1)]
#[case::three(3)]
fn thread_budget_owned_compute_pool_has_configured_width(#[case] width: usize) {
    let budget = ThreadBudget::start();
    let before = active_named_thread_count();
    let native_before = thread_count();
    let worker = Worker::new(WorkerConfig::new().with_owned_pool(OwnedPoolConfig::new(
        NonZeroUsize::new(width).expect("nonzero pool width"),
        "thread-budget-compute",
    )));
    let dispatcher = worker.dispatcher(DispatcherConfig::builder().name("budget-dispatch").build());
    let pending = dispatcher
        .reserve(TaskConfig::new())
        .expect("reserve compute task");
    let (release, wait) = mpsc::channel();
    let (ready, started) = mpsc::channel();
    pending
        .context()
        .submit_compute((), move |_, ()| {
            ready.send(()).expect("report compute job ready");
            wait.recv().expect("release compute job");
        })
        .expect("submit owned-pool compute job");
    started
        .recv_timeout(Duration::from_secs(2))
        .expect("compute job must start");
    assert_eq!(active_named_thread_count(), before + 1);
    assert_eq!(thread_count(), native_before + width + 1);
    budget.observe();
    release.send(()).expect("release compute job");
    drop(pending);
    drop(dispatcher);
    worker.shutdown();
    drop(worker);
    assert_eq!(active_named_thread_count(), before);
    budget.finish(width + 1);
}
