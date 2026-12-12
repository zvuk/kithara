#![cfg(all(not(target_arch = "wasm32"), feature = "flash"))]

use std::time::Instant as RealInstant;

use kithara_platform::{
    thread,
    time::{Duration, Instant},
};
use kithara_test_utils::kithara;

#[kithara::test(native)]
fn a_sync_test_body_holds_the_virtual_clock_while_it_works() {
    let started = Instant::now();
    let sleeper = thread::spawn(|| thread::sleep(Duration::from_secs(1)));
    let working = RealInstant::now();
    while working.elapsed() < Duration::from_millis(50) {
        std::hint::spin_loop();
    }
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "the clock passed a parked deadline while the test body was still working"
    );
    sleeper.join().expect("sleeper thread must finish");
}
