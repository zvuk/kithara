//! Shared flash/native park slot helpers for Tokio sync wrappers.

use std::task::Waker;

use crate::flash::{
    ids::CvId,
    system::{self, AsyncHandle, sched::WakeBatch},
};

/// How a parked future waits, so re-poll and `Drop` use matching teardown.
/// `Real` carries the waker clone for exact-entry removal on `Drop`.
pub(super) enum Parked {
    Engine(AsyncHandle),
    Real(Waker),
}

/// Continue polling when there is no ungranted engine park.
/// Clears a granted engine handle; leaves `Real` untouched.
pub(super) fn continue_after_engine(pending: &mut Option<Parked>) -> bool {
    match pending.as_ref() {
        Some(Parked::Engine(handle)) if handle.granted() => {
            *pending = None;
            true
        }
        Some(Parked::Engine(_)) => false,
        _ => true,
    }
}

/// Like [`continue_after_engine`], also clearing a stale `Real` park before re-check.
pub(super) fn continue_after_park(pending: &mut Option<Parked>) -> bool {
    match pending.as_ref() {
        Some(Parked::Engine(handle)) if handle.granted() => {
            *pending = None;
            true
        }
        Some(Parked::Engine(_)) => false,
        Some(Parked::Real(_)) => {
            *pending = None;
            true
        }
        None => true,
    }
}

/// Register an engine waiter. Assign the returned [`Parked`] under the caller's
/// lock, then fire the batch after unlock.
pub(super) fn park_engine(cvid: CvId, waker: Waker) -> (Parked, WakeBatch) {
    let (handle, adv) = system::register_channel_async(cvid, waker);
    (Parked::Engine(handle), adv)
}

/// Push `waker` onto a shared native list and return the matching [`Parked::Real`].
pub(super) fn park_native(waker: Waker, wakers: &mut Vec<Waker>) -> Parked {
    wakers.push(waker.clone());
    Parked::Real(waker)
}

/// Remove a native waker that matches `dropped` from a shared waiter list.
pub(super) fn retain_other_wakers(wakers: &mut Vec<Waker>, dropped: &Waker) {
    wakers.retain(|w| !w.will_wake(dropped));
}

/// Drop an engine park, or return the native waker for the caller to remove under its own lock.
pub(super) fn take_cancelled(pending: &mut Option<Parked>) -> Option<Waker> {
    match pending.take() {
        Some(Parked::Real(waker)) => Some(waker),
        Some(Parked::Engine(handle)) => {
            drop(handle);
            None
        }
        None => None,
    }
}

#[cfg(test)]
mod tests {
    use std::task::Waker;

    use kithara_test_utils::kithara;

    use super::{
        Parked, continue_after_engine, continue_after_park, park_native, retain_other_wakers,
        take_cancelled,
    };

    #[kithara::test]
    fn continue_after_engine_leaves_real() {
        let mut pending = Some(Parked::Real(Waker::noop().clone()));
        assert!(continue_after_engine(&mut pending));
        assert!(matches!(pending, Some(Parked::Real(_))));
    }

    #[kithara::test]
    fn continue_after_park_clears_real() {
        let mut pending = Some(Parked::Real(Waker::noop().clone()));
        assert!(continue_after_park(&mut pending));
        assert!(pending.is_none());
    }

    #[kithara::test]
    fn park_native_pushes_and_returns_real() {
        let waker = Waker::noop().clone();
        let mut wakers = Vec::new();
        let parked = park_native(waker, &mut wakers);
        assert_eq!(wakers.len(), 1);
        assert!(matches!(parked, Parked::Real(_)));
    }

    #[kithara::test]
    fn retain_other_wakers_drops_matching_entry() {
        let waker = Waker::noop().clone();
        let mut wakers = vec![waker.clone()];
        retain_other_wakers(&mut wakers, &waker);
        assert!(wakers.is_empty());
    }

    #[kithara::test]
    fn take_cancelled_returns_native_waker() {
        let waker = Waker::noop().clone();
        let mut pending = Some(Parked::Real(waker));
        assert!(take_cancelled(&mut pending).is_some());
        assert!(pending.is_none());
    }
}
