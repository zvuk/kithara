use std::{
    future::Future,
    mem,
    ops::Deref,
    pin::Pin,
    task::{Context, Poll, Waker},
};

pub use error::{RecvError, SendError};

/// Watch channel error types.
pub mod error {
    pub use super::super::errors::{RecvError, SendError};
}

use crate::sync::{Arc, Mutex, RwLock, RwLockReadGuard};

struct Meta {
    closed: bool,
    closed_waiters: Vec<(u64, Waker)>,
    next_waiter_id: u64,
    receivers: usize,
    senders: usize,
    version: u64,
    waiters: Vec<(u64, Waker)>,
}

struct Shared<T> {
    /// Lock order: always acquire `value` BEFORE `meta` whenever both are held.
    value: RwLock<T>,
    meta: Mutex<Meta>,
}

fn wake_all(waiters: Vec<(u64, Waker)>) {
    for (_, waker) in waiters {
        waker.wake();
    }
}

/// Creates a watch channel initialized with `init`.
#[must_use]
pub fn channel<T>(init: T) -> (Sender<T>, Receiver<T>) {
    let shared = Arc::new(Shared {
        value: RwLock::new(init),
        meta: Mutex::new(Meta {
            closed: false,
            closed_waiters: Vec::new(),
            next_waiter_id: 0,
            receivers: 1,
            senders: 1,
            version: 0,
            waiters: Vec::new(),
        }),
    });
    (
        Sender {
            shared: Arc::clone(&shared),
        },
        Receiver {
            pending_waiter: None,
            seen: 0,
            shared,
        },
    )
}

/// Sending half of a watch channel safe on browser main and worker threads.
pub struct Sender<T> {
    shared: Arc<Shared<T>>,
}

impl<T> Clone for Sender<T> {
    fn clone(&self) -> Self {
        self.shared.meta.lock().senders += 1;
        Self {
            shared: Arc::clone(&self.shared),
        }
    }
}

impl<T> Drop for Sender<T> {
    fn drop(&mut self) {
        let mut meta = self.shared.meta.lock();
        meta.senders -= 1;
        let waiters = if meta.senders == 0 {
            meta.closed = true;
            mem::take(&mut meta.waiters)
        } else {
            Vec::new()
        };
        drop(meta);
        wake_all(waiters);
    }
}

impl<T> Sender<T> {
    /// Borrows the current watched value.
    #[must_use]
    pub fn borrow(&self) -> Ref<'_, T> {
        Ref {
            guard: self.shared.value.read(),
        }
    }

    /// Resolves once all receivers have dropped.
    pub fn closed(&self) -> impl Future<Output = ()> + '_ {
        Closed {
            pending: None,
            shared: &self.shared,
        }
    }

    /// Returns the number of live receivers.
    #[must_use]
    pub fn receiver_count(&self) -> usize {
        self.shared.meta.lock().receivers
    }

    /// Replaces the watched value and wakes all waiting receivers.
    ///
    /// # Errors
    ///
    /// Returns [`SendError`] carrying `value` when no receivers remain.
    pub fn send(&self, value: T) -> Result<(), SendError<T>> {
        let mut guard = self.shared.value.write();
        let mut meta = self.shared.meta.lock();
        if meta.receivers == 0 {
            drop(meta);
            drop(guard);
            return Err(SendError(value));
        }
        *guard = value;
        meta.version += 1;
        let waiters = mem::take(&mut meta.waiters);
        drop(meta);
        drop(guard);
        wake_all(waiters);
        Ok(())
    }

    /// Unconditionally replaces the watched value, wakes receivers, and returns the previous one.
    pub fn send_replace(&self, value: T) -> T {
        let mut guard = self.shared.value.write();
        let previous = mem::replace(&mut *guard, value);
        let mut meta = self.shared.meta.lock();
        meta.version += 1;
        let waiters = mem::take(&mut meta.waiters);
        drop(meta);
        drop(guard);
        wake_all(waiters);
        previous
    }

    /// Creates a new receiver initialized at the current version.
    #[must_use]
    pub fn subscribe(&self) -> Receiver<T> {
        let mut meta = self.shared.meta.lock();
        meta.receivers += 1;
        let seen = meta.version;
        drop(meta);
        Receiver {
            pending_waiter: None,
            seen,
            shared: Arc::clone(&self.shared),
        }
    }
}

/// Shared read borrow of the watched value.
pub struct Ref<'a, T> {
    guard: RwLockReadGuard<'a, T>,
}

impl<T> Deref for Ref<'_, T> {
    type Target = T;

    fn deref(&self) -> &T {
        &self.guard
    }
}

/// Receiving half of a watch channel safe on browser main and worker threads.
pub struct Receiver<T> {
    pending_waiter: Option<u64>,
    seen: u64,
    shared: Arc<Shared<T>>,
}

impl<T> Clone for Receiver<T> {
    fn clone(&self) -> Self {
        self.shared.meta.lock().receivers += 1;
        Self {
            pending_waiter: None,
            seen: self.seen,
            shared: Arc::clone(&self.shared),
        }
    }
}

