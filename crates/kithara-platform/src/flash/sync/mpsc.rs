pub use std::sync::mpsc::{RecvError, RecvTimeoutError, SendError, TryRecvError};
use std::{
    collections::VecDeque,
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
};

use crate::{
    sync::{Arc, Condvar, Mutex},
    time::Instant,
};

struct QueueState<T> {
    items: VecDeque<T>,
    waiters: usize,
}

impl<T> Default for QueueState<T> {
    fn default() -> Self {
        Self {
            items: VecDeque::new(),
            waiters: 0,
        }
    }
}

struct Chan<T> {
    /// Cleared on `Receiver` drop so a later `send` reports `SendError`.
    receiver_alive: AtomicBool,
    /// Live `Sender` count. Reaching 0 means "disconnected": a blocked
    /// `recv` returns [`RecvError`], `try_recv` returns `Disconnected`.
    senders: AtomicUsize,
    cv: Condvar,
    queue: Mutex<QueueState<T>>,
}

pub struct Sender<T>(Arc<Chan<T>>);
pub struct Receiver<T>(Arc<Chan<T>>);

/// Create a new unbounded channel.
#[must_use]
pub fn channel<T>() -> (Sender<T>, Receiver<T>) {
    let chan = Arc::new(Chan {
        queue: Mutex::default(),
        cv: Condvar::default(),
        senders: AtomicUsize::new(1),
        receiver_alive: AtomicBool::new(true),
    });
    (Sender(Arc::clone(&chan)), Receiver(chan))
}

impl<T> Sender<T> {
    /// Send a value synchronously.
    ///
    /// # Errors
    ///
    /// Returns [`SendError`] if the receiver has been dropped.
    ///
    /// Notifies after releasing the queue lock; since a receiver always registers its wait and
    /// bumps `waiters` under that lock before parking, a zero count guarantees no receiver is
    /// parked.
    pub fn send(&self, value: T) -> Result<(), SendError<T>> {
        let mut queue = self.0.queue.lock();
        if !self.0.receiver_alive.load(Ordering::Acquire) {
            return Err(SendError(value));
        }
        queue.items.push_back(value);
        let has_waiter = queue.waiters > 0;
        drop(queue);
        if has_waiter {
            self.0.cv.notify_one();
        }
        Ok(())
    }
}

impl<T> Clone for Sender<T> {
    fn clone(&self) -> Self {
        self.0.senders.fetch_add(1, Ordering::AcqRel);
        Self(Arc::clone(&self.0))
    }
}

impl<T> Drop for Sender<T> {
    /// Disconnect wakes registered receivers. A queued value has already
    /// notified the sole waiter, so it needs no second wake.
    fn drop(&mut self) {
        if self.0.senders.fetch_sub(1, Ordering::AcqRel) == 1 {
            let guard = self.0.queue.lock();
            let notify = guard.waiters > 1 || (guard.waiters == 1 && guard.items.is_empty());
            drop(guard);
            if notify {
                self.0.cv.notify_all();
            }
        }
    }
}

enum RecvFail {
    Disconnected,
    Timeout,
}

impl<T> Receiver<T> {
    /// Block until a value arrives.
    ///
    /// The `no_block` detector hears this at the call and not at the park: a
    /// message already queued returns without ever waiting, and a detector
    /// that only saw the wait would judge the same code differently from one
    /// run to the next.
    ///
    /// # Errors
    ///
    /// Returns [`RecvError`] if all senders have been dropped.
    #[track_caller]
    pub fn recv(&self) -> Result<T, RecvError> {
        self.recv_wait("mpsc::recv", None).map_err(|_| RecvError)
    }

    /// Block until a value arrives or `deadline` elapses.
    ///
    /// # Errors
    ///
    /// Returns [`RecvTimeoutError::Timeout`] when no value arrives before
    /// `deadline`, or [`RecvTimeoutError::Disconnected`] if all senders are
    /// dropped.
    ///
    /// Reaches the `no_block` detector at the call, like [`Self::recv`].
    #[track_caller]
    pub fn recv_timeout(&self, deadline: Instant) -> Result<T, RecvTimeoutError> {
        match self.recv_wait("mpsc::recv_timeout", Some(deadline)) {
            Ok(v) => Ok(v),
            Err(RecvFail::Disconnected) => Err(RecvTimeoutError::Disconnected),
            Err(RecvFail::Timeout) => Err(RecvTimeoutError::Timeout),
        }
    }

