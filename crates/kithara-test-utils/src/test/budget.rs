use std::{
    future::{Future, poll_fn},
    str::FromStr,
    task::{Poll, ready},
};

use kithara_platform::{
    flash::AVAILABLE,
    sync::OnceLock,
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
    const FLASH_FLOOR_SECS: u64 = 1;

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

    /// Resolve a cached process wall budget. Miri keeps its built-in limits.
    /// Positive integer seconds override the default. Invalid values do not.
    #[must_use]
    pub fn wall_timeout(self, flash: bool) -> Duration {
        if cfg!(miri) {
            return self.timeout(flash);
        }
        let budgets = wall_budgets();
        let configured = if flash && !cfg!(any(coverage, rtsan, target_os = "android")) {
            budgets.flash
        } else {
            match self {
                Self::Quick => budgets.quick,
                Self::Long => budgets.long,
                Self::Heavy => budgets.heavy,
                Self::Network => budgets.network,
            }
        };
        self.resolve_wall(flash, configured)
    }

    /// Apply an environment override to the tier's own allowance.
    ///
    /// Under instrumentation the allowance [`Self::timeout`] documents is a
    /// floor: an override can raise it but never lower it below the headroom
    /// that mode needs. Every other mode takes the override as given.
    #[must_use]
    fn resolve_wall(self, flash: bool, configured: Option<Duration>) -> Duration {
        let allowance = self.timeout(flash);
        match configured {
            None => allowance,
            Some(configured) if cfg!(any(coverage, rtsan, target_os = "android")) => {
                configured.max(allowance)
            }
            Some(configured) => configured,
        }
    }
}

pub(super) struct WallBudgets {
    flash: Option<Duration>,
    quick: Option<Duration>,
    long: Option<Duration>,
    heavy: Option<Duration>,
    network: Option<Duration>,
}

// Resolve all environment values before the test enters an allocation-free scope.
pub(super) fn wall_budgets() -> &'static WallBudgets {
    static CACHED: OnceLock<WallBudgets> = OnceLock::new();
    CACHED.get_or_init(|| {
        let read = |name| {
            std::env::var(name)
                .ok()
                .and_then(|value| value.parse::<u64>().ok())
                .filter(|secs| *secs > 0)
                .map(Duration::from_secs)
        };
        WallBudgets {
            flash: read("KITHARA_TEST_FLASH_TIMEOUT_SECS"),
            quick: read("KITHARA_TEST_QUICK_TIMEOUT_SECS"),
            long: read("KITHARA_TEST_LONG_TIMEOUT_SECS"),
            heavy: read("KITHARA_TEST_HEAVY_TIMEOUT_SECS"),
            network: read("KITHARA_TEST_NETWORK_TIMEOUT_SECS"),
        }
    })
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

/// Poll `future` while its clock stays inside `budget`.
///
/// The budget is read, never armed. Under Flash, an armed deadline lets the
/// virtual clock jump straight to it on quiescence, expiring OS or socket waits
/// immediately. Instead, we read the clock on each poll and at completion. The
/// budget expires only when the scenario advances past it. Ready results win
/// ties; the wall deadline bounds real time.
///
/// # Errors
/// Returns [`TimeoutError`] once more than `budget` passes on the clock.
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

    #[kithara::test(platform = [default, android])]
    fn budgets_are_available_in_constants() {
        const REAL: Duration = TestBudget::Long.timeout(false);
        const FLASH: Duration = TestBudget::Long.timeout(true);
        const SELECTED: Duration = timeout_for_clock(REAL, FLASH, true);

        let floor = 1;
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

    #[kithara::test(platform = [default, android])]
    fn every_budget_keeps_its_mode_contract() {
        let floor = 1;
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

    /// An environment override can raise an instrumented budget but never lower
    /// it below the headroom `timeout` documents for that mode. Every other
    /// mode takes the override as given.
    #[kithara::test(platform = [default, android])]
    fn an_override_never_lowers_an_instrumented_budget_below_its_allowance() {
        let instrumented = cfg!(any(coverage, rtsan, target_os = "android"));
        for budget in [
            TestBudget::Quick,
            TestBudget::Long,
            TestBudget::Heavy,
            TestBudget::Network,
        ] {
            let allowance = budget.timeout(false);
            assert_eq!(
                budget.resolve_wall(false, None),
                allowance,
                "an unset override keeps the tier allowance"
            );
            let lowered = budget.resolve_wall(false, Some(Duration::from_secs(3)));
            let raised = budget.resolve_wall(false, Some(Duration::from_secs(900)));
            assert_eq!(
                lowered,
                if instrumented {
                    allowance
                } else {
                    Duration::from_secs(3)
                },
                "only an instrumented budget keeps its allowance against a lower override"
            );
            assert_eq!(
                raised,
                Duration::from_secs(900).max(allowance),
                "an override above the allowance wins in every mode"
            );
        }
    }

    /// The headroom `timeout` documents for an instrumented `Quick` budget.
    #[kithara::test(platform = [default, android])]
    fn an_instrumented_quick_budget_keeps_its_ten_second_floor() {
        if !cfg!(any(coverage, rtsan, target_os = "android")) {
            return;
        }
        assert_eq!(TestBudget::Quick.timeout(false), Duration::from_secs(10));
        assert_eq!(
            TestBudget::Quick.resolve_wall(false, Some(Duration::from_secs(3))),
            Duration::from_secs(10),
            "a global override cannot drop instrumented Quick below its floor"
        );
        assert_eq!(
            TestBudget::Quick.resolve_wall(false, Some(Duration::from_secs(20))),
            Duration::from_secs(20),
            "an override above the floor still wins"
        );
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
