use std::{
    collections::VecDeque,
    future::Future,
    pin::Pin,
    task::{Context, Poll, Waker},
};

use crate::sync::{Arc, Mutex};

/// Error returned when acquiring a closed semaphore.
#[derive(Debug, Clone, Copy, derive_more::Display, PartialEq, Eq, derive_more::Error)]
#[display("semaphore closed")]
#[error(ignore)]
pub struct AcquireError;

struct Inner {
    next_waiter_id: u64,
    permits: usize,
    waiters: VecDeque<(u64, Waker)>,
}

/// Counting semaphore safe on both browser main and worker threads.
pub struct Semaphore {
    inner: Mutex<Inner>,
}

impl Semaphore {
    /// Creates a new semaphore with `permits` initial permits.
    #[must_use]
    pub const fn new(permits: usize) -> Self {
        Self {
            inner: Mutex::new(Inner {
                next_waiter_id: 0,
                permits,
                waiters: VecDeque::new(),
            }),
        }
    }

    /// Acquires a permit bound to the `Arc`, awaiting one if none is free.
    pub fn acquire_owned(self: Arc<Self>) -> AcquireOwned {
        AcquireOwned {
            pending: None,
            sem: self,
        }
    }

    fn release(&self) {
        let mut inner = self.inner.lock();
        inner.permits += 1;
        let waiter = inner.waiters.pop_front().map(|(_, w)| w);
        drop(inner);
        if let Some(waker) = waiter {
            waker.wake();
        }
    }
}

/// Owned semaphore permit that returns its slot on drop.
pub struct OwnedSemaphorePermit {
    sem: Arc<Semaphore>,
}

impl Drop for OwnedSemaphorePermit {
    fn drop(&mut self) {
        self.sem.release();
    }
}

/// Future returned by [`Semaphore::acquire_owned`].
pub struct AcquireOwned {
    pending: Option<u64>,
    sem: Arc<Semaphore>,
}

impl Unpin for AcquireOwned {}

impl Future for AcquireOwned {
    type Output = Result<OwnedSemaphorePermit, AcquireError>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        let mut inner = this.sem.inner.lock();
        if let Some(waiter_id) = this.pending.take() {
            inner.waiters.retain(|(id, _)| *id != waiter_id);
        }
        if inner.permits > 0 {
            inner.permits -= 1;
            drop(inner);
            return Poll::Ready(Ok(OwnedSemaphorePermit {
                sem: Arc::clone(&this.sem),
            }));
        }
        inner.next_waiter_id += 1;
        let waiter_id = inner.next_waiter_id;
        inner.waiters.push_back((waiter_id, cx.waker().clone()));
        this.pending = Some(waiter_id);
        drop(inner);
        Poll::Pending
    }
}

impl Drop for AcquireOwned {
    fn drop(&mut self) {
        if let Some(waiter_id) = self.pending.take() {
            let mut inner = self.sem.inner.lock();
            let before = inner.waiters.len();
            inner.waiters.retain(|(id, _)| *id != waiter_id);
            let popped_earlier = inner.waiters.len() == before;
            let forward = if popped_earlier && inner.permits > 0 {
                inner.waiters.pop_front().map(|(_, w)| w)
            } else {
                None
            };
            drop(inner);
            if let Some(waker) = forward {
                waker.wake();
            }
        }
    }
}
