use std::{
    future::{Future, poll_fn},
    str::FromStr,
    task::{Poll, ready},
};

use kithara_platform::{
    flash::AVAILABLE,
    time::{Duration, Instant, TimeoutError},
};

/// Wall-time allowance for real, Flash, coverage, `RTSan`, Android or Miri execution.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
#[non_exhaustive]
pub enum TestBudget {
    #[default]
    Quick,
    Long,
    Heavy,
    /// A test against a live network or run only by hand, never a gate test.
    Network,
}

impl TestBudget {
    /// Minimum wall-time floor for Quick and Flash runs.
    ///
    /// Windows CI VMs carry ~150-300 ms per-process CreateProcess/NTFS overhead
    /// and slower thread scheduling, so a 1 s ceiling trips on healthy tests.
    const FLASH_FLOOR_SECS: u64 = if cfg!(windows) { 5 } else { 1 };

    /// Resolve the wall-time allowance for the selected clock and compiled mode.
    #[must_use]
    pub const fn timeout(self, flash: bool) -> Duration {
        let (real, miri) = match self {
            Self::Quick => (Self::FLASH_FLOOR_SECS, 60),
            Self::Long => (30, 480),
            Self::Heavy => (90, 480),
            Self::Network => (600, 480),
        };
        Duration::from_secs(if cfg!(miri) {
            miri
        } else if cfg!(any(coverage, rtsan, target_os = "android")) {
            // Instrumentation and emulated Android codecs slow CPU work
            // even when Flash removes waits.
            // Keep the real tier's allowance, with headroom for Quick tests
            // that cross one second under instrumentation or emulation.
            if real < 10 { 10 } else { real }
        } else if flash {
            Self::FLASH_FLOOR_SECS
        } else {
            real
        })
    }
}

impl FromStr for TestBudget {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "Quick" => Ok(Self::Quick),
            "Long" => Ok(Self::Long),
            "Heavy" => Ok(Self::Heavy),
            "Network" => Ok(Self::Network),
            _ => Err(format!(
                "unknown TestBudget `{value}`; expected Quick, Long, Heavy or Network"
            )),
        }
    }
}

/// Select the named allowance for the test's requested and compiled clock mode.
#[must_use]
pub const fn timeout_for_clock(real: Duration, flash: Duration, requested: bool) -> Duration {
    if requested && AVAILABLE { flash } else { real }
}

