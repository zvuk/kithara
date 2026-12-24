use std::sync::{
    Arc,
    atomic::{AtomicU8, Ordering},
};

/// The operation that the async test wrapper has entered.
#[doc(hidden)]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
#[repr(u8)]
pub enum TestPhase {
    #[default]
    Setup,
    Body,
    Diagnostics,
    Shutdown,
    Teardown,
    Complete,
}

impl TestPhase {
    /// Return the active operation, or no failure once the wrapper has exited.
    #[must_use]
    pub const fn blocked_operation(self) -> Option<&'static str> {
        match self {
            Self::Setup => Some("test setup still running"),
            Self::Body => Some("test body or unwind still running"),
            Self::Diagnostics => Some("timeout reporting or unwind in progress"),
            Self::Shutdown => Some("runtime shutdown blocked"),
            Self::Teardown => Some("test teardown still running"),
            Self::Complete => None,
        }
    }
}

/// The wrapper alone writes this small cross-thread phase signal.
/// Its observer cannot change the phase. `Release` stores and `Acquire` loads
/// publish each transition without a lock that could stall the watchdog.
#[doc(hidden)]
#[derive(Debug, Default)]
pub struct TestLifecycle {
    phase: Arc<AtomicU8>,
}

impl TestLifecycle {
    /// Start in setup, before the runtime exists.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Give the watchdog a read-only phase handle.
    #[must_use]
    pub fn observer(&self) -> TestPhaseObserver {
        TestPhaseObserver {
            phase: Arc::clone(&self.phase),
        }
    }

    /// Publish the operation that starts next.
    pub fn enter(&self, phase: TestPhase) {
        self.phase.store(phase as u8, Ordering::Release);
    }
}

impl Drop for TestLifecycle {
    fn drop(&mut self) {
        self.enter(TestPhase::Complete);
    }
}

/// A watchdog can observe the wrapper without owning its completion guard.
#[doc(hidden)]
#[derive(Debug)]
pub struct TestPhaseObserver {
    phase: Arc<AtomicU8>,
}

impl TestPhaseObserver {
    /// Read the last published wrapper operation.
    #[must_use]
    pub fn phase(&self) -> TestPhase {
        match self.phase.load(Ordering::Acquire) {
            value if value == TestPhase::Setup as u8 => TestPhase::Setup,
            value if value == TestPhase::Body as u8 => TestPhase::Body,
            value if value == TestPhase::Diagnostics as u8 => TestPhase::Diagnostics,
            value if value == TestPhase::Shutdown as u8 => TestPhase::Shutdown,
            value if value == TestPhase::Teardown as u8 => TestPhase::Teardown,
            value if value == TestPhase::Complete as u8 => TestPhase::Complete,
            _ => unreachable!("only TestPhase values are stored"),
        }
    }
}
