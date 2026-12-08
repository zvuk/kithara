use std::{
    convert::Infallible,
    fmt,
    future::Future,
    mem,
    pin::Pin,
    task::{Context, Poll, Waker},
};

use crate::sync::{Mutex, OnceLock};

#[derive(Default)]
struct Init {
    in_progress: bool,
    next_waiter_id: u64,
    waiters: Vec<(u64, Waker)>,
}

/// Async single-assignment cell safe on both browser main and worker threads.
pub struct OnceCell<T> {
    init: Mutex<Init>,
    value: OnceLock<T>,
}

impl<T> OnceCell<T> {
    /// Creates an empty, statically initializable cell.
    #[must_use]
    pub const fn const_new() -> Self {
        Self {
            init: Mutex::new(Init {
                in_progress: false,
                next_waiter_id: 0,
                waiters: Vec::new(),
            }),
            value: OnceLock::new(),
        }
    }

    fn finish_init(&self) {
        let mut init = self.init.lock();
        init.in_progress = false;
        let waiters = mem::take(&mut init.waiters);
        drop(init);
        for (_, waker) in waiters {
            waker.wake();
        }
    }

    /// Returns a shared reference to the initialized value, if present.
    #[must_use]
    pub fn get(&self) -> Option<&T> {
        self.value.get()
    }

    /// Returns the stored value, initializing it asynchronously with `f` if empty.
    pub async fn get_or_init<F, Fut>(&self, f: F) -> &T
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = T>,
    {
        match self
            .get_or_try_init(|| async { Ok::<T, Infallible>(f().await) })
            .await
        {
            Ok(value) => value,
            Err(never) => match never {},
        }
    }

    /// Returns the stored value, running `f` if empty and retrying on future errors.
    ///
    /// # Errors
    ///
    /// Propagates `E` from `f`; the cell remains uninitialized so subsequent calls retry.
    pub async fn get_or_try_init<E, F, Fut>(&self, f: F) -> Result<&T, E>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<T, E>>,
    {
        loop {
            if let Some(value) = self.value.get() {
                return Ok(value);
            }
            let claim = {
                let mut init = self.init.lock();
                if self.value.get().is_some() {
                    Claim::Ready
                } else if init.in_progress {
                    Claim::Wait
                } else {
                    init.in_progress = true;
                    Claim::Init
                }
            };
            match claim {
                Claim::Ready => continue,
                Claim::Wait => {
                    AwaitChange {
                        cell: self,
                        pending: None,
                    }
                    .await;
                }
                Claim::Init => {
                    let mut guard = AbandonGuard {
                        armed: true,
                        cell: self,
                    };
                    let result = f().await;
                    guard.armed = false;
                    return match result {
                        Ok(value) => {
                            let stored = self.value.get_or_init(move || value);
                            self.finish_init();
                            Ok(stored)
                        }
                        Err(err) => {
                            self.finish_init();
                            Err(err)
                        }
                    };
                }
            }
        }
    }

    /// Sets the value if uninitialized, waking any waiting callers.
    ///
    /// # Errors
    ///
    /// Returns `Err(value)` when already initialized or actively initializing.
    pub fn set(&self, value: T) -> Result<(), T> {
        let mut init = self.init.lock();
        if init.in_progress {
            drop(init);
            return Err(value);
        }
        let result = self.value.set(value);
        if result.is_ok() {
            let waiters = mem::take(&mut init.waiters);
            drop(init);
            for (_, waker) in waiters {
                waker.wake();
            }
        }
        result
    }
}

impl<T> Default for OnceCell<T> {
    fn default() -> Self {
        Self::const_new()
    }
}

impl<T> fmt::Debug for OnceCell<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OnceCell")
            .field("initialized", &self.value.get().is_some())
            .finish_non_exhaustive()
    }
}

enum Claim {
    Ready,
    Wait,
    Init,
}

struct AwaitChange<'a, T> {
    cell: &'a OnceCell<T>,
    pending: Option<u64>,
}

impl<T> Unpin for AwaitChange<'_, T> {}

impl<T> Future for AwaitChange<'_, T> {
    type Output = ();

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        let this = self.get_mut();
        let mut init = this.cell.init.lock();
        if let Some(waiter_id) = this.pending.take() {
            init.waiters.retain(|(id, _)| *id != waiter_id);
        }
        if this.cell.value.get().is_some() || !init.in_progress {
            drop(init);
            return Poll::Ready(());
        }
        init.next_waiter_id += 1;
        let waiter_id = init.next_waiter_id;
        init.waiters.push((waiter_id, cx.waker().clone()));
        this.pending = Some(waiter_id);
        drop(init);
        Poll::Pending
    }
}

impl<T> Drop for AwaitChange<'_, T> {
    fn drop(&mut self) {
        if let Some(waiter_id) = self.pending.take() {
            self.cell
                .init
                .lock()
                .waiters
                .retain(|(id, _)| *id != waiter_id);
        }
    }
}

struct AbandonGuard<'a, T> {
    armed: bool,
    cell: &'a OnceCell<T>,
}

impl<T> Drop for AbandonGuard<'_, T> {
    fn drop(&mut self) {
        if self.armed {
            self.cell.finish_init();
        }
    }
}
