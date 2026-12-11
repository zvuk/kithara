use std::{future::Future, marker::PhantomData, panic::Location};

pub type Watched<F> = F;
pub type PermitPoll<F> = F;

#[must_use]
pub struct Permit {
    _not_send: PhantomData<*mut ()>,
}

#[must_use]
pub struct Pause {
    _not_send: PhantomData<*mut ()>,
}

/// Nothing is watched in this build, so there is no mode to force: the guard
/// exists only so a test that asks for `panic` mode still compiles.
#[derive(Debug)]
#[must_use]
pub struct PanicMode;

/// See `no_block::force_panic_mode` in a watched build.
#[inline(always)]
pub const fn force_panic_mode() -> PanicMode {
    PanicMode
}

#[inline]
pub const fn permit() -> Permit {
    Permit {
        _not_send: PhantomData,
    }
}

#[doc(hidden)]
#[inline]
pub const fn pause() -> Pause {
    Pause {
        _not_send: PhantomData,
    }
}

#[inline(always)]
#[track_caller]
#[cfg(not(target_arch = "wasm32"))]
pub(crate) const fn forbid(_what: &'static str) {}

#[doc(hidden)]
#[inline(always)]
pub const fn forbid_bridged(_spawn_loc: Option<&'static Location<'static>>) {}

#[doc(hidden)]
#[inline]
#[must_use]
pub const fn permit_poll<F: Future>(fut: F) -> PermitPoll<F> {
    fut
}

#[inline]
#[must_use]
#[track_caller]
pub const fn watch_blanket<F: Future>(_name: &'static str, fut: F) -> Watched<F> {
    fut
}

#[doc(hidden)]
#[inline]
#[must_use]
pub const fn watch_blanket_at<F: Future>(
    _name: &'static str,
    _loc: &'static Location<'static>,
    fut: F,
) -> Watched<F> {
    fut
}

#[doc(hidden)]
#[inline]
#[must_use]
#[track_caller]
pub const fn watch_budget<F: Future>(_name: &'static str, _budget_ms: u64, fut: F) -> Watched<F> {
    fut
}

#[doc(hidden)]
#[inline]
#[must_use]
#[track_caller]
pub const fn watch_cpu_budget<F: Future>(
    _name: &'static str,
    _budget_ms: u64,
    fut: F,
) -> Watched<F> {
    fut
}
