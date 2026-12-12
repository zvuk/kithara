use std::{
    num::NonZeroUsize,
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
    task::{Context, Poll},
};

use futures::task::AtomicWaker;
use kithara_platform::sync::Arc;

/// The shared decision for one bounded set of timed proposals.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum PublicationState {
    Preparing,
    Ready,
    Published,
    Aborted,
}

/// Publishes worker-side proposals or loses to their expiry/refusal.
/// Worker prep stays off realtime; silent root votes use preallocated storage and no waker.
/// Dropping the owner aborts an unpublished decision.
#[derive(Debug)]
pub struct Publication(Arc<Decision>);

/// A member's view of the shared decision; dropping a view does not decide it.
#[derive(Clone, Debug)]
pub struct PublicationGuard(Arc<Decision>);

impl PublicationGuard {
    /// Aborts preparation if publication has not won.
    pub fn abort(&self) {
        self.0.abort();
    }

    /// The shared decision as this member sees it now.
    #[must_use]
    pub fn state(&self) -> PublicationState {
        Decision::state(self.0.remaining.load(Ordering::SeqCst))
    }

    /// Withdraws the decision unless publication already won.
    ///
    /// # Errors
    /// Returns [`PublicationState::Published`] when publication won the CAS.
    pub fn withdraw(&self) -> Result<(), PublicationState> {
        if self.0.abort() {
            Ok(())
        } else {
            Err(self.state())
        }
    }
}

/// Unique custody of one proposal's vote. Send it through [`crate::Sender::propose`].
/// Dropping an unsent participant aborts the whole unpublished decision.
#[derive(Debug, fieldwork::Fieldwork)]
#[fieldwork(opt_in, get)]
pub struct Participant {
    #[field(get(deref = false), vis = "pub(crate)")]
    decision: Arc<Decision>,
    #[field(get = is_prepared, vis = "pub(crate)")]
    prepared: bool,
    notify: bool,
}

/// Command owns this signal: a single CAS orders publication against expiry.
/// Sequential consistency orders readiness observation against wake registration
/// and publishes the final decision without waiting on an executor thread.
#[derive(Debug)]
pub(crate) struct Decision {
    /// The owner's standing acceptance: the last vote publishes at once,
    /// unless expiry already won the CAS.
    authorized: AtomicBool,
    remaining: AtomicUsize,
    ready: AtomicWaker,
}

impl Decision {
    const ABORTED: usize = usize::MAX - 1;
    const PUBLISHED: usize = usize::MAX;

    fn abort(&self) -> bool {
        self.abort_notifying(true)
    }

    fn abort_notifying(&self, notify: bool) -> bool {
        let mut current = self.remaining.load(Ordering::SeqCst);
        while current < Self::ABORTED {
            match self.remaining.compare_exchange(
                current,
                Self::ABORTED,
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                Ok(_) => {
                    if notify {
                        self.ready.wake();
                    }
                    return true;
                }
                Err(actual) => current = actual,
            }
        }
        current == Self::ABORTED
    }

    pub(crate) fn is_published(&self) -> bool {
        self.remaining.load(Ordering::SeqCst) == Self::PUBLISHED
    }

    fn state(value: usize) -> PublicationState {
        match value {
            Self::PUBLISHED => PublicationState::Published,
            Self::ABORTED => PublicationState::Aborted,
            0 => PublicationState::Ready,
            _ => PublicationState::Preparing,
        }
    }
}

impl Publication {
    /// Allocates one decision and exactly `count` unique votes on the owner.
    ///
    /// # Panics
    /// Panics if the count cannot be represented alongside the two terminal states.
    #[must_use]
    pub fn new(count: NonZeroUsize) -> (Self, Vec<Participant>) {
        assert!(
            count.get() < Decision::ABORTED,
            "participant count exceeds decision capacity"
        );
        let decision = Arc::new(Decision {
            authorized: AtomicBool::new(false),
            remaining: AtomicUsize::new(count.get()),
            ready: AtomicWaker::new(),
        });
        let participants = (0..count.get())
            .map(|_| Participant {
                decision: Arc::clone(&decision),
                prepared: false,
                notify: true,
            })
            .collect();
        (Self(decision), participants)
    }