/// Poll `future` while the clock it runs on stays inside `budget`.
///
/// The budget is read, never armed. Under Flash an armed deadline is a timed
/// waiter the clock owes a stop to: as soon as every participant parks, the
/// virtual clock jumps to it, and a scenario waiting on an OS thread, a socket
/// or a `flash(false)` region is moved to its own deadline in no wall time. A
/// tier bounds what a scenario spends of its clock, so the clock is read at
/// every poll and again at completion: the budget runs out only when the
/// scenario itself moves the clock past it. A ready result wins a tie with the
/// budget. Real time is bounded separately, by the wall deadline.
///
/// # Errors
///
/// Returns [`TimeoutError`] once more than `budget` has passed on the clock.
pub async fn within_budget<F: Future>(
    budget: Duration,
    future: F,
) -> Result<F::Output, TimeoutError> {
    let started = Instant::now();
    let mut future = std::pin::pin!(future);
    poll_fn(|cx| {
        if started.elapsed() > budget {
            return Poll::Ready(Err(TimeoutError));
        }
        let output = ready!(future.as_mut().poll(cx));
        Poll::Ready(if started.elapsed() > budget {
            Err(TimeoutError)
        } else {
            Ok(output)
        })
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::{Duration, TestBudget, TimeoutError, timeout_for_clock, within_budget};
    use crate::kithara;

    #[kithara::test]
    fn budgets_are_available_in_constants() {
        const REAL: Duration = TestBudget::Long.timeout(false);
        const FLASH: Duration = TestBudget::Long.timeout(true);
        const SELECTED: Duration = timeout_for_clock(REAL, FLASH, true);

        let floor = if cfg!(windows) { 5 } else { 1 };
        let real_expected = if cfg!(miri) { 480 } else { 30 };
        let flash_expected = if cfg!(miri) {
            480
        } else if cfg!(any(coverage, rtsan, target_os = "android")) {
            30
        } else {
            floor
        };
        assert_eq!(REAL, Duration::from_secs(real_expected));
        assert_eq!(FLASH, Duration::from_secs(flash_expected));
        assert_eq!(
            SELECTED,
            if kithara_platform::flash::AVAILABLE {
                FLASH
            } else {
                REAL
            }
        );
    }

    #[kithara::test]
    fn every_budget_keeps_its_mode_contract() {
        let floor = if cfg!(windows) { 5 } else { 1 };
        for (budget, real, instrumented, miri) in [
            (TestBudget::Quick, floor, 10, 60),
            (TestBudget::Long, 30, 30, 480),
            (TestBudget::Heavy, 90, 90, 480),
            (TestBudget::Network, 600, 600, 480),
        ] {
            let real_expected = if cfg!(miri) {
                miri
            } else if cfg!(any(coverage, rtsan, target_os = "android")) {
                instrumented
            } else {
                real
            };
            let flash_expected = if cfg!(miri) {
                miri
            } else if cfg!(any(coverage, rtsan, target_os = "android")) {
                instrumented
            } else {
                floor
            };
            assert_eq!(budget.timeout(false), Duration::from_secs(real_expected));
            assert_eq!(budget.timeout(true), Duration::from_secs(flash_expected));
        }
        assert_eq!(TestBudget::default(), TestBudget::Quick);
    }

    #[kithara::test]
    fn clock_timeout_requires_an_available_flash_backend() {
        for budget in [
            TestBudget::Quick,
            TestBudget::Long,
            TestBudget::Heavy,
            TestBudget::Network,
        ] {
            let real = budget.timeout(false);
            let flash = budget.timeout(true);
            let _ambient = kithara_platform::flash::ambient_scope(true);
            let available = kithara_platform::flash::ambient_snapshot();
            assert_eq!(
                timeout_for_clock(real, flash, true),
                if available { flash } else { real },
                "{budget:?}"
            );
            assert_eq!(timeout_for_clock(real, flash, false), real, "{budget:?}");
        }
    }

    #[kithara::test]
    fn from_str_parses_named_tiers_and_rejects_others() {
        for (name, expected) in [
            ("Quick", TestBudget::Quick),
            ("Long", TestBudget::Long),
            ("Heavy", TestBudget::Heavy),
            ("Network", TestBudget::Network),
        ] {
            assert_eq!(name.parse::<TestBudget>(), Ok(expected));
        }
        for invalid in ["Short", "Medium", "Unknown", "quick"] {
            assert!(invalid.parse::<TestBudget>().is_err(), "{invalid}");
        }
    }

    /// A tie is deterministic only on the virtual clock: on the real clock,
    /// time passes between the two reads.
    #[kithara::test(native, tokio, flash(true), feature = "flash")]
    async fn a_ready_result_wins_a_tie_with_the_budget() {
        let output = within_budget(Duration::ZERO, std::future::ready(7)).await;
        assert!(matches!(output, Ok(7)));
    }

    #[kithara::test(tokio)]
    async fn a_result_past_the_budget_is_refused() {
        let budget = Duration::from_millis(1);
        let past = budget + Duration::from_millis(1);
        let output = within_budget(budget, kithara_platform::time::sleep(past)).await;
        assert!(matches!(output, Err(TimeoutError)));
    }

    #[kithara::test(tokio)]
    async fn a_spent_budget_refuses_the_next_poll() {
        let budget = Duration::from_millis(1);
        let past = budget + Duration::from_millis(1);
        let mut budgeted = std::pin::pin!(within_budget(budget, std::future::pending::<()>()));
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        assert!(budgeted.as_mut().poll(&mut cx).is_pending());
        kithara_platform::time::sleep(past).await;
        assert!(matches!(
            budgeted.as_mut().poll(&mut cx),
            std::task::Poll::Ready(Err(TimeoutError))
        ));
    }
}
