use std::panic::Location;

use super::mutex::MutexGuard;
use crate::{
    backend::sync::Condvar as NativeCondvar,
    common::time::Instant as RealInstant,
    flash::{
        Instant,
        diag::PrimKind,
        flash_ambient,
        ids::{Backend, trace_native_from_ambient},
        system,
    },
};

/// Condvar under `flash`. Each operation matches on the construction-latched
/// [`Backend`] (see its contract). When flash-eligible, waits register on the
/// quiescence engine by cvid and `notify_*` signals that group so timed waits
/// collapse virtual time. Otherwise [`NativeCondvar`] drives real wall-clock
/// waits. Both share the same domain mutex for consistent predicate state.
pub struct Condvar {
    backend: Backend,
    native: NativeCondvar,
}

impl Condvar {
    /// Current time in this condition variable's construction-latched clock.
    #[inline]
    #[must_use]
    pub fn instant(&self) -> Instant {
        match self.backend {
            Backend::Engine(_) => Instant::now_virtual(),
            Backend::Native => Instant::now_real(),
        }
    }

    #[inline]
    pub fn notify_all(&self) {
        match self.backend {
            Backend::Engine(cvid) => system::signal_condvar(cvid, true),
            Backend::Native => {
                trace_native_from_ambient("condvar", "notify_all");
                self.native.notify_all();
            }
        }
    }

    #[inline]
    pub fn notify_one(&self) {
        match self.backend {
            Backend::Engine(cvid) => system::signal_condvar(cvid, false),
            Backend::Native => {
                trace_native_from_ambient("condvar", "notify_one");
                self.native.notify_one();
            }
        }
    }

    /// Untimed wait. Flash: register an untimed engine waiter before releasing
    /// the domain guard so predicate changes and notifies serialize after our
    /// entry. Block off-lock, then get the lock again on wake. Native:
    /// `Condvar::wait` atomically releases the guard, parks, and gets the lock
    /// again on wake.
    #[inline]
    #[must_use]
    pub fn wait<'a, T>(&self, mut guard: MutexGuard<'a, T>) -> MutexGuard<'a, T> {
        match self.backend {
            Backend::Engine(cvid) => {
                let (token, adv, wait) = system::register_condvar_untimed(cvid);
                guard.unlocked(move || {
                    adv.fire();
                    token.wait();
                    wait.resume();
                });
                guard
            }
            Backend::Native => {
                trace_native_from_ambient("condvar", "wait");
                if let Some(m) = guard.meta() {
                    m.released();
                }
                self.native.wait_ref(guard.native_mut());
                if let Some(m) = guard.meta() {
                    m.acquired(guard.site());
                }
                guard
            }
        }
    }

    /// Timed wait using a deadline from [`Self::instant`]. Flash: register an
    /// engine waiter at `deadline`'s virtual nanos before releasing the guard,
    /// fire advance-due tokens, and block until deadline or notify. Native:
    /// wait out remaining wall-clock budget through `wait_timeout`. Get the
    /// lock again on wake and re-check the predicate. Entry registration under
    /// the guard prevents lost wakeups.
    #[inline]
    #[must_use]
    pub fn wait_timeout<'a, T>(
        &self,
        mut guard: MutexGuard<'a, T>,
        deadline: Instant,
    ) -> MutexGuard<'a, T> {
        match self.backend {
            Backend::Engine(cvid) => {
                let (token, adv, wait) =
                    system::register_condvar_timed(deadline.as_virtual_nanos(), cvid);
                guard.unlocked(move || {
                    adv.fire();
                    token.wait();
                    wait.resume();
                });
                guard
            }
            Backend::Native => {
                trace_native_from_ambient("condvar", "wait_timeout");
                if let Some(m) = guard.meta() {
                    m.released();
                }
                let remaining = deadline.saturating_duration_since(self.instant());
                self.native
                    .wait_timeout_ref(guard.native_mut(), RealInstant::now() + remaining);
                if let Some(m) = guard.meta() {
                    m.acquired(guard.site());
                }
                guard
            }
        }
    }
}

impl Default for Condvar {
    #[track_caller]
    fn default() -> Self {
        Self {
            backend: if flash_ambient() {
                let cvid = system::next_condvar_id();
                system::describe_cvid(cvid, PrimKind::Condvar, Location::caller());
                Backend::Engine(cvid)
            } else {
                Backend::Native
            },
            native: NativeCondvar::default(),
        }
    }
}
