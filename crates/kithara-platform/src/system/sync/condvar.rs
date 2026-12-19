use parking_lot::Condvar as ParkingLotCondvar;

use super::mutex::MutexGuard;
use crate::common::time::Instant;

/// Native condvar backed by `parking_lot`.
#[derive(Default)]
pub struct Condvar(ParkingLotCondvar);

impl Condvar {
    /// Current time in this condition variable's deadline clock.
    #[inline]
    #[must_use]
    pub fn instant(&self) -> Instant {
        Instant::now()
    }

    #[inline]
    #[track_caller]
    pub fn wait<'a, T>(&self, mut guard: MutexGuard<'a, T>) -> MutexGuard<'a, T> {
        self.wait_ref(&mut guard);
        guard
    }

    /// In-place [`wait`](Self::wait): atomically release the guard's mutex and
    /// park, re-acquiring on wake - without consuming the guard. The by-value
    /// `wait` delegates here (so production exercises it). The flash facade
    /// calls it directly to track holders across the wait without moving the
    /// guard (`Drop` forbids moves).
    #[inline]
    #[track_caller]
    pub(crate) fn wait_ref<T>(&self, guard: &mut MutexGuard<'_, T>) {
        crate::no_block::forbid("Condvar::wait");
        self.0.wait(&mut guard.0);
    }

    #[inline]
    #[track_caller]
    pub fn wait_timeout<'a, T>(
        &self,
        mut guard: MutexGuard<'a, T>,
        deadline: Instant,
    ) -> MutexGuard<'a, T> {
        self.wait_timeout_ref(&mut guard, deadline);
        guard
    }

    /// In-place [`wait_timeout`](Self::wait_timeout). `deadline` is the real
    /// `std::time::Instant` (through `web_time`).
    #[inline]
    #[track_caller]
    pub(crate) fn wait_timeout_ref<T>(&self, guard: &mut MutexGuard<'_, T>, deadline: Instant) {
        crate::no_block::forbid("Condvar::wait_timeout");
        let _ = self.0.wait_until(&mut guard.0, deadline);
    }

    delegate::delegate! {
        to self.0 {
            #[inline]
            pub fn notify_all(&self);
            #[inline]
            pub fn notify_one(&self);
        }
    }
}
