use std::{
    collections::VecDeque,
    future::Future,
    mem,
    pin::Pin,
    task::{Context, Poll, Waker},
};

pub use error::{RecvError, SendError, TryRecvError};

use crate::sync::{Arc, Mutex};

/// Broadcast error types matching `tokio::sync::broadcast::error`.
pub mod error {
    /// Failure of an awaited [`super::Receiver::recv`].
    #[derive(Debug, Clone, Copy, derive_more::Display, PartialEq, Eq, derive_more::Error)]
    #[error(ignore)]
    pub enum RecvError {
        /// All senders dropped and all retained messages were read.
        #[display("channel closed")]
        Closed,
        /// This receiver fell behind by `_0` messages; recoverable on next read.
        #[display("channel lagged by {_0}")]
        Lagged(u64),
    }

    /// Failure of [`super::Receiver::try_recv`].
    #[derive(Debug, Clone, Copy, derive_more::Display, PartialEq, Eq, derive_more::Error)]
    #[error(ignore)]
    pub enum TryRecvError {
        /// No unread message is buffered and at least one sender remains live.
        #[display("channel empty")]
        Empty,
        /// All senders dropped and all retained messages were read.
        #[display("channel closed")]
        Closed,
        /// This receiver fell behind by `_0` messages; recoverable on next read.
        #[display("channel lagged by {_0}")]
        Lagged(u64),
    }

    /// Returned by [`super::Sender::send`] when no live receivers exist.
    #[derive(derive_more::Debug, derive_more::Display, derive_more::Error)]
    #[debug("SendError(..)")]
    #[display("sending on a channel with no receivers")]
    #[error(ignore)]
    pub struct SendError<T>(pub T);
}

struct Inner<T> {
    base: u64,
    buffer: VecDeque<T>,
    capacity: usize,
    next_waiter_id: u64,
    receivers: usize,
    senders: usize,
    waiters: Vec<(u64, Waker)>,
}

struct Shared<T> {
    inner: Mutex<Inner<T>>,
}

/// Creates a bounded broadcast channel retaining at least `capacity.max(1)` items.
#[must_use]
pub fn channel<T: Clone>(capacity: usize) -> (Sender<T>, Receiver<T>) {
    let cap = capacity.max(1);
    let shared = Arc::new(Shared {
        inner: Mutex::new(Inner {
            base: 0,
            buffer: VecDeque::with_capacity(cap),
            capacity: cap,
            next_waiter_id: 0,
            receivers: 1,
            senders: 1,
            waiters: Vec::new(),
        }),
    });
    (
        Sender {
            shared: Arc::clone(&shared),
        },
        Receiver {
            next: 0,
            pending_waiter: None,
            shared,
        },
    )
}

/// Broadcast sender half safe on both browser main and worker threads.
pub struct Sender<T> {
    shared: Arc<Shared<T>>,
}

impl<T> Clone for Sender<T> {
    fn clone(&self) -> Self {
        self.shared.inner.lock().senders += 1;
        Self {
            shared: Arc::clone(&self.shared),
        }
    }
}

impl<T> Drop for Sender<T> {
    fn drop(&mut self) {
        let mut inner = self.shared.inner.lock();
        inner.senders -= 1;
        let waiters = if inner.senders == 0 {
            mem::take(&mut inner.waiters)
        } else {
            Vec::new()
        };
        drop(inner);
        for (_, waker) in waiters {
            waker.wake();
        }
    }
}

impl<T> Sender<T> {
    /// Returns the number of live receivers.
    #[must_use]
    pub fn receiver_count(&self) -> usize {
        self.shared.inner.lock().receivers
    }

    /// Creates a new receiver subscribed to subsequent messages.
    #[must_use]
    pub fn subscribe(&self) -> Receiver<T> {
        let mut inner = self.shared.inner.lock();
        inner.receivers += 1;
        let next = inner.base + inner.buffer.len() as u64;
        drop(inner);
        Receiver {
            next,
            pending_waiter: None,
            shared: Arc::clone(&self.shared),
        }
    }
}

