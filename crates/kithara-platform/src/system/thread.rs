/// Native pool tasks need no more platform context.
pub use std::convert::identity as wrap_pool_task;
use std::sync::atomic::Ordering;
pub use std::time::Duration;

use crate::common::thread_id::{ACTIVE_NAMED_THREADS, thread_id_hash};
pub use crate::common::{
    thread_class::{ThreadClass, set_current_class},
    thread_id::active_named_thread_count,
};

pub type Thread = std::thread::Thread;
pub type ThreadId = std::thread::ThreadId;

fn counted<F, T>(f: F) -> impl FnOnce() -> T + Send + 'static
where
    F: FnOnce() -> T + Send + 'static,
    T: Send + 'static,
{
    ACTIVE_NAMED_THREADS.fetch_add(1, Ordering::Release);
    move || {
        let result = f();
        ACTIVE_NAMED_THREADS.fetch_sub(1, Ordering::Release);
        result
    }
}

#[derive(Default)]
pub(crate) enum GateBackend {
    #[default]
    System,
}

impl GateBackend {
    #[inline]
    pub(crate) fn park_timeout(&self, duration: Duration, _poll_posts: Option<u64>) {
        match self {
            Self::System => park_timeout(duration),
        }
    }

    #[inline]
    pub(crate) const fn post(&self) {
        match self {
            Self::System => {}
        }
    }

    #[inline]
    pub(crate) const fn posts(&self) -> u64 {
        match self {
            Self::System => 0,
        }
    }

    #[inline]
    pub(crate) fn unpark(&self, _thread_id: u64, thread: Option<&Thread>) {
        match self {
            Self::System => {
                if let Some(thread) = thread {
                    unpark(thread);
                }
            }
        }
    }
}

#[inline]
pub(crate) fn gate_instant(backend: &GateBackend) -> crate::time::Instant {
    match backend {
        GateBackend::System => crate::time::Instant::now(),
    }
}

#[inline]
pub fn yield_now() {
    std::thread::yield_now();
}

/// Give other threads the CPU while this one stays runnable: the fairness
/// yield of a loop that still has work. Without the flash engine it is the
/// same OS yield as [`yield_now`].
#[inline]
pub fn yield_runnable() {
    std::thread::yield_now();
}

/// Returns `false` on native targets.
#[inline]
#[must_use]
pub fn is_worker_thread() -> bool {
    false
}

/// Returns `true` on native targets.
#[inline]
#[must_use]
pub fn is_main_thread() -> bool {
    true
}

/// Panic if called from a non-main thread on wasm32.
#[inline]
pub fn assert_main_thread(_label: &str) {}

/// Panic if called from the wasm main thread.
#[inline]
pub fn assert_not_main_thread(_label: &str) {}

pub type JoinHandle<T> = std::thread::JoinHandle<T>;

/// Get a handle to the current thread.
#[inline]
#[must_use]
pub fn current() -> Thread {
    std::thread::current()
}

/// Spawn a new thread.
///
/// On WASM, uses [`wasm_safe_thread::Builder`] with an explicit `shim_name`
/// so workers can locate the wasm-bindgen JS shim for `initSync`.
pub fn spawn<F, T>(f: F) -> JoinHandle<T>
where
    F: FnOnce() -> T + Send + 'static,
    T: Send + 'static,
{
    std::thread::spawn(f)
}

/// Spawn a new named thread without the named-thread counter bracket. This
/// single `thread::Builder` site serves [`spawn_named`] (which wraps `f` in
/// `counted`) and self-counted callers to avoid double-counting.
///
/// # Panics
///
/// Panics if the OS refuses to create the thread.
pub(crate) fn spawn_named_uncounted<F, T, N: Into<String>>(name: N, f: F) -> JoinHandle<T>
where
    F: FnOnce() -> T + Send + 'static,
    T: Send + 'static,
{
    std::thread::Builder::new()
        .name(name.into())
        .spawn(f)
        .expect(
            "BUG: spawn_named must succeed; thread::Builder only fails on OS resource exhaustion",
        )
}

/// Spawn a new named thread.
///
/// Sets the OS thread name and tracks the thread in [`active_named_thread_count`].
/// The counter is decremented automatically when `f` returns.
///
/// # Panics
///
/// Panics if the OS refuses to create the thread.
pub fn spawn_named<F, T, N: Into<String>>(name: N, f: F) -> JoinHandle<T>
where
    F: FnOnce() -> T + Send + 'static,
    T: Send + 'static,
{
    spawn_named_uncounted(name, counted(f))
}

/// Spawn a reusable pool thread; individual jobs use [`wrap_pool_task`].
pub fn spawn_pool_thread<F, T, N: Into<String>>(name: N, f: F) -> JoinHandle<T>
where
    F: FnOnce() -> T + Send + 'static,
    T: Send + 'static,
{
    spawn_named_uncounted(name, f)
}

/// Block the current thread for at least `duration` (real OS sleep).
#[inline]
#[track_caller]
pub fn sleep(duration: Duration) {
    crate::no_block::forbid("thread::sleep");
    std::thread::sleep(duration);
}

/// Back off a synchronous poll loop fed by another engine-visible thread
/// (for example analysis decode waiting on the audio worker's ring). Off
/// the sim path this is a real `sleep(duration)` throttle. Under `flash`,
/// it yields cooperatively with no deadline. The virtual clock tracks the
/// producer instead of advancing on a free virtual timer. See
/// `crate::flash::thread::paced_backoff`.
#[inline]
#[track_caller]
pub fn paced_backoff(duration: Duration) {
    sleep(duration);
}

/// Block until the current thread is explicitly unparked.
#[inline]
#[track_caller]
pub fn park() {
    crate::no_block::forbid("thread::park");
    std::thread::park();
}

/// Block until unparked or until `duration` elapses.
#[inline]
#[track_caller]
pub fn park_timeout(duration: Duration) {
    crate::no_block::forbid("thread::park_timeout");
    std::thread::park_timeout(duration);
}

/// Unpark a thread parked in [`park_timeout`] (the OS park slot).
#[inline]
pub fn unpark(t: &Thread) {
    t.unpark();
}

/// Hash of the current thread's ID, usable for shard indexing.
#[inline]
#[must_use]
pub fn current_thread_id() -> u64 {
    thread_id_hash(current().id())
}

/// Returns the number of hardware threads available.
#[inline]
#[must_use]
pub fn available_parallelism() -> Option<std::num::NonZeroUsize> {
    std::thread::available_parallelism().ok()
}
