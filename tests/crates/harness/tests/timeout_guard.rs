use std::hint;

use kithara::platform::{
    time::{Duration, WallInstant},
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
