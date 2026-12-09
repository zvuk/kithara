#[cfg(not(feature = "loom"))]
use std::cell::RefCell;
use std::{
    panic::Location,
    sync::atomic::{AtomicBool, Ordering},
    task::Waker,
};

use crate::{
    backend::sync::{Condvar, Mutex, MutexGuard},
    sync::Arc,
};

/// One waiter's wake handle: a flag + condvar so the parked OS thread blocks
/// off-lock and wakes when the engine (clock jump), an `unpark`, or a
/// `signal_condvar` fires it. The flag is set under its own lock before
/// `notify_all`, so a fire that lands before the block is not lost.
pub(crate) struct Token {
    cv: Condvar,
    woken: Mutex<bool>,
}

impl Token {
    pub(crate) fn new() -> Arc<Self> {
        #[cfg(not(feature = "loom"))]
        {
            thread_local! {
                static REUSE: RefCell<Option<Arc<Token>>> = const { RefCell::new(None) };
            }

            if let Ok(reused) = REUSE.try_with(|slot| {
                let mut slot = slot.borrow_mut();
                if let Some(token) = slot.as_ref()
                    && Arc::strong_count(token) == 1
                {
                    *token.woken.lock() = false;
                    return Arc::clone(token);
                }
                let fresh = Arc::new(Self {
                    woken: Mutex::default(),
                    cv: Condvar::default(),
                });
                *slot = Some(Arc::clone(&fresh));
                fresh
            }) {
                return reused;
            }
        }
        Arc::new(Self {
            woken: Mutex::default(),
            cv: Condvar::default(),
        })
    }

    pub(crate) fn fire(&self) {
        {
            let mut g = self.woken.lock();
            *g = true;
        }
        self.cv.notify_all();
    }

    pub(crate) fn wait(&self) {
        let _nb_permit = crate::no_block::permit();
        wait_set(&self.cv, self.woken.lock());
    }
}

/// [`Token::wait`]'s loop body: `woken` is checked under the lock before every
/// block and re-checked after every wake (spurious-wake safe). The guard
/// enters as a parameter and drops on return — the same hold window as an
/// in-line loop (parameter form keeps clippy's `significant_drop_tightening`
/// from mis-suggesting an early drop inside the loop).
fn wait_set(cv: &Condvar, mut woken: MutexGuard<'_, bool>) {
    while !*woken {
        woken = cv.wait(woken);
    }
}

/// How a parked waiter is woken once the engine (or a signal) selects it.
/// Sync OS-thread waits store a `Token` (a `backend::sync` flag+condvar the blocked
/// thread sits on); async-task waits store the task's `Waker`. `try_advance` /
/// `signal_condvar` collect these and fire them AFTER releasing the engine
/// `core` lock.
pub(crate) enum Wake {
    /// A blocked OS thread (`park_timeout`, `Condvar`): wake via the `Token`.
    Sync(Arc<Token>),
    /// An async grant is published under core with one retained credit. Its
    /// unique AsyncHandle settles the creating task or untracked engine owner.
    Task {
        waker: Waker,
        granted: Arc<AtomicBool>,
        /// Identity of the async task that registered this waiter — `(task id,
        /// spawn site)` captured from
        /// [`ctx::cur_async`](crate::flash::ctx::cur_async) at registration. The
        /// task releases its `active_async` slot when it parks, so it is gone from
        /// the holder map by dump time; this preserved copy is what names WHICH
        /// task is parked on this primitive. `None` when no task context was
        /// active (e.g. a non-participated `block_on`).
        task: Option<(u64, &'static Location<'static>)>,
    },
}

impl Wake {
    pub(crate) fn fire(self) {
        match self {
            Self::Sync(t) => t.fire(),
            Self::Task { waker, .. } => waker.wake(),
        }
    }

    /// Publish an async grant under the same core lock that retains its
    /// credit and removes its entry. Receipt settlement takes that lock too,
    /// so cancellation sees either an ungranted entry or one retained credit.
    pub(crate) fn mark_granted_under_lock(&self) {
        if let Self::Task { granted, .. } = self {
            granted.store(true, Ordering::Release);
        }
    }

    /// Creating task identity for grant accounting and the dump. None for a
    /// sync waiter or when registration captured no task context.
    pub(crate) fn task(&self) -> Option<(u64, &'static Location<'static>)> {
        match self {
            Self::Task { task, .. } => *task,
            Self::Sync(_) => None,
        }
    }
}
