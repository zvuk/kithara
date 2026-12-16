//! Shared `OnceCell::get_or_try_init` claim / abandon helpers for flash and wasm.

use crate::sync::OnceLock;

/// `get_or_init` body shared by flash and wasm `OnceCell` implementations.
macro_rules! oncecell_get_or_init {
    ($cell:expr, $f:ident) => {
        match $cell
            .get_or_try_init(|| async { Ok::<_, ::core::convert::Infallible>($f().await) })
            .await
        {
            Ok(value) => value,
            Err(never) => match never {},
        }
    };
}

/// `get_or_try_init` contention loop; `$on_wait` is the `Claim::Wait` arm.
macro_rules! oncecell_try_init_loop {
    ($cell:expr, $f:expr, $on_wait:expr) => {
        loop {
            if let Some(value) = $cell.value.get() {
                return Ok(value);
            }
            let claimed = {
                let mut init = $cell.init.lock();
                claim(&mut init.in_progress, $cell.value.get().is_some())
            };
            match claimed {
                Claim::Ready => continue,
                Claim::Wait => $on_wait,
                Claim::Init => {
                    let mut guard = AbandonGuard::arm(|| $cell.finish_init());
                    let result = ($f).await;
                    guard.disarm();
                    return settle_init(&$cell.value, result, || $cell.finish_init());
                }
            }
        }
    };
}

pub(crate) use oncecell_get_or_init;
pub(crate) use oncecell_try_init_loop;

/// Decision taken under the init lock for one `get_or_try_init` turn.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Claim {
    /// The value is already set; re-loop to return it.
    Ready,
    /// Another caller owns the init; park until it resolves.
    Wait,
    /// We claimed the init (`in_progress` set); run the initializer.
    Init,
}

/// Claim init ownership from `in_progress` given whether the value is already set.
#[inline]
pub(crate) fn claim(in_progress: &mut bool, value_ready: bool) -> Claim {
    if value_ready {
        Claim::Ready
    } else if *in_progress {
        Claim::Wait
    } else {
        *in_progress = true;
        Claim::Init
    }
}

/// Releases a claimed init if the initializer is dropped before it finalizes.
pub(crate) struct AbandonGuard<F>
where
    F: FnOnce(),
{
    finish: Option<F>,
}

impl<F: FnOnce()> AbandonGuard<F> {
    /// Arm a release callback that runs on drop unless [`disarm`](Self::disarm) is called.
    #[must_use]
    pub(crate) fn arm(finish: F) -> Self {
        Self {
            finish: Some(finish),
        }
    }

    /// Disarm so drop does not release; the caller finalizes explicitly.
    pub(crate) fn disarm(&mut self) {
        self.finish = None;
    }
}

impl<F: FnOnce()> Drop for AbandonGuard<F> {
    fn drop(&mut self) {
        if let Some(finish) = self.finish.take() {
            finish();
        }
    }
}

/// Store on `Ok`, always release the init claim.
#[inline]
pub(crate) fn settle_init<T, E>(
    cell: &OnceLock<T>,
    result: Result<T, E>,
    finish: impl FnOnce(),
) -> Result<&T, E> {
    match result {
        Ok(value) => {
            let stored = cell.get_or_init(move || value);
            finish();
            Ok(stored)
        }
        Err(err) => {
            finish();
            Err(err)
        }
    }
}

#[cfg(test)]
mod tests {
    use kithara_test_utils::kithara;

    use super::{AbandonGuard, Claim, claim, settle_init};
    use crate::sync::OnceLock;

    #[kithara::test]
    fn abandon_guard_releases_when_armed() {
        let mut released = false;
        {
            let _guard = AbandonGuard::arm(|| released = true);
        }
        assert!(released);
    }

    #[kithara::test]
    fn abandon_guard_skips_when_disarmed() {
        let mut released = false;
        {
            let mut guard = AbandonGuard::arm(|| released = true);
            guard.disarm();
        }
        assert!(!released);
    }

    #[kithara::test]
    fn claim_init_sets_in_progress() {
        let mut in_progress = false;
        assert_eq!(claim(&mut in_progress, false), Claim::Init);
        assert!(in_progress);
    }

    #[kithara::test]
    fn claim_ready_when_value_present() {
        let mut in_progress = false;
        assert_eq!(claim(&mut in_progress, true), Claim::Ready);
        assert!(!in_progress);
    }

    #[kithara::test]
    fn claim_ready_wins_over_in_progress() {
        let mut in_progress = true;
        assert_eq!(claim(&mut in_progress, true), Claim::Ready);
        assert!(in_progress);
    }

    #[kithara::test]
    fn claim_wait_when_in_progress() {
        let mut in_progress = true;
        assert_eq!(claim(&mut in_progress, false), Claim::Wait);
        assert!(in_progress);
    }

    #[kithara::test]
    fn settle_init_finishes_on_err() {
        let cell: OnceLock<u8> = OnceLock::new();
        let mut finished = false;
        let result: Result<&u8, &str> = settle_init(&cell, Err("boom"), || finished = true);
        assert_eq!(result, Err("boom"));
        assert!(finished);
    }

    #[kithara::test]
    fn settle_init_stores_ok_and_finishes() {
        let cell = OnceLock::new();
        let mut finished = false;
        let result: Result<&u8, ()> = settle_init(&cell, Ok(7_u8), || finished = true);
        assert_eq!(result, Ok(&7));
        assert!(finished);
    }
}
