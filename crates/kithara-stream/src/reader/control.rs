use std::{
    fmt,
    sync::atomic::{AtomicBool, Ordering},
};

use kithara_platform::{
    CancelScope, CancelToken,
    sync::{Arc, CondvarGate, Mutex, Notify, OnceLock},
};

use crate::{PendingReason, WorkerWake};

#[derive(Default)]
struct Readiness {
    revision: u64,
    pending: Option<PendingReason>,
}

struct ReaderState {
    cancel: CancelScope,
    readiness: CondvarGate<Readiness>,
    progress: Notify,
    native: OnceLock<()>,
    wake: OnceLock<Arc<dyn WorkerWake>>,
    parser_restore: Mutex<Option<Arc<AtomicBool>>>,
    retired_seek: AtomicBool,
}

/// Cancellation and readiness of one opened decoder input.
/// Nonblocking custom inputs signal readiness after publishing new bytes.
#[derive(Clone)]
#[non_exhaustive]
pub struct ReaderControl {
    state: Arc<ReaderState>,
}

impl fmt::Debug for ReaderControl {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ReaderControl")
            .field("cancelled", &self.is_cancelled())
            .field("blocking", &self.is_blocking())
            .finish_non_exhaustive()
    }
}

impl ReaderControl {
    /// Derive an independent reader lifetime from its source owner.
    #[must_use]
    pub fn new(parent: Option<CancelToken>) -> Self {
        Self {
            state: Arc::new(ReaderState {
                cancel: CancelScope::new(parent),
                readiness: CondvarGate::default(),
                progress: Notify::default(),
                native: OnceLock::new(),
                wake: OnceLock::new(),
                parser_restore: Mutex::new(None),
                retired_seek: AtomicBool::new(false),
            }),
        }
    }

    /// Let the contract-origin seek land after this reader has been cancelled.
    pub fn begin_retired_seek(&self) {
        self.state.retired_seek.store(true, Ordering::Release);
    }

    /// Retire only this reader, leaving its source and siblings live.
    pub fn cancel(&self) {
        self.state.cancel.cancel();
        self.notify();
    }

    /// Drop a restore flag the parser never took.
    pub fn clear_parser_restore(&self) {
        *self.state.parser_restore.lock() = None;
    }

    /// Clear a condition after source progress without manufacturing a readiness edge.
    pub fn clear_pending(&self) {
        self.state.readiness.lock().pending = None;
    }

    /// End the window in which a cancelled reader may still seek.
    pub fn end_retired_seek(&self) {
        self.state.retired_seek.store(false, Ordering::Release);
    }

    /// Native parser input always waits off-core, independently of caller preparation policy.
    #[must_use]
    pub fn is_blocking(&self) -> bool {
        self.state.native.get().is_some()
    }

    /// Publish availability after bytes or a terminal input result changed.
    pub fn notify(&self) {
        {
            let mut readiness = self.state.readiness.lock();
            readiness.revision = readiness.revision.wrapping_add(1);
            readiness.pending = None;
        }
        self.state.readiness.notify_all();
    }

    /// Notify the owning lane and asynchronous preparation waiter after parser progress.
    pub fn notify_progress(&self) {
        self.state.progress.notify_one();
        self.wake_lane();
    }

    /// Transfer this input to a persistent native parser before its first operation.
    pub fn require_blocking(&self) {
        let _ = self.state.native.set(());
    }

    /// Whether a cancelled seek is the contract-origin restore.
    #[must_use]
    pub fn retired_seek(&self) -> bool {
        self.state.retired_seek.load(Ordering::Acquire)
    }

    /// Retain a source's typed condition without ending its parser operation.
    pub fn set_pending(&self, reason: PendingReason) {
        self.state.readiness.lock().pending = Some(reason);
        self.wake_lane();
    }

    /// Bind the owning audio lane's completion wake before starting parser work.
    pub fn set_worker_wake(&self, wake: Arc<dyn WorkerWake>) {
        let _ = self.state.wake.set(wake);
    }

    /// Take the restore flag for the parser that owns the source.
    #[must_use]
    pub fn take_parser_restore(&self) -> Option<Arc<AtomicBool>> {
        self.state.parser_restore.lock().take()
    }

    /// Remember the open's restore flag until the parser copies it.
    pub fn track_parser_restore(&self, flag: Arc<AtomicBool>) {
        *self.state.parser_restore.lock() = Some(flag);
    }

    /// Wait for a source publication or this reader's cancellation.
    /// Returns false when the reader was cancelled.
    #[must_use]
    pub fn wait(&self, revision: u64) -> bool {
        let control = self.clone();
        let _cancel_wake = self
            .state
            .cancel
            .token()
            .on_cancel(move || control.notify());
        let mut readiness = self.state.readiness.lock();
        while readiness.revision == revision && !self.is_cancelled() {
            readiness = self.state.readiness.wait(readiness);
        }
        if readiness.revision != revision {
            readiness.pending = None;
        }
        drop(readiness);
        !self.is_cancelled()
    }