    /// Waits for readiness or a terminal decision; no worker waits for this owner.
    pub fn poll_ready(&self, cx: &mut Context<'_>) -> Poll<PublicationState> {
        self.0.ready.register(cx.waker());
        match self.state() {
            PublicationState::Preparing => Poll::Pending,
            state => Poll::Ready(state),
        }
    }

    /// The successful CAS is acceptance. An expired/refused proposal can never
    /// become published, even if its owner resumes after every worker deadline.
    ///
    /// # Errors
    /// Returns the current state when participants are not all ready or expiry won.
    pub fn publish(&mut self) -> Result<(), PublicationState> {
        self.0
            .remaining
            .compare_exchange(0, Decision::PUBLISHED, Ordering::SeqCst, Ordering::SeqCst)
            .map(|_| ())
            .map_err(Decision::state)
    }

    /// Accepts in advance: the last vote publishes without another owner turn.
    /// Expiry or refusal that wins the CAS first still aborts the decision.
    ///
    /// # Errors
    /// Returns the current state when expiry or refusal already won.
    pub fn publish_when_ready(&mut self) -> Result<(), PublicationState> {
        self.0.authorized.store(true, Ordering::SeqCst);
        match self.publish() {
            Ok(()) | Err(PublicationState::Preparing | PublicationState::Published) => Ok(()),
            Err(state) => Err(state),
        }
    }

    /// Admission state, independent of the participants' applied receipts.
    #[must_use]
    pub fn state(&self) -> PublicationState {
        Decision::state(self.0.remaining.load(Ordering::SeqCst))
    }

    /// Withdraws an unpublished decision. A publication that already won stays.
    ///
    /// # Errors
    /// Returns [`PublicationState::Published`] when publication won the CAS.
    pub fn withdraw(&mut self) -> Result<(), PublicationState> {
        if self.0.abort() {
            Ok(())
        } else {
            Err(self.state())
        }
    }
}

impl Drop for Publication {
    fn drop(&mut self) {
        self.0.abort();
    }
}

impl Participant {
    pub(crate) fn abort(&self) -> bool {
        self.decision.abort_notifying(self.notify)
    }

    /// Observes and can cancel this proposal without duplicating its vote.
    #[must_use]
    pub fn guard(&self) -> PublicationGuard {
        PublicationGuard(Arc::clone(&self.decision))
    }

    pub(crate) fn prepare(&mut self) {
        if self.prepared {
            return;
        }
        self.prepared = true;
        let mut current = self.decision.remaining.load(Ordering::SeqCst);
        while current > 0 && current < Decision::ABORTED {
            match self.decision.remaining.compare_exchange(
                current,
                current - 1,
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                Ok(previous) => {
                    if previous == 1 && self.decision.authorized.load(Ordering::SeqCst) {
                        let _ = self.decision.remaining.compare_exchange(
                            0,
                            Decision::PUBLISHED,
                            Ordering::SeqCst,
                            Ordering::SeqCst,
                        );
                    }
                    if previous == 1 && self.notify {
                        self.decision.ready.wake();
                    }
                    return;
                }
                Err(actual) => current = actual,
            }
        }
    }

    pub(crate) fn state(&self) -> PublicationState {
        Decision::state(self.decision.remaining.load(Ordering::SeqCst))
    }

    /// A callback safety vote observed by the existing owner pump; it invokes no waker.
    #[must_use]
    pub fn without_notifications(mut self) -> Self {
        self.notify = false;
        self
    }
}

impl Drop for Participant {
    fn drop(&mut self) {
        self.abort();
    }
}
