//! Declarative mirrors shared across platform backend modules.

/// `GateBackend` plus [`gate_instant`](crate::thread::gate_instant) for thread parking.
#[cfg(any(target_arch = "wasm32", not(feature = "flash")))]
macro_rules! thread_gate_backend {
    ($variant:ident) => {
        #[derive(Default)]
        pub(crate) enum GateBackend {
            #[default]
            $variant,
        }

        impl GateBackend {
            #[inline]
            pub(crate) fn park_timeout(&self, duration: Duration, _poll_posts: Option<u64>) {
                match self {
                    Self::$variant => park_timeout(duration),
                }
            }

            #[inline]
            pub(crate) const fn post(&self) {
                match self {
                    Self::$variant => {}
                }
            }

            #[inline]
            pub(crate) const fn posts(&self) -> u64 {
                match self {
                    Self::$variant => 0,
                }
            }

            #[inline]
            pub(crate) fn unpark(&self, _thread_id: u64, thread: Option<&Thread>) {
                match self {
                    Self::$variant => {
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
                GateBackend::$variant => crate::time::Instant::now(),
            }
        }
    };
}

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

/// `RwLock` / guard wrappers that delegate read and write to an inner lock type.
#[cfg(all(
    not(target_arch = "wasm32"),
    not(all(feature = "flash", feature = "loom"))
))]
macro_rules! delegate_rwlock {
    ($vis:vis, $lock:ident, $read_inner:ident, $write_inner:ident) => {
        $vis struct RwLock<T>($lock<T>);

        impl<T> RwLock<T> {
            #[inline]
            $vis fn new(value: T) -> Self {
                Self($lock::new(value))
            }

            #[inline]
            $vis fn read(&self) -> RwLockReadGuard<'_, T> {
                RwLockReadGuard(self.0.read())
            }

            #[inline]
            $vis fn write(&self) -> RwLockWriteGuard<'_, T> {
                RwLockWriteGuard(self.0.write())
            }
        }

        impl<T: Default> Default for RwLock<T> {
            fn default() -> Self {
                Self::new(T::default())
            }
        }

        $vis struct RwLockReadGuard<'a, T>($read_inner<'a, T>);

        impl<T> core::ops::Deref for RwLockReadGuard<'_, T> {
            type Target = T;

            #[inline]
            fn deref(&self) -> &T {
                &self.0
            }
        }

        $vis struct RwLockWriteGuard<'a, T>($write_inner<'a, T>);

        impl<T> core::ops::Deref for RwLockWriteGuard<'_, T> {
            type Target = T;

            #[inline]
            fn deref(&self) -> &T {
                &self.0
            }
        }

        impl<T> core::ops::DerefMut for RwLockWriteGuard<'_, T> {
            #[inline]
            fn deref_mut(&mut self) -> &mut T {
                &mut self.0
            }
        }
    };
}

/// `Mutex` / `MutexGuard` wrappers with delegated `lock` / `try_lock` and `unlocked`.
#[cfg(all(not(target_arch = "wasm32"), not(feature = "flash")))]
macro_rules! delegate_mutex {
    (@common, $vis:vis, $mutex:ident, $guard_inner:ident) => {
        $vis struct Mutex<T>($mutex<T>);

        impl<T: Default> Default for Mutex<T> {
            fn default() -> Self {
                Self::new(T::default())
            }
        }

        $vis struct MutexGuard<'a, T>(pub(crate) $guard_inner<'a, T>);

        impl<T> core::ops::Deref for MutexGuard<'_, T> {
            type Target = T;

            #[inline]
            fn deref(&self) -> &T {
                &self.0
            }
        }

        impl<T> core::ops::DerefMut for MutexGuard<'_, T> {
            #[inline]
            fn deref_mut(&mut self) -> &mut T {
                &mut self.0
            }
        }
    };
    (@parking_lot, $vis:vis, $mutex:ident, $guard_inner:ident, $lock_api:ident) => {
        delegate_mutex!(@common, $vis, $mutex, $guard_inner);

        impl<T> Mutex<T> {
            #[inline]
            $vis fn new(value: T) -> Self {
                Self($mutex::new(value))
            }

            #[inline]
            $vis fn lock(&self) -> MutexGuard<'_, T> {
                MutexGuard(self.0.lock())
            }

            /// Acquire the mutex without blocking.
            ///
            /// # Errors
            ///
            /// Returns [`NotAvailable`] when the mutex is held or poisoned.
            #[inline]
            $vis fn try_lock(&self) -> Result<MutexGuard<'_, T>, NotAvailable> {
                self.0.try_lock().map(MutexGuard).ok_or(NotAvailable)
            }
        }

        impl<T> MutexGuard<'_, T> {
            #[inline]
            $vis fn unlocked<F: FnOnce()>(&mut self, f: F) {
                $lock_api::unlocked(&mut self.0, f);
            }
        }
    };
    (@loom, $vis:vis, $mutex:ident, $guard_inner:ident) => {
        delegate_mutex!(@common, $vis, $mutex, $guard_inner);

        impl<T> Mutex<T> {
            #[inline]
            $vis fn new(value: T) -> Self {
                Self($mutex::new(value))
            }

            #[inline]
            $vis fn lock(&self) -> MutexGuard<'_, T> {
                MutexGuard(self.0.lock())
            }

            /// Acquire the mutex without blocking.
            ///
            /// # Errors
            ///
            /// Returns [`NotAvailable`] when the mutex is held or poisoned.
            #[inline]
            $vis fn try_lock(&self) -> Result<MutexGuard<'_, T>, NotAvailable> {
                self.0.try_lock().map(MutexGuard)
            }
        }

        impl<T> MutexGuard<'_, T> {
            #[inline]
            $vis fn unlocked<F: FnOnce()>(&mut self, f: F) {
                self.0.unlocked(f);
            }
        }
    };
}

#[cfg(all(not(target_arch = "wasm32"), not(feature = "flash")))]
pub(crate) use delegate_mutex;
#[cfg(all(
    not(target_arch = "wasm32"),
    not(all(feature = "flash", feature = "loom"))
))]
pub(crate) use delegate_rwlock;
#[cfg(all(not(target_arch = "wasm32"), feature = "loom"))]
pub(crate) use loom_thread_mirror;
#[cfg(all(not(target_arch = "wasm32"), not(feature = "loom")))]
pub(crate) use std_thread_blockers;
#[cfg(any(target_arch = "wasm32", not(feature = "flash")))]
pub(crate) use thread_gate_backend;
