use std::str::FromStr;

use kithara_platform::{flash::AVAILABLE, time::Duration};

/// Wall-time allowance for a test in real, Flash or Miri execution.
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

#[cfg(test)]
mod tests {
    use super::{Duration, TestBudget, timeout_for_clock};
    use crate::kithara;

    #[kithara::test]
    fn budgets_are_available_in_constants() {
        const REAL: Duration = TestBudget::Long.timeout(false);
        const FLASH: Duration = TestBudget::Long.timeout(true);
        const SELECTED: Duration = timeout_for_clock(REAL, FLASH, true);

        let floor = if cfg!(windows) { 5 } else { 1 };
        let real_expected = if cfg!(miri) { 480 } else { 30 };
        let flash_expected = if cfg!(miri) { 480 } else { floor };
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
        for (budget, real, miri) in [
            (TestBudget::Quick, floor, 60),
            (TestBudget::Long, 30, 480),
            (TestBudget::Heavy, 90, 480),
            (TestBudget::Network, 600, 480),
        ] {
            let real_expected = if cfg!(miri) { miri } else { real };
            let flash_expected = if cfg!(miri) { miri } else { floor };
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
}
