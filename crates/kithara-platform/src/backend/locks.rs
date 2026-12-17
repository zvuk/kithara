//! `RwLock` and `Mutex` wrappers that delegate to a backend lock.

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
