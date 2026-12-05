use kithara_platform::{
    sync::{
        Arc, ThreadGate, WaitGate,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

/// Cloneable immediate and deferred scheduler wake capability.
#[derive(Clone, Default)]
pub struct Wake {
    inner: Arc<WakeInner>,
}

impl Wake {
    fn wait(&self, timeout: Duration) -> bool {
        if self.inner.gate.take_posted() {
            return true;
        }
        let since = self.inner.seen.load(Ordering::Relaxed);
        let woken = self.inner.gate.wait_poll_timeout(since, timeout);
        self.inner
            .seen
            .store(self.inner.gate.current(), Ordering::Relaxed);
        woken
    }

    delegate::delegate! {
        to self.inner.gate {
            /// Coalesce a future dispatcher pass without unparking the thread.
            #[call(post)]
            pub fn defer(&self);
            /// Wake the dispatcher immediately from an off-real-time thread.
            #[call(signal)]
            pub fn wake(&self);
        }
        to self {
            #[call(wait)]
            pub(crate) fn wait_timeout(&self, timeout: Duration) -> bool;
        }
    }
}

#[derive(Default)]
struct WakeInner {
    seen: AtomicU64,
    gate: ThreadGate,
}

/// Observe immediate gate signals and pending deferred work without consuming either.
#[cfg(any(test, feature = "mock"))]
#[must_use]
pub fn wake_state(wake: &Wake) -> (u64, bool) {
    let posted = wake.inner.gate.take_posted();
    if posted {
        wake.inner.gate.post();
    }
    (wake.inner.gate.current(), posted)
}

#[cfg(test)]
mod tests {
    use kithara_platform::time::Duration;
    use kithara_test_utils::kithara;

    use super::Wake;

    #[kithara::test(native, browser)]
    fn deferred_wake_is_level_triggered_and_coalesced() {
        let wake = Wake::default();
        wake.defer();
        wake.defer();

        assert!(wake.wait_timeout(Duration::ZERO));
        assert!(!wake.wait_timeout(Duration::ZERO));
    }

    #[kithara::test(native)]
    fn deferred_wake_publishes_preceding_work() {
        use kithara_platform::{
            sync::{
                Arc,
                atomic::{AtomicUsize, Ordering},
            },
            thread,
            time::WallInstant,
        };

        let wake = Wake::default();
        let published = Arc::new(AtomicUsize::new(0));
        let producer_wake = wake.clone();
        let producer_value = Arc::clone(&published);
        let producer = thread::spawn(move || {
            producer_value.store(42, Ordering::Relaxed);
            producer_wake.defer();
        });

        let deadline = WallInstant::now() + Duration::from_secs(2);
        while !wake.wait_timeout(Duration::ZERO) {
            assert!(
                WallInstant::now() < deadline,
                "deferred wake was not observed"
            );
            thread::yield_now();
        }
        assert_eq!(published.load(Ordering::Relaxed), 42);
        producer.join().expect("producer must not panic");
    }

    /// Flash reaches the producer's tick only after the started waiter parks.
    #[kithara::test(native)]
    fn deferred_wake_is_observed_after_parking() {
        use kithara_platform::{
            flash,
            sync::{
                Arc,
                atomic::{AtomicUsize, Ordering},
                mpsc,
            },
            thread,
            time::WallInstant,
        };

        if !flash::ambient_snapshot() {
            return;
        }

        let wake = Wake::default();
        let (started, ready) = mpsc::channel();
        let observed = Arc::new(AtomicUsize::new(0));
        let waiter_wake = wake.clone();
        let waiter_observed = Arc::clone(&observed);
        let waiter = thread::spawn(move || {
            started.send(()).expect("waiter start signal");
            let woken = waiter_wake.wait_timeout(Duration::from_millis(2));
            waiter_observed.store(if woken { 1 } else { 2 }, Ordering::Release);
        });

        ready.recv().expect("waiter must start");
        thread::sleep(Duration::from_millis(1));
        assert_eq!(
            observed.load(Ordering::Acquire),
            0,
            "the waiter must not have timed out"
        );
        wake.defer();

        let deadline = WallInstant::now() + Duration::from_secs(5);
        while observed.load(Ordering::Acquire) == 0 {
            assert!(
                WallInstant::now() < deadline,
                "the parked wake did not observe the post"
            );
            thread::yield_now();
        }
        assert_eq!(observed.load(Ordering::Acquire), 1);
        waiter.join().expect("waiter must not panic");
    }
}