    /// Shared receive loop for [`Self::recv`] and [`Self::recv_timeout`].
    #[track_caller]
    fn recv_wait(&self, label: &'static str, deadline: Option<Instant>) -> Result<T, RecvFail> {
        crate::no_block::forbid(label);
        let deadline = deadline.map(|deadline| {
            let remaining = deadline.saturating_duration_since(Instant::now());
            self.0.cv.instant() + remaining
        });
        let mut q = self.0.queue.lock();
        loop {
            if let Some(v) = q.items.pop_front() {
                return Ok(v);
            }
            if self.0.senders.load(Ordering::Acquire) == 0 {
                return Err(RecvFail::Disconnected);
            }
            if let Some(deadline) = deadline
                && self.0.cv.instant() >= deadline
            {
                return Err(RecvFail::Timeout);
            }
            q.waiters += 1;
            q = match deadline {
                Some(deadline) => self.0.cv.wait_timeout(q, deadline),
                None => self.0.cv.wait(q),
            };
            q.waiters = q.waiters.saturating_sub(1);
        }
    }

    /// Try to receive without blocking.
    ///
    /// # Errors
    ///
    /// Returns [`TryRecvError`] if no value is available or senders are dropped.
    pub fn try_recv(&self) -> Result<T, TryRecvError> {
        let mut q = self.0.queue.lock();
        match q.items.pop_front() {
            Some(v) => Ok(v),
            None if self.0.senders.load(Ordering::Acquire) == 0 => Err(TryRecvError::Disconnected),
            None => Err(TryRecvError::Empty),
        }
    }

    delegate::delegate! {
        to self {
            /// Iterate over received values, blocking until all senders disconnect.
            #[expr(std::iter::from_fn(move || $.ok()))]
            #[call(recv)]
            pub fn iter(&self) -> impl Iterator<Item = T> + '_;
            /// Iterate over currently-available values without blocking.
            #[expr(std::iter::from_fn(move || $.ok()))]
            #[call(try_recv)]
            pub fn try_iter(&self) -> impl Iterator<Item = T> + '_;
        }
    }
}

impl<T> Drop for Receiver<T> {
    fn drop(&mut self) {
        let mut queue = self.0.queue.lock();
        self.0.receiver_alive.store(false, Ordering::Release);
        let queued = std::mem::take(&mut *queue);
        drop(queue);
        drop(queued);
    }
}

#[cfg(test)]
mod tests {
    use kithara_test_utils::{kithara, test::wall_sleep};

    use super::{Sender, TryRecvError, channel};
    use crate::{
        sync::Arc,
        thread::spawn_named,
        time::{Duration, WallInstant},
    };

    fn wait_for_receivers<T>(sender: &Sender<T>, count: usize) {
        let deadline = WallInstant::now() + Duration::from_secs(1);
        while sender.0.queue.lock().waiters != count {
            assert!(
                WallInstant::now() < deadline,
                "receivers must register before disconnect"
            );
            wall_sleep(Duration::from_millis(1));
        }
    }

    #[kithara::test(timeout(Long))]
    fn last_sender_disconnect_wakes_a_registered_receiver() {
        let (sender, receiver) = channel::<u8>();
        let joined = spawn_named("mpsc-disconnect", move || receiver.recv());
        wait_for_receivers(&sender, 1);
        drop(sender);
        assert!(joined.join().expect("receiver exits").is_err());
    }

    #[kithara::test(timeout(Long))]
    fn queued_value_precedes_disconnect_for_a_registered_receiver() {
        let (sender, receiver) = channel();
        let joined = spawn_named("mpsc-last-value", move || receiver.recv());
        wait_for_receivers(&sender, 1);
        sender.send(7).expect("send last value");
        drop(sender);
        assert_eq!(joined.join().expect("receiver exits"), Ok(7));
    }

    #[kithara::test(timeout(Long))]
    fn last_sender_disconnect_wakes_every_registered_receiver() {
        let (sender, receiver) = channel::<u8>();
        let receiver = Arc::new(receiver);
        let mut joined = Vec::new();
        for _ in 0..2 {
            let receiver = Arc::clone(&receiver);
            joined.push(spawn_named("mpsc-multiple-disconnect", move || {
                receiver.recv()
            }));
        }
        wait_for_receivers(&sender, 2);
        drop(sender);
        for joined in joined {
            assert!(joined.join().expect("receiver exits").is_err());
        }
    }

    #[kithara::test]
    fn dropping_receiver_drops_queued_messages() {
        let (outer_tx, outer_rx) = channel();
        let (reply_tx, reply_rx) = channel::<()>();

        assert!(outer_tx.send(reply_tx).is_ok());
        drop(outer_rx);

        assert!(matches!(
            reply_rx.try_recv(),
            Err(TryRecvError::Disconnected)
        ));
    }
}
