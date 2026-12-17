use std::hint;

use kithara::platform::{
    time::{Duration, WallInstant, sleep},
    tokio::task::{spawn_blocking, yield_now},
};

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
    should_panic(expected = "timed out after 1s")
)]
#[cfg_attr(target_arch = "wasm32", should_panic)]
async fn async_single_slow_poll_is_killed_by_timeout() {
    let _permit = kithara_test_utils::no_block::permit();
    let deadline = WallInstant::now() + Duration::from_millis(1_150);
    while WallInstant::now() < deadline {
        hint::spin_loop();
    }
}

/// Under Flash the tier bounds the scenario on the virtual clock: a three
/// second scenario fits the `Long` deadline and costs no wall time.
#[kithara::test(native, tokio, timeout(Long), flash(true), feature = "flash")]
#[serial_test::serial]
async fn a_long_scenario_outlives_one_virtual_second_under_flash() {
    sleep(Duration::from_secs(3)).await;
}

/// The scenario deadline is the virtual clock's own: a `Long` scenario that
/// runs past thirty virtual seconds is cut off at thirty, in no wall time.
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

/// The tier is read off the virtual clock, never armed on it: a scenario parked
/// on a real timer spends wall time and is not moved to its deadline.
#[kithara::test(native, tokio, timeout(Quick))]
#[serial_test::serial]
async fn a_scenario_parked_in_real_time_is_not_moved_to_its_deadline() {
    real_sleep().await;
}

/// The tier buys no wall time under Flash: an async body that spins past a
/// second is cut off at one second of wall time, not at the `Long` allowance.
#[kithara::test(native, tokio, timeout(Long), flash(true), feature = "flash")]
#[serial_test::serial]
#[should_panic(expected = "timed out after 1s")]
async fn async_long_tier_spends_no_more_than_one_second_of_wall_time_under_flash() {
    let _permit = kithara_test_utils::no_block::permit();
    let deadline = WallInstant::now() + Duration::from_millis(1_150);
    while WallInstant::now() < deadline {
        hint::spin_loop();
    }
}

/// The same for a sync body: its deadline is real time, one second under Flash.
#[kithara::test(native, timeout(Long), flash(true), feature = "flash")]
#[serial_test::serial]
#[should_panic(expected = "timed out after 1s")]
fn sync_long_tier_spends_no_more_than_one_second_of_wall_time_under_flash() {
    let _permit = kithara_test_utils::no_block::permit();
    let deadline = WallInstant::now() + Duration::from_millis(1_150);
    while WallInstant::now() < deadline {
        hint::spin_loop();
    }
}
