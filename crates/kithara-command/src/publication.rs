use std::{
    num::NonZeroUsize,
    sync::atomic::{AtomicUsize, Ordering},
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
/// Preparation and expiry must run on non-realtime executors.
/// Dropping the owner aborts an unpublished decision.
#[derive(Debug)]
pub struct Publication(Arc<Decision>);

/// Unique custody of one proposal's vote. Send it through [`crate::Sender::propose`].
/// Dropping an unsent participant aborts the whole unpublished decision.
#[derive(Debug, fieldwork::Fieldwork)]
#[fieldwork(opt_in, get)]
pub struct Participant {
    #[field(get(deref = false), vis = "pub(crate)")]
    decision: Arc<Decision>,
    #[field(get = is_prepared, vis = "pub(crate)")]
    prepared: bool,
}

/// Command owns this signal: a single CAS orders publication against expiry.
/// Sequential consistency orders readiness observation against wake registration
/// and publishes the final decision without waiting on an executor thread.
#[derive(Debug)]
pub(crate) struct Decision {
    remaining: AtomicUsize,
    ready: AtomicWaker,
}

impl Decision {
    const ABORTED: usize = usize::MAX - 1;
    const PUBLISHED: usize = usize::MAX;

    fn abort(&self) -> bool {
        let mut current = self.remaining.load(Ordering::SeqCst);
        while current < Self::ABORTED {
            match self.remaining.compare_exchange(
                current,
                Self::ABORTED,
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                Ok(_) => {
                    self.ready.wake();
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
            remaining: AtomicUsize::new(count.get()),
            ready: AtomicWaker::new(),
        });
        let participants = (0..count.get())
            .map(|_| Participant {
                decision: Arc::clone(&decision),
                prepared: false,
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

    /// Admission state, independent of the participants' applied receipts.
    #[must_use]
    pub fn state(&self) -> PublicationState {
        Decision::state(self.0.remaining.load(Ordering::SeqCst))
    }
}

impl Drop for Publication {
    fn drop(&mut self) {
        self.0.abort();
    }
}

impl Participant {
    pub(crate) fn abort(&self) -> bool {
        self.decision.abort()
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
                    if previous == 1 {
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
}

impl Drop for Participant {
    fn drop(&mut self) {
        self.abort();
    }
}