impl<T: Clone> Sender<T> {
    /// Broadcasts `value` to all live receivers and wakes parked awaiters.
    ///
    /// # Errors
    ///
    /// Returns [`SendError`] carrying `value` when no receivers remain.
    pub fn send(&self, value: T) -> Result<usize, SendError<T>> {
        let mut inner = self.shared.inner.lock();
        if inner.receivers == 0 {
            drop(inner);
            return Err(SendError(value));
        }
        let receivers = inner.receivers;
        if inner.buffer.len() == inner.capacity {
            let _ = inner.buffer.pop_front();
            inner.base += 1;
        }
        inner.buffer.push_back(value);
        let waiters = mem::take(&mut inner.waiters);
        drop(inner);
        for (_, waker) in waiters {
            waker.wake();
        }
        Ok(receivers)
    }
}

/// Broadcast receiver half safe on both browser main and worker threads.
pub struct Receiver<T> {
    next: u64,
    pending_waiter: Option<u64>,
    shared: Arc<Shared<T>>,
}

impl<T> Drop for Receiver<T> {
    fn drop(&mut self) {
        let mut inner = self.shared.inner.lock();
        if let Some(waiter_id) = self.pending_waiter.take() {
            inner.waiters.retain(|(id, _)| *id != waiter_id);
        }
        inner.receivers -= 1;
        if inner.receivers == 0 {
            inner.base += inner.buffer.len() as u64;
            inner.buffer.clear();
        }
    }
}

fn pop_next<T: Clone>(inner: &mut Inner<T>, next: &mut u64) -> Result<T, TryRecvError> {
    if *next < inner.base {
        let skipped = inner.base - *next;
        *next = inner.base;
        return Err(TryRecvError::Lagged(skipped));
    }
    let offset = usize::try_from(*next - inner.base).unwrap_or(usize::MAX);
    if let Some(item) = inner.buffer.get(offset) {
        *next += 1;
        return Ok(item.clone());
    }
    if inner.senders == 0 {
        Err(TryRecvError::Closed)
    } else {
        Err(TryRecvError::Empty)
    }
}

impl<T: Clone> Receiver<T> {
    /// Awaits the next broadcast message.
    pub fn recv(&mut self) -> Recv<'_, T> {
        Recv { rx: self }
    }

    /// Subscribes a new receiver starting after messages already sent.
    #[must_use]
    pub fn resubscribe(&self) -> Self {
        let mut inner = self.shared.inner.lock();
        inner.receivers += 1;
        let next = inner.base + inner.buffer.len() as u64;
        drop(inner);
        Self {
            next,
            pending_waiter: None,
            shared: Arc::clone(&self.shared),
        }
    }

    /// Attempts to receive the next message without awaiting.
    ///
    /// # Errors
    ///
    /// Returns [`TryRecvError::Empty`], [`TryRecvError::Lagged`], or
    /// [`TryRecvError::Closed`].
    pub fn try_recv(&mut self) -> Result<T, TryRecvError> {
        let mut inner = self.shared.inner.lock();
        pop_next(&mut inner, &mut self.next)
    }
}

/// Future returned by [`Receiver::recv`].
pub struct Recv<'a, T> {
    rx: &'a mut Receiver<T>,
}

impl<T: Clone> Future for Recv<'_, T> {
    type Output = Result<T, RecvError>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let rx = &mut *self.get_mut().rx;
        let mut inner = rx.shared.inner.lock();
        if let Some(waiter_id) = rx.pending_waiter.take() {
            inner.waiters.retain(|(id, _)| *id != waiter_id);
        }
        let outcome = pop_next(&mut inner, &mut rx.next);
        match outcome {
            Ok(value) => {
                drop(inner);
                Poll::Ready(Ok(value))
            }
            Err(TryRecvError::Lagged(n)) => {
                drop(inner);
                Poll::Ready(Err(RecvError::Lagged(n)))
            }
            Err(TryRecvError::Closed) => {
                drop(inner);
                Poll::Ready(Err(RecvError::Closed))
            }
            Err(TryRecvError::Empty) => {
                inner.next_waiter_id += 1;
                let waiter_id = inner.next_waiter_id;
                inner.waiters.push((waiter_id, cx.waker().clone()));
                rx.pending_waiter = Some(waiter_id);
                drop(inner);
                Poll::Pending
            }
        }
    }
}

impl<T> Drop for Recv<'_, T> {
    fn drop(&mut self) {
        if let Some(waiter_id) = self.rx.pending_waiter.take() {
            self.rx
                .shared
                .inner
                .lock()
                .waiters
                .retain(|(id, _)| *id != waiter_id);
        }
    }
}
