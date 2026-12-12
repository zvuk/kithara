use std::{
    marker::PhantomData,
    ops::{Deref, DerefMut},
    ptr,
};

use wasm_safe_thread::guard::{ReadGuard, WriteGuard};

type WstRwLock<T> = wasm_safe_thread::rwlock::RwLock<T>;

/// The backend's Sync implementation only requires Send; retain T's Sync bound.
pub struct RwLock<T>(WstRwLock<T>, PhantomData<T>);

impl<T> RwLock<T> {
    #[inline]
    pub const fn new(value: T) -> Self {
        Self(WstRwLock::new(value), PhantomData)
    }

    /// Acquires a read guard, reporting contention before waiting for its owner.
    #[inline]
    pub fn read(&self) -> RwLockReadGuard<'_, T> {
        let guard = self.0.try_lock_read().unwrap_or_else(|_| {
            tracing::trace!(name: "rwlock_read_contended", lock = ?ptr::from_ref(self), "contended rwlock read acquisition");
            self.0.lock_sync_read()
        });
        RwLockReadGuard(guard, PhantomData)
    }

    /// Acquires a write guard, reporting contention before waiting for its owners.
    #[inline]
    pub fn write(&self) -> RwLockWriteGuard<'_, T> {
        let guard = self.0.try_lock_write().unwrap_or_else(|_| {
            tracing::trace!(name: "rwlock_write_contended", lock = ?ptr::from_ref(self), "contended rwlock write acquisition");
            self.0.lock_sync_write()
        });
        RwLockWriteGuard(guard, PhantomData)
    }
}

impl<T: Default> Default for RwLock<T> {
    fn default() -> Self {
        Self::new(T::default())
    }
}

pub struct RwLockReadGuard<'a, T>(ReadGuard<'a, T>, PhantomData<&'a T>);

impl<T> Deref for RwLockReadGuard<'_, T> {
    type Target = T;

    #[inline]
    fn deref(&self) -> &T {
        &self.0
    }
}

pub struct RwLockWriteGuard<'a, T>(WriteGuard<'a, T>, PhantomData<&'a mut T>);

impl<T> Deref for RwLockWriteGuard<'_, T> {
    type Target = T;

    #[inline]
    fn deref(&self) -> &T {
        &self.0
    }
}

impl<T> DerefMut for RwLockWriteGuard<'_, T> {
    #[inline]
    fn deref_mut(&mut self) -> &mut T {
        &mut self.0
    }
}

#[cfg(test)]
mod tests {
    use std::{cell::Cell, rc::Rc};

    use super::{RwLock, RwLockReadGuard, RwLockWriteGuard};
    use crate::tokio::sync::watch;

    const _: bool = {
        trait AmbiguousIfSync<A> {
            const CHECK: bool;
        }

        impl<T: ?Sized> AmbiguousIfSync<()> for T {
            const CHECK: bool = true;
        }

        impl<T: ?Sized + Sync> AmbiguousIfSync<u8> for T {
            const CHECK: bool = true;
        }
        <RwLock<Cell<usize>> as AmbiguousIfSync<_>>::CHECK
            && <RwLockReadGuard<'static, Cell<usize>> as AmbiguousIfSync<_>>::CHECK
            && <RwLockWriteGuard<'static, Cell<usize>> as AmbiguousIfSync<_>>::CHECK
            && <watch::Sender<Cell<usize>> as AmbiguousIfSync<_>>::CHECK
            && <watch::Receiver<Cell<usize>> as AmbiguousIfSync<_>>::CHECK
            && <watch::Ref<'static, Cell<usize>> as AmbiguousIfSync<_>>::CHECK
    };

    const _: bool = {
        trait AmbiguousIfSend<A> {
            const CHECK: bool;
        }

        impl<T: ?Sized> AmbiguousIfSend<()> for T {
            const CHECK: bool = true;
        }

        impl<T: ?Sized + Send> AmbiguousIfSend<u8> for T {
            const CHECK: bool = true;
        }
        <RwLock<Rc<()>> as AmbiguousIfSend<_>>::CHECK
            && <RwLockReadGuard<'static, Cell<usize>> as AmbiguousIfSend<_>>::CHECK
            && <watch::Sender<Cell<usize>> as AmbiguousIfSend<_>>::CHECK
            && <watch::Receiver<Cell<usize>> as AmbiguousIfSend<_>>::CHECK
            && <watch::Ref<'static, Cell<usize>> as AmbiguousIfSend<_>>::CHECK
    };

    const _: fn() = || {
        fn send<T: Send>() {}
        fn send_sync<T: Send + Sync>() {}
        send::<RwLock<Cell<usize>>>();
        send::<RwLockWriteGuard<'static, Cell<usize>>>();
        send_sync::<RwLock<usize>>();
        send_sync::<RwLockReadGuard<'static, usize>>();
        send_sync::<RwLockWriteGuard<'static, usize>>();
        send_sync::<watch::Sender<usize>>();
        send_sync::<watch::Receiver<usize>>();
        send_sync::<watch::Ref<'static, usize>>();
    };
}