impl<T> Drop for Receiver<T> {
    fn drop(&mut self) {
        let mut meta = self.shared.meta.lock();
        if let Some(waiter_id) = self.pending_waiter.take() {
            meta.waiters.retain(|(id, _)| *id != waiter_id);
        }
        meta.receivers -= 1;
        let waiters = if meta.receivers == 0 {
            mem::take(&mut meta.closed_waiters)
        } else {
            Vec::new()
        };
        drop(meta);
        wake_all(waiters);
    }
}

impl<T> Receiver<T> {
    /// Borrows the current value without marking it as seen.
    #[must_use]
    pub fn borrow(&self) -> Ref<'_, T> {
        Ref {
            guard: self.shared.value.read(),
        }
    }

    /// Borrows the current value and marks it as seen by this receiver.
    #[must_use]
    pub fn borrow_and_update(&mut self) -> Ref<'_, T> {
        let guard = self.shared.value.read();
        self.seen = self.shared.meta.lock().version;
        Ref { guard }
    }

    /// Awaits a newer value version than the last seen one.
    pub fn changed(&mut self) -> Changed<'_, T> {
        Changed {
            pending: &mut self.pending_waiter,
            seen: &mut self.seen,
            shared: &self.shared,
        }
    }

    /// Reports whether an unseen value is currently available.
    ///
    /// # Errors
    ///
    /// Returns [`RecvError`] when all senders have dropped.
    pub fn has_changed(&self) -> Result<bool, RecvError> {
        let meta = self.shared.meta.lock();
        if meta.closed {
            return Err(RecvError);
        }
        Ok(meta.version > self.seen)
    }

    /// Marks the current value as seen without returning a borrow guard.
    pub fn mark_unchanged(&mut self) {
        self.seen = self.shared.meta.lock().version;
    }

    /// Awaits a value satisfying `predicate` and returns a borrow of it.
    ///
    /// # Errors
    ///
    /// Returns [`RecvError`] if all senders drop before `predicate` returns `true`.
    pub async fn wait_for<F>(&mut self, mut predicate: F) -> Result<Ref<'_, T>, RecvError>
    where
        F: FnMut(&T) -> bool,
    {
        let shared = &*self.shared;
        let seen = &mut self.seen;
        let pending = &mut self.pending_waiter;
        loop {
            let guard = shared.value.read();
            *seen = shared.meta.lock().version;
            if predicate(&guard) {
                return Ok(Ref { guard });
            }
            drop(guard);
            Changed {
                pending,
                seen,
                shared,
            }
            .await?;
        }
    }
}

fn clear_pending(waiters: &mut Vec<(u64, Waker)>, pending: &mut Option<u64>) {
    if let Some(waiter_id) = pending.take() {
        waiters.retain(|(id, _)| *id != waiter_id);
    }
}

fn park_waiter(
    meta: &mut Meta,
    pending: &mut Option<u64>,
    waker: &Waker,
    select: fn(&mut Meta) -> &mut Vec<(u64, Waker)>,
) {
    meta.next_waiter_id += 1;
    let waiter_id = meta.next_waiter_id;
    select(meta).push((waiter_id, waker.clone()));
    *pending = Some(waiter_id);
}

fn cancel_waiter<T>(
    shared: &Shared<T>,
    pending: &mut Option<u64>,
    select: fn(&mut Meta) -> &mut Vec<(u64, Waker)>,
) {
    if let Some(waiter_id) = pending.take() {
        select(&mut shared.meta.lock()).retain(|(id, _)| *id != waiter_id);
    }
}

/// Future returned by [`Receiver::changed`].
pub struct Changed<'a, T> {
    pending: &'a mut Option<u64>,
    seen: &'a mut u64,
    shared: &'a Shared<T>,
}

impl<T> Future for Changed<'_, T> {
    type Output = Result<(), RecvError>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        let mut meta = this.shared.meta.lock();
        clear_pending(&mut meta.waiters, this.pending);
        if meta.version > *this.seen {
            *this.seen = meta.version;
            drop(meta);
            return Poll::Ready(Ok(()));
        }
        if meta.closed {
            drop(meta);
            return Poll::Ready(Err(RecvError));
        }
        park_waiter(&mut meta, this.pending, cx.waker(), |m| &mut m.waiters);
        drop(meta);
        Poll::Pending
    }
}

impl<T> Drop for Changed<'_, T> {
    fn drop(&mut self) {
        cancel_waiter(self.shared, self.pending, |m| &mut m.waiters);
    }
}

struct Closed<'a, T> {
    pending: Option<u64>,
    shared: &'a Shared<T>,
}

impl<T> Future for Closed<'_, T> {
    type Output = ();

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        let this = self.get_mut();
        let mut meta = this.shared.meta.lock();
        clear_pending(&mut meta.closed_waiters, &mut this.pending);
        if meta.receivers == 0 {
            drop(meta);
            return Poll::Ready(());
        }
        park_waiter(&mut meta, &mut this.pending, cx.waker(), |m| {
            &mut m.closed_waiters
        });
        drop(meta);
        Poll::Pending
    }
}

impl<T> Drop for Closed<'_, T> {
    fn drop(&mut self) {
        cancel_waiter(self.shared, &mut self.pending, |m| &mut m.closed_waiters);
    }
}
