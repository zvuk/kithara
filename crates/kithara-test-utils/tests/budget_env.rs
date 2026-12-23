#![cfg(all(not(target_arch = "wasm32"), not(miri)))]

use std::process::Command;

use assert_no_alloc::{AllocDisabler, assert_no_alloc};
use kithara_platform::time::Duration;
use kithara_test_utils::TestBudget;

#[global_allocator]
static ALLOCATOR: AllocDisabler = AllocDisabler;

const ENV: [&str; 5] = [
    "KITHARA_TEST_FLASH_TIMEOUT_SECS",
    "KITHARA_TEST_QUICK_TIMEOUT_SECS",
    "KITHARA_TEST_LONG_TIMEOUT_SECS",
    "KITHARA_TEST_HEAVY_TIMEOUT_SECS",
    "KITHARA_TEST_NETWORK_TIMEOUT_SECS",
];

#[test]
fn wall_budgets_follow_the_process_environment() {
    if let Ok(value) = std::env::var("KITHARA_BUDGET_TEST_CASE") {
        kithara_test_utils::test::setup_tracing();
        let override_secs = value.parse::<u64>().ok().filter(|secs| *secs > 0);
        for (index, tier) in [
            TestBudget::Quick,
            TestBudget::Long,
            TestBudget::Heavy,
            TestBudget::Network,
        ]
        .into_iter()
        .enumerate()
        {
            for flash in [false, true] {
                let expected = override_secs.map_or_else(
                    || tier.timeout(flash).as_secs(),
                    |secs| {
                        secs + if flash && !cfg!(any(coverage, rtsan, target_os = "android")) {
                            0
                        } else {
                            index as u64 + 1
                        }
                    },
                );
                let timeout = assert_no_alloc(|| tier.wall_timeout(flash));
                assert_eq!(timeout, Duration::from_secs(expected));
            }
        }
        return;
    }
    for value in ["unset", "3", "0", "invalid", "18446744073709551616"] {
        let mut command = Command::new(std::env::current_exe().expect("test executable"));
        command.args(["--exact", "wall_budgets_follow_the_process_environment"]);
        command.env("KITHARA_BUDGET_TEST_CASE", value);
        for (index, name) in ENV.into_iter().enumerate() {
            command.env_remove(name);
            if value != "unset" {
                command.env(
                    name,
                    value
                        .parse::<u64>()
                        .ok()
                        .filter(|secs| *secs > 0)
                        .map_or_else(
                            || value.to_owned(),
                            |secs| (secs + index as u64).to_string(),
                        ),
                );
            }
        }
        assert!(
            command.status().expect("run budget child").success(),
            "{value}"
        );
    }
}

#[test]
fn hard_timeout_report_returns_while_stderr_is_locked() {
    let stderr = std::io::stderr();
    let locked = stderr.lock();
    let (returned, result) = std::sync::mpsc::channel();
    let caller = std::thread::spawn(move || {
        let note =
            kithara_test_utils::hang::record_test_hang("hard-timeout", "locked stderr regression");
        returned.send(note).expect("report hard-timeout handoff");
    });
    let outcome = result.recv_timeout(Duration::from_secs(1));
    drop(locked);
    caller.join().expect("hard-timeout caller");
    assert_eq!(outcome, Ok(None), "stderr blocked the abort path");
}
