use std::{
    collections::VecDeque,
    future::Future,
    mem,
    pin::Pin,
    task::{Context, Poll, Waker},
};

pub use super::{
    backend::sync::mpsc::error::{self, SendError, TryRecvError, TrySendError},
    unbounded::UnboundedSender,
};
use crate::sync::{Arc, Mutex};

pub(super) struct Inner<T> {
    data_waiter: Option<(u64, Waker)>,
    next_waiter_id: u64,
    queue: VecDeque<T>,
    receiver_alive: bool,
    senders: usize,
    space_waiters: VecDeque<(u64, Waker)>,
}

pub(super) struct Shared<T> {
    capacity: Option<usize>,
    inner: Mutex<Inner<T>>,
}

impl<T> Shared<T> {
    fn new(capacity: Option<usize>) -> Arc<Self> {
        Arc::new(Self {
            capacity,
            inner: Mutex::new(Inner {
                data_waiter: None,
                next_waiter_id: 0,
                queue: VecDeque::new(),
                receiver_alive: true,
                senders: 1,
                space_waiters: VecDeque::new(),
            }),
        })
    }

    pub(super) fn add_sender(&self) {
        self.inner.lock().senders += 1;
    }
}

/// Creates a bounded channel with backpressure at `capacity.max(1)` items.
#[must_use]
pub fn channel<T>(capacity: usize) -> (Sender<T>, Receiver<T>) {
    let cap = capacity.max(1);
    let shared = Shared::new(Some(cap));
    (
        Sender {
            capacity: cap,
            shared: Arc::clone(&shared),
        },
        Receiver(ReceiverCore {
            pending_waiter: None,
            shared,
        }),
    )
}

/// Creates an unbounded channel whose sends never await capacity.
#[must_use]
pub fn unbounded_channel<T>() -> (UnboundedSender<T>, UnboundedReceiver<T>) {
    let shared = Shared::new(None);
    (
        UnboundedSender {
            shared: Arc::clone(&shared),
        },
        UnboundedReceiver(ReceiverCore {
            pending_waiter: None,
            shared,
        }),
    )
}

pub(super) fn push_unbounded<T>(shared: &Shared<T>, value: T) -> Result<(), SendError<T>> {
    let mut inner = shared.inner.lock();
    if !inner.receiver_alive {
        drop(inner);
        return Err(SendError(value));
    }
    inner.queue.push_back(value);
    let waker = inner.data_waiter.take().map(|(_, w)| w);
    drop(inner);
    if let Some(waker) = waker {
        waker.wake();
    }
    Ok(())
}

pub(super) fn drop_sender<T>(shared: &Shared<T>) {
    let mut inner = shared.inner.lock();
    inner.senders -= 1;
    let waker = if inner.senders == 0 {
        inner.data_waiter.take().map(|(_, w)| w)
    } else {
        None
    };
    drop(inner);
    if let Some(waker) = waker {
        waker.wake();
    }
}

fn pop_space_waker<T>(shared: &Shared<T>, inner: &mut Inner<T>) -> Option<Waker> {
    shared
        .capacity
        .is_some()
        .then(|| inner.space_waiters.pop_front().map(|(_, w)| w))
        .flatten()
}

/// Bounded sender half safe on browser main and worker threads.
pub struct Sender<T> {
    capacity: usize,
    shared: Arc<Shared<T>>,
}

impl<T> Clone for Sender<T> {
    fn clone(&self) -> Self {
        self.shared.add_sender();
        Self {
            capacity: self.capacity,
            shared: Arc::clone(&self.shared),
        }
    }
}

impl<T> Drop for Sender<T> {
    fn drop(&mut self) {
        drop_sender(&self.shared);
    }
}

impl<T> Sender<T> {
    /// Sends `value`, awaiting capacity when the channel buffer is full.
    ///
    /// # Errors
    ///
    /// Returns [`SendError`] carrying `value` if the receiver dropped.
    pub fn send(&self, value: T) -> impl Future<Output = Result<(), SendError<T>>> + Unpin + '_ {
        SendFuture {
            pending_waiter: None,
            shared: &self.shared,
            value: Some(value),
        }
    }

    /// Attempts to send `value` without awaiting capacity.
    ///
    /// # Errors
    ///
    /// Returns [`TrySendError::Full`] if full or [`TrySendError::Closed`] if the receiver dropped.
    pub fn try_send(&self, value: T) -> Result<(), TrySendError<T>> {
        let mut inner = self.shared.inner.lock();
        if !inner.receiver_alive {
            drop(inner);
            return Err(TrySendError::Closed(value));
        }
        if inner.queue.len() >= self.capacity {
            drop(inner);
            return Err(TrySendError::Full(value));
        }
        inner.queue.push_back(value);
        let waker = inner.data_waiter.take().map(|(_, w)| w);
        drop(inner);
        if let Some(waker) = waker {
            waker.wake();
        }
        Ok(())
    }
}

struct SendFuture<'a, T> {
    pending_waiter: Option<u64>,
    shared: &'a Shared<T>,
    value: Option<T>,
}

impl<T> Unpin for SendFuture<'_, T> {}

impl<T> Future for SendFuture<'_, T> {
    type Output = Result<(), SendError<T>>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        let mut inner = this.shared.inner.lock();
        if let Some(waiter_id) = this.pending_waiter.take() {
            inner.space_waiters.retain(|(id, _)| *id != waiter_id);
        }
        if !inner.receiver_alive {
            drop(inner);
            return Poll::Ready(
                this.value
                    .take()
                    .map_or_else(|| Ok(()), |value| Err(SendError(value))),
            );
        }
        let cap = this.shared.capacity.unwrap_or(usize::MAX);
        if inner.queue.len() < cap {
            if let Some(value) = this.value.take() {
                inner.queue.push_back(value);
            }
            let waker = inner.data_waiter.take().map(|(_, w)| w);
            drop(inner);
            if let Some(waker) = waker {
                waker.wake();
            }
            return Poll::Ready(Ok(()));
        }
        inner.next_waiter_id += 1;
        let waiter_id = inner.next_waiter_id;
        inner
            .space_waiters
            .push_back((waiter_id, cx.waker().clone()));
        this.pending_waiter = Some(waiter_id);
        drop(inner);
        Poll::Pending
    }
}

