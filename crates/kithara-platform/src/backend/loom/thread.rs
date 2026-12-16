use core::num::NonZeroUsize;
pub use std::convert::identity as wrap_pool_task;

pub use crate::{
    common::{
        thread_class::{ThreadClass, set_current_class},
        thread_id::active_named_thread_count,
        time::Duration,
    },
    loom::thread::JoinHandle,
};
use crate::{
    common::{
        thread_id::counted,
        tokio::backend_mirror::{loom_thread_mirror, thread_gate_backend},
    },
    loom::thread as backend,
};

pub type Thread = ::loom::thread::Thread;
pub type ThreadId = ::loom::thread::ThreadId;

thread_gate_backend!(Loom);

loom_thread_mirror!(@yield pub);

/// Give other threads the CPU while this one stays runnable: the fairness
/// yield of a loop that still has work. Without the flash engine it is the
/// same yield as [`yield_now`].
#[inline]
pub fn yield_runnable() {
    backend::yield_now();
}

loom_thread_mirror!(@identity);

loom_thread_mirror!(@spawn pub);

pub fn spawn_named<F, T, N: Into<String>>(name: N, f: F) -> JoinHandle<T>
where
    F: FnOnce() -> T + Send + 'static,
    T: Send + 'static,
{
    backend::spawn_named_uncounted(name, counted(f))
}

/// Spawn a reusable pool thread; individual jobs use [`wrap_pool_task`].
pub fn spawn_pool_thread<F, T, N: Into<String>>(name: N, f: F) -> JoinHandle<T>
where
    F: FnOnce() -> T + Send + 'static,
    T: Send + 'static,
{
    backend::spawn_named_uncounted(name, f)
}

loom_thread_mirror!(@sleep pub);

#[track_caller]
pub fn paced_backoff(duration: Duration) {
    let _ = duration;
    backend::yield_now();
}

loom_thread_mirror!(@park pub, pub, pub);

loom_thread_mirror!(@thread_ids);
