//! Cancel-token fixtures: a test is the root of its own cancel tree.

use kithara_platform::{CancelScope, CancelToken};

use crate::kithara;

/// Cancels its scope when dropped.
///
/// [`CancelScope`] drop is passive. A test that hands the token to workers
/// must cancel on the way out, including panic unwind, or those workers keep
/// reading after the fixture directory is gone.
#[must_use]
pub struct CancelOnDrop {
    scope: CancelScope,
}

impl CancelOnDrop {
    /// A standalone cancel root that cancels when this guard drops.
    pub fn new() -> Self {
        Self {
            scope: CancelScope::new(None),
        }
    }

    /// The token workers should clone. Cancelling the guard cancels it.
    #[must_use]
    pub fn token(&self) -> CancelToken {
        self.scope.token()
    }
}

impl Default for CancelOnDrop {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.scope.cancel();
    }
}

/// A token that is never cancelled unless the test cancels it.
#[must_use]
#[kithara::fixture]
pub fn cancel_token() -> CancelToken {
    CancelToken::never()
}

/// A token that is already cancelled.
#[must_use]
#[kithara::fixture]
pub fn cancel_token_cancelled() -> CancelToken {
    let token = CancelToken::never();
    token.cancel();
    token
}

#[cfg(all(test, not(target_arch = "wasm32")))]
#[test]
fn dropping_the_guard_cancels_the_token() {
    let token = {
        let guard = CancelOnDrop::new();
        let token = guard.token();
        assert!(!token.is_cancelled());
        token
    };
    assert!(token.is_cancelled());
}
