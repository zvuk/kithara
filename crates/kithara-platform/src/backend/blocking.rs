//! Std and loom thread blockers shared by the native backends.

/// `thread::sleep` / `park` / `park_timeout` with the no-block guard on std threads.
#[cfg(all(not(target_arch = "wasm32"), not(feature = "loom")))]
macro_rules! std_thread_blockers {
    ($vis:vis) => {
        std_thread_blockers!($vis, $vis, $vis);
    };
    ($sleep_vis:vis, $park_vis:vis, $park_timeout_vis:vis) => {
        #[inline]
        #[track_caller]
        $sleep_vis fn sleep(duration: Duration) {
            crate::no_block::forbid("thread::sleep");
            std::thread::sleep(duration);
        }

        #[inline]
        #[track_caller]
        $park_vis fn park() {
            crate::no_block::forbid("thread::park");
            std::thread::park();
        }

        #[inline]
        #[track_caller]
        $park_timeout_vis fn park_timeout(duration: Duration) {
            crate::no_block::forbid("thread::park_timeout");
            std::thread::park_timeout(duration);
        }
    };
}

/// Loom thread API forwarded from `backend` with flash-loom vs public visibility.
#[cfg(all(not(target_arch = "wasm32"), feature = "loom"))]
macro_rules! loom_thread_mirror {
    (flash_loom) => {
        loom_thread_mirror!(@yield pub(crate));
        loom_thread_mirror!(@identity);
        loom_thread_mirror!(@spawn pub(crate));
        loom_thread_mirror!(@spawn_uncounted pub(crate));
        loom_thread_mirror!(@sleep pub(crate));
        loom_thread_mirror!(@park pub, pub(crate), pub(crate));
        loom_thread_mirror!(@thread_ids);
    };
    (@yield $vis:vis) => {
        #[inline]
        $vis fn yield_now() {
            backend::yield_now();
        }
    };
    (@identity) => {
        #[inline]
        #[must_use]
        pub fn is_worker_thread() -> bool {
            backend::is_worker_thread()
        }

        #[inline]
        #[must_use]
        pub fn is_main_thread() -> bool {
            backend::is_main_thread()
        }

        #[inline]
        pub fn assert_main_thread(label: &str) {
            backend::assert_main_thread(label);
        }

        #[inline]
        pub fn assert_not_main_thread(label: &str) {
            backend::assert_not_main_thread(label);
        }

        #[inline]
        #[must_use]
        pub fn current() -> Thread {
            backend::current()
        }
    };
    (@spawn $vis:vis) => {
        $vis fn spawn<F, T>(f: F) -> JoinHandle<T>
        where
            F: FnOnce() -> T + Send + 'static,
            T: Send + 'static,
        {
            backend::spawn(f)
        }
    };
    (@spawn_uncounted $vis:vis) => {
        $vis fn spawn_named_uncounted<F, T, N: Into<String>>(name: N, f: F) -> JoinHandle<T>
        where
            F: FnOnce() -> T + Send + 'static,
            T: Send + 'static,
        {
            backend::spawn_named_uncounted(name, f)
        }
    };
    (@sleep $vis:vis) => {
        #[track_caller]
        $vis fn sleep(duration: Duration) {
            backend::sleep(duration);
        }
    };
    (@park $park_vis:vis, $park_timeout_vis:vis, $unpark_vis:vis) => {
        #[track_caller]
        $park_vis fn park() {
            backend::park();
        }

        #[track_caller]
        $park_timeout_vis fn park_timeout(duration: Duration) {
            backend::park_timeout(duration);
        }

        $unpark_vis fn unpark(thread: &Thread) {
            backend::unpark(thread);
        }
    };
    (@thread_ids) => {
        #[must_use]
        pub fn current_thread_id() -> u64 {
            backend::current_thread_id()
        }

        #[must_use]
        pub fn available_parallelism() -> Option<NonZeroUsize> {
            backend::available_parallelism()
        }
    };
}

#[cfg(all(not(target_arch = "wasm32"), feature = "loom"))]
pub(crate) use loom_thread_mirror;
#[cfg(all(not(target_arch = "wasm32"), not(feature = "loom")))]
pub(crate) use std_thread_blockers;
