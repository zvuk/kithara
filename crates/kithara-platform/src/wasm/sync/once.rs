use std::{
    cell::UnsafeCell,
    fmt,
    mem::MaybeUninit,
    sync::atomic::{AtomicBool, Ordering},
};

use super::Mutex;

/// Single-assignment cell safe on both browser main and worker threads.
///
/// Reads use a lock-free `Acquire` fast path; slow-path initialization
/// serializes on [`Mutex`] instead of `std::sync::OnceLock`'s futex wait
/// (which traps with `Atomics.wait` on the browser main thread).
pub struct OnceLock<T> {
    init: Mutex<()>,
    initialized: AtomicBool,
    value: UnsafeCell<MaybeUninit<T>>,
}

impl<T> OnceLock<T> {
    /// Creates an empty cell.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            init: Mutex::new(()),
            initialized: AtomicBool::new(false),
            value: UnsafeCell::new(MaybeUninit::uninit()),
        }
    }

    /// Returns a shared reference to the initialized value, or `None` if empty.
    #[inline]
    #[must_use]
    pub fn get(&self) -> Option<&T> {
        if self.initialized.load(Ordering::Acquire) {
            // SAFETY: `initialized` becomes `true` with `Ordering::Release` only
            // after `value` is fully written and immutable for shared borrows.
            Some(unsafe { (*self.value.get()).assume_init_ref() })
        } else {
            None
        }
    }

    /// Returns the stored value, initializing it once with `f` if empty.
    pub fn get_or_init<F>(&self, f: F) -> &T
    where
        F: FnOnce() -> T,
    {
        if let Some(value) = self.get() {
            return value;
        }
        let guard = self.init.lock();
        if !self.initialized.load(Ordering::Acquire) {
            let value = f();
            // SAFETY: `self.init` serializes writers and `initialized` is false,
            // so no shared reference to `value` exists yet.
            unsafe { (*self.value.get()).write(value) };
            self.initialized.store(true, Ordering::Release);
        }
        drop(guard);
        // SAFETY: `value` was written either before acquiring `guard` or inside it.
        unsafe { (*self.value.get()).assume_init_ref() }
    }

    /// Stores `value` if empty, returning it back inside `Err` if already initialized.
    ///
    /// # Errors
    ///
    /// Returns `Err(value)` when this cell already contains a value.
    pub fn set(&self, value: T) -> Result<(), T> {
        if self.initialized.load(Ordering::Acquire) {
            return Err(value);
        }
        let guard = self.init.lock();
        if self.initialized.load(Ordering::Acquire) {
            drop(guard);
            return Err(value);
        }
        // SAFETY: `self.init` serializes writers and `initialized` is false, so
        // no shared reference to `value` exists yet.
        unsafe { (*self.value.get()).write(value) };
        self.initialized.store(true, Ordering::Release);
        drop(guard);
        Ok(())
    }
}

impl<T> Drop for OnceLock<T> {
    fn drop(&mut self) {
        if *self.initialized.get_mut() {
            // SAFETY: `initialized` is `true` and `&mut self` grants unique ownership.
            unsafe { self.value.get_mut().assume_init_drop() };
        }
    }
}

impl<T> Default for OnceLock<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T: fmt::Debug> fmt::Debug for OnceLock<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("OnceLock").field(&self.get()).finish()
    }
}

// SAFETY: `OnceLock<T>` owns at most one `T`, so sending it requires `T: Send`.
unsafe impl<T: Send> Send for OnceLock<T> {}

// SAFETY: Shared callers only access `value` after `initialized` is published with
// `Ordering::Release` and serialized via `init: Mutex<()>`.
unsafe impl<T: Send + Sync> Sync for OnceLock<T> {}