    /// Await parser progress for this input's single asynchronous preparation owner.
    /// A notification before the wait retains one permit.
    pub fn wait_for_progress(&self) -> impl Future<Output = ()> + '_ {
        self.state.progress.notified()
    }

    fn wake_lane(&self) {
        if let Some(wake) = self.state.wake.get() {
            wake.wake();
        }
    }

    delegate::delegate! {
        to self.state.cancel {
            /// Cancellation observed by this reader's actual I/O waits.
            #[must_use]
            #[call(token)]
            pub fn cancel_token(&self) -> CancelToken;
            /// Whether the reader has been retired.
            #[must_use]
            pub fn is_cancelled(&self) -> bool;
        }
        to self.state.readiness {
            /// Observe the readiness edge before attempting a read.
            #[must_use]
            #[expr($.revision)]
            #[call(lock)]
            pub fn revision(&self) -> u64;
            /// Exact availability condition encountered by an operation still in flight.
            #[must_use]
            #[expr($.pending)]
            #[call(lock)]
            pub fn pending_reason(&self) -> Option<PendingReason>;
        }
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use std::{
        pin::pin,
        task::{Context, Poll, Waker},
    };

    use kithara_platform::{thread, time::Duration};
    use kithara_test_utils::{kithara, mock::CallCounter, wait_until_blocking};

    use super::*;
    use crate::{NotReadyCause, mock::CountingWorkerWake};

    #[kithara::test]
    fn set_pending_wakes_worker_without_signalling_progress() {
        let control = ReaderControl::new(None);
        let wakes = CallCounter::default();
        control.set_worker_wake(Arc::new(CountingWorkerWake::new(wakes.clone())));

        control.set_pending(PendingReason::NotReady(NotReadyCause::WaitBudgetExhausted));
        assert_eq!(wakes.get(), 1);

        let mut cx = Context::from_waker(Waker::noop());
        let mut waiting = pin!(control.wait_for_progress());
        assert_eq!(waiting.as_mut().poll(&mut cx), Poll::Pending);

        control.set_pending(PendingReason::Retry);
        assert_eq!(wakes.get(), 2);
        assert_eq!(waiting.as_mut().poll(&mut cx), Poll::Pending);

        control.notify_progress();
        assert_eq!(wakes.get(), 3);
        assert_eq!(waiting.as_mut().poll(&mut cx), Poll::Ready(()));

        control.notify_progress();
        assert_eq!(wakes.get(), 4);
        let mut permit = pin!(control.wait_for_progress());
        assert_eq!(permit.as_mut().poll(&mut cx), Poll::Ready(()));
    }

    #[kithara::test]
    fn notify_availability_does_not_signal_progress_or_wake_lane() {
        let control = ReaderControl::new(None);
        let wakes = CallCounter::default();
        control.set_worker_wake(Arc::new(CountingWorkerWake::new(wakes.clone())));

        control.set_pending(PendingReason::Retry);
        assert_eq!(wakes.get(), 1);
        assert_eq!(control.pending_reason(), Some(PendingReason::Retry));

        let mut cx = Context::from_waker(Waker::noop());
        let mut waiting = pin!(control.wait_for_progress());
        assert_eq!(waiting.as_mut().poll(&mut cx), Poll::Pending);

        let rev0 = control.revision();
        control.notify();
        assert_eq!(control.revision(), rev0.wrapping_add(1));
        assert_eq!(control.pending_reason(), None);
        assert_eq!(wakes.get(), 1);
        assert_eq!(waiting.as_mut().poll(&mut cx), Poll::Pending);

        control.notify_progress();
        assert_eq!(wakes.get(), 2);
        assert_eq!(waiting.as_mut().poll(&mut cx), Poll::Ready(()));
    }

    #[kithara::test(miri)]
    fn wait_clears_stale_pending_when_revision_already_advanced() {
        let control = ReaderControl::new(None);
        let revision = control.revision();
        control.notify();
        control.set_pending(PendingReason::Retry);
        assert_eq!(control.pending_reason(), Some(PendingReason::Retry));
        assert!(control.wait(revision));
        assert_eq!(control.pending_reason(), None);
    }

    #[kithara::test(miri, flash(false), timeout(Duration::from_secs(5)))]
    fn cancellation_at_park_publishes_a_guarded_readiness_edge() {
        for from_parent in [false, true] {
            let parent = CancelScope::new(None);
            let control = ReaderControl::new(Some(parent.token()));
            let revision = control.revision();
            let mut readiness = control.state.readiness.lock();
            assert_eq!(readiness.revision, revision);
            assert!(!control.is_cancelled());

            let waiting_control = control.clone();
            let reader = thread::spawn_named("reader-control-wait", move || {
                waiting_control.wait(revision)
            });
            let cancelling_control = control.clone();
            let cancelling_parent = parent.token();
            let canceller = thread::spawn_named("reader-control-cancel", move || {
                if from_parent {
                    cancelling_parent.cancel();
                } else {
                    cancelling_control.cancel();
                }
            });
            wait_until_blocking(Duration::from_secs(1), "reader cancellation", || {
                control.is_cancelled()
            })
            .expect("cancellation lands after the live predicate, before parking");
            assert!(control.is_cancelled());

            let deadline = control.state.readiness.instant() + Duration::from_secs(1);
            while readiness.revision == revision && control.state.readiness.instant() < deadline {
                readiness = control.state.readiness.wait_until(readiness, deadline);
            }
            let published = readiness.revision != revision;
            drop(readiness);

            canceller.join().expect("cancelling owner");
            assert!(!reader.join().expect("cancelled reader"));
            assert!(
                published,
                "the cancellation wake must publish under the readiness lock"
            );
            assert_eq!(parent.is_cancelled(), from_parent);
        }
    }
}
