use std::{
    collections::VecDeque,
    fmt,
    future::Future,
    mem,
    pin::Pin,
    sync::atomic::{AtomicU8, Ordering},
    task::{Context, Poll, Waker},
};

use super::{Arc, Mutex};

mod consts {
    pub(super) const WAITING: u8 = 0;
    pub(super) const GRANTED_PERMIT: u8 = 1;
    pub(super) const GRANTED_BROADCAST: u8 = 2;
}

struct Waiter {
    state: Arc<AtomicU8>,
    waker: Waker,
}

#[derive(Default)]
struct Inner {
    generation: u64,
    permit: bool,
    waiters: VecDeque<Waiter>,
}

/// Async task notification primitive safe on both browser main and worker threads.
#[derive(Default)]
pub struct Notify {
    inner: Mutex<Inner>,
}

impl Notify {
    /// Creates a new `Notify` with no stored permit or waiting tasks.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            inner: Mutex::new(Inner {
                generation: 0,
                permit: false,
                waiters: VecDeque::new(),
            }),
        }
    }

    /// Returns a future that completes when notified by [`Notify::notify_one`]
    /// or [`Notify::notify_waiters`].
    pub fn notified(&self) -> Notified<'_> {
        let generation = self.inner.lock().generation;
        Notified {
            notify: self,
            state: NotifiedState::Init(generation),
        }
    }

    /// Wakes the oldest waiting task, or stores one permit if none is parked.
    pub fn notify_one(&self) {
        let mut inner = self.inner.lock();
        let waiter = inner.waiters.pop_front();
        match &waiter {
            Some(waiter) => waiter
                .state
                .store(consts::GRANTED_PERMIT, Ordering::Release),
            None => inner.permit = true,
        }
        drop(inner);
        if let Some(waiter) = waiter {
            waiter.waker.wake();
        }
    }

    /// Completes all notification futures created before this call without storing a permit.
    pub fn notify_waiters(&self) {
        let mut inner = self.inner.lock();
        inner.generation = inner.generation.wrapping_add(1);
        let waiters: Vec<Waiter> = inner.waiters.drain(..).collect();
        for waiter in &waiters {
            waiter
                .state
                .store(consts::GRANTED_BROADCAST, Ordering::Release);
        }
        drop(inner);
        for waiter in waiters {
            waiter.waker.wake();
        }
    }
}

impl fmt::Debug for Notify {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Notify").finish_non_exhaustive()
    }
}

enum NotifiedState {
    Init(u64),
    Waiting(Arc<AtomicU8>),
    Done,
}

/// Future returned by [`Notify::notified`].
pub struct Notified<'a> {
    notify: &'a Notify,
    state: NotifiedState,
}

impl Future for Notified<'_> {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        let generation = match &self.state {
            NotifiedState::Done => return Poll::Ready(()),
            NotifiedState::Waiting(grant) => {
                if grant.load(Ordering::Acquire) != consts::WAITING {
                    self.state = NotifiedState::Done;
                    return Poll::Ready(());
                }
                let mut inner = self.notify.inner.lock();
                if grant.load(Ordering::Acquire) != consts::WAITING {
                    drop(inner);
                    self.state = NotifiedState::Done;
                    return Poll::Ready(());
                }
                if let Some(waiter) = inner
                    .waiters
                    .iter_mut()
                    .find(|w| Arc::ptr_eq(&w.state, grant))
                    && !waiter.waker.will_wake(cx.waker())
                {
                    waiter.waker = cx.waker().clone();
                }
                drop(inner);
                return Poll::Pending;
            }
            NotifiedState::Init(generation) => *generation,
        };

        let mut inner = self.notify.inner.lock();
        if inner.generation != generation {
            drop(inner);
            self.state = NotifiedState::Done;
            return Poll::Ready(());
        }
        if inner.permit {
            inner.permit = false;
            drop(inner);
            self.state = NotifiedState::Done;
            return Poll::Ready(());
        }
        let grant = Arc::new(AtomicU8::new(consts::WAITING));
        inner.waiters.push_back(Waiter {
            state: Arc::clone(&grant),
            waker: cx.waker().clone(),
        });
        drop(inner);
        self.state = NotifiedState::Waiting(grant);
        Poll::Pending
    }
}

impl Drop for Notified<'_> {
    fn drop(&mut self) {
        if let NotifiedState::Waiting(grant) = mem::replace(&mut self.state, NotifiedState::Done) {
            let mut inner = self.notify.inner.lock();
            let before = inner.waiters.len();
            inner.waiters.retain(|w| !Arc::ptr_eq(&w.state, &grant));
            let removed_earlier = inner.waiters.len() == before;
            if removed_earlier && grant.load(Ordering::Acquire) == consts::GRANTED_PERMIT {
                if let Some(next) = inner.waiters.pop_front() {
                    next.state.store(consts::GRANTED_PERMIT, Ordering::Release);
                    drop(inner);
                    next.waker.wake();
                } else {
                    inner.permit = true;
                }
            }
        }
    }
}
