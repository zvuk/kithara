use std::hint;

use kithara::platform::{
    time::{Duration, WallInstant, sleep},
    tokio::task::{spawn_blocking, yield_now},
};
use kithara_test_utils::TestBudget;

fn resolved_wall_budget(budget: TestBudget) -> Duration {
    kithara_test_utils::test::timeout_for_clock(
        budget.wall_timeout(false),
        budget.wall_timeout(true),
        true,
    )
}

fn spin_for(duration: Duration) {
    let _permit = kithara_test_utils::no_block::permit();
    let deadline = WallInstant::now() + duration;
    while WallInstant::now() < deadline {
        hint::spin_loop();
    }
}

fn spin_past_wall_budget(budget: TestBudget) {
    spin_for(resolved_wall_budget(budget) + Duration::from_millis(150));
}

#[kithara::test(native, timeout(Quick))]
#[serial_test::serial]
#[should_panic(expected = "timed out")]
fn sync_infinite_loop_is_killed_by_timeout() {
    loop {
        hint::spin_loop();
    }
}

#[kithara::test(tokio, timeout(Quick))]
#[serial_test::serial]
#[cfg_attr(not(target_arch = "wasm32"), should_panic(expected = "timed out"))]
#[cfg_attr(target_arch = "wasm32", should_panic)]
async fn async_infinite_loop_is_killed_by_timeout() {
    loop {
        yield_now().await;
    }
}

#[kithara::test(tokio, timeout(Quick))]
#[serial_test::serial]
#[cfg_attr(not(target_arch = "wasm32"), should_panic(expected = "timed out"))]
#[cfg_attr(target_arch = "wasm32", should_panic)]
async fn async_spawn_blocking_zombie_is_killed_by_timeout() {
    let _handle = spawn_blocking(|| {
        loop {
            hint::spin_loop();
        }
    })
    .await;
}

#[kithara::test(tokio, timeout(Quick))]
#[serial_test::serial]
#[cfg_attr(
    not(target_arch = "wasm32"),
    should_panic(expected = "timed out after")
)]
#[cfg_attr(target_arch = "wasm32", should_panic)]
async fn async_single_slow_poll_is_killed_by_timeout() {
    spin_past_wall_budget(TestBudget::Quick);
}

/// Under an elevated wall budget (`>= 2s`), spinning past one second
/// completes without triggering a premature `1s` timeout.
#[kithara::test(tokio, timeout(Quick))]
#[serial_test::serial]
async fn async_wall_budget_allows_spin_within_configured_allowance() {
    let wall = resolved_wall_budget(TestBudget::Quick);
    let spin = if wall >= Duration::from_secs(2) {
        Duration::from_millis(1_150)
    } else {
        Duration::from_millis(200)
    };
    spin_for(spin);
}

/// Under Flash the tier bounds the scenario on the virtual clock: a three
/// second scenario fits the `Long` deadline and costs no wall time.
#[kithara::test(native, tokio, timeout(Long), flash(true), feature = "flash")]
#[serial_test::serial]
async fn a_long_scenario_outlives_one_virtual_second_under_flash() {
    sleep(Duration::from_secs(3)).await;
}

/// The scenario deadline uses the virtual clock. A `Long` scenario running
/// past thirty virtual seconds stops at thirty in no wall time.
#[kithara::test(native, tokio, timeout(Long), flash(true), feature = "flash")]
#[serial_test::serial]
#[should_panic(expected = "timed out after 30s")]
async fn a_long_scenario_is_cut_off_at_its_tier_deadline_in_virtual_time() {
    sleep(Duration::from_secs(31)).await;
}

#[kithara::flash(false)]
async fn real_sleep() {
    sleep(Duration::from_millis(40)).await;
}

/// The tier reads the virtual clock instead of arming it. A scenario parked
/// on a real timer spends wall time without moving to its deadline.
#[kithara::test(native, tokio, timeout(Quick))]
#[serial_test::serial]
async fn a_scenario_parked_in_real_time_is_not_moved_to_its_deadline() {
    real_sleep().await;
}

/// The tier buys no wall time under Flash. An async body spinning past the
/// Flash wall budget stops at that budget, ignoring `Long`.
#[kithara::test(native, tokio, timeout(Long), flash(true), feature = "flash")]
#[serial_test::serial]
#[should_panic(expected = "timed out after")]
async fn async_long_tier_spends_no_more_than_one_second_of_wall_time_under_flash() {
    spin_past_wall_budget(TestBudget::Long);
}

/// The same for a sync body: its deadline is the Flash wall budget.
#[kithara::test(native, timeout(Long), flash(true), feature = "flash")]
#[serial_test::serial]
#[should_panic(expected = "timed out after")]
fn sync_long_tier_spends_no_more_than_one_second_of_wall_time_under_flash() {
    spin_past_wall_budget(TestBudget::Long);
}