impl<T> Drop for SendFuture<'_, T> {
    fn drop(&mut self) {
        if let Some(waiter_id) = self.pending_waiter.take() {
            let mut inner = self.shared.inner.lock();
            let before = inner.space_waiters.len();
            inner.space_waiters.retain(|(id, _)| *id != waiter_id);
            let removed_earlier = inner.space_waiters.len() == before;
            let cap = self.shared.capacity.unwrap_or(usize::MAX);
            let forward = if removed_earlier
                && self.value.is_some()
                && inner.receiver_alive
                && inner.queue.len() < cap
            {
                inner.space_waiters.pop_front().map(|(_, w)| w)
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

struct ReceiverCore<T> {
    pending_waiter: Option<u64>,
    shared: Arc<Shared<T>>,
}

impl<T> ReceiverCore<T> {
    fn poll_recv(&mut self, cx: &mut Context<'_>) -> Poll<Option<T>> {
        let mut inner = self.shared.inner.lock();
        if let Some(waiter_id) = self.pending_waiter.take()
            && inner
                .data_waiter
                .as_ref()
                .is_some_and(|(id, _)| *id == waiter_id)
        {
            inner.data_waiter = None;
        }
        if let Some(value) = inner.queue.pop_front() {
            let waker = pop_space_waker(&self.shared, &mut inner);
            drop(inner);
            if let Some(waker) = waker {
                waker.wake();
            }
            return Poll::Ready(Some(value));
        }
        if inner.senders == 0 {
            drop(inner);
            return Poll::Ready(None);
        }
        inner.next_waiter_id += 1;
        let waiter_id = inner.next_waiter_id;
        inner.data_waiter = Some((waiter_id, cx.waker().clone()));
        self.pending_waiter = Some(waiter_id);
        drop(inner);
        Poll::Pending
    }

    fn try_recv(&mut self) -> Result<T, TryRecvError> {
        let mut inner = self.shared.inner.lock();
        match inner.queue.pop_front() {
            Some(value) => {
                let waker = pop_space_waker(&self.shared, &mut inner);
                drop(inner);
                if let Some(waker) = waker {
                    waker.wake();
                }
                Ok(value)
            }
            None if inner.senders == 0 => {
                drop(inner);
                Err(TryRecvError::Disconnected)
            }
            None => {
                drop(inner);
                Err(TryRecvError::Empty)
            }
        }
    }
}

impl<T> Drop for ReceiverCore<T> {
    fn drop(&mut self) {
        let mut inner = self.shared.inner.lock();
        inner.receiver_alive = false;
        inner.data_waiter = None;
        self.pending_waiter = None;
        let waiters = mem::take(&mut inner.space_waiters);
        drop(inner);
        for (_, waker) in waiters {
            waker.wake();
        }
    }
}

/// Receiving half of a bounded channel safe on main and worker threads.
pub struct Receiver<T>(ReceiverCore<T>);

impl<T> Receiver<T> {
    delegate::delegate! {
        to self.0 {
            /// Polls for the next queued item, returning `None` when closed and drained.
            pub fn poll_recv(&mut self, cx: &mut Context<'_>) -> Poll<Option<T>>;
            /// Attempts to receive without awaiting.
            ///
            /// # Errors
            ///
            /// Returns [`TryRecvError::Empty`] or [`TryRecvError::Disconnected`].
            pub fn try_recv(&mut self) -> Result<T, TryRecvError>;
        }
    }

    /// Awaits the next item until all senders drop and the buffer is drained.
    pub fn recv(&mut self) -> impl Future<Output = Option<T>> + '_ {
        RecvFuture { core: &mut self.0 }
    }
}

/// Receiving half of an unbounded channel safe on main and worker threads.
pub struct UnboundedReceiver<T>(ReceiverCore<T>);

impl<T> UnboundedReceiver<T> {
    delegate::delegate! {
        to self.0 {
            /// Polls for the next queued item, returning `None` when closed and drained.
            pub fn poll_recv(&mut self, cx: &mut Context<'_>) -> Poll<Option<T>>;
            /// Attempts to receive without awaiting.
            ///
            /// # Errors
            ///
            /// Returns [`TryRecvError::Empty`] or [`TryRecvError::Disconnected`].
            pub fn try_recv(&mut self) -> Result<T, TryRecvError>;
        }
    }

    /// Awaits the next item until all senders drop and the buffer is drained.
    pub fn recv(&mut self) -> impl Future<Output = Option<T>> + '_ {
        RecvFuture { core: &mut self.0 }
    }
}

struct RecvFuture<'a, T> {
    core: &'a mut ReceiverCore<T>,
}

impl<T> Future for RecvFuture<'_, T> {
    type Output = Option<T>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        self.get_mut().core.poll_recv(cx)
    }
}

impl<T> Drop for RecvFuture<'_, T> {
    fn drop(&mut self) {
        if let Some(waiter_id) = self.core.pending_waiter.take() {
            let mut inner = self.core.shared.inner.lock();
            if inner
                .data_waiter
                .as_ref()
                .is_some_and(|(id, _)| *id == waiter_id)
            {
                inner.data_waiter = None;
            }
        }
    }
}
