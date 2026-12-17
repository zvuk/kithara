#[cfg(feature = "test")]
use kithara_platform::time::{Duration, WallInstant};

pub mod pace {
    //! Deliberate pacing in test bodies and spawned blocking work.

    use kithara_platform::{thread, time::Duration};

    use crate::kithara;

    /// Sleep on the test's clock, including in work spawned outside the test body.
    ///
    /// Use only for *deliberate* time advance — real-time playback pacing or
    /// simulated network latency, where the duration itself is the thing under test.
    /// This is NOT a substitute for waiting on program state; for "wait until X
    /// happens" use [`crate::wait::wait_until`].
    /// `no_block`: deliberate pace; the sleep duration is the behavior under test.
    #[kithara::allow_block]
    #[kithara::flash(true)]
    pub fn pace(duration: Duration) {
        thread::sleep(duration);
    }
}

#[cfg(feature = "test")]
/// Wait on wall time when asserting that an event has not happened yet.
///
/// A Flash participant blocked on a native mutex can pin virtual time, so a
/// virtual deadline cannot bound that negative assertion.
pub fn wall_sleep(duration: Duration) {
    let deadline = WallInstant::now() + duration;
    while WallInstant::now() < deadline {
        std::thread::yield_now();
    }
}
