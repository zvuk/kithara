use kithara_test_utils::kithara;

type TestResult = Result<(), &'static str>;
type Unit = ();

#[kithara::test(native, timeout(Quick))]
#[kithara::hang_watchdog]
fn aliased_result() -> TestResult {
    hang_tick!();
    Ok(())
}

#[kithara::test(native, timeout(Quick))]
fn nested_result() -> Result<TestResult, &'static str> {
    Ok(Ok(()))
}

#[kithara::test(native, timeout(Quick))]
#[kithara::hang_watchdog]
fn opaque_termination() -> impl std::process::Termination {
    hang_tick!();
}

#[kithara::test(native, timeout(Quick))]
fn nested_opaque_result() -> Result<(), impl std::fmt::Debug> {
    Ok::<(), std::rc::Rc<str>>(())
}

#[kithara::test(native, serial, timeout(Quick))]
#[case::first(1)]
#[case::second(2)]
fn opaque_non_send_result(
    #[case] value: u8,
) -> impl std::process::Termination + std::fmt::Debug + use<> {
    assert!(value > 0);
    Ok::<(), std::rc::Rc<str>>(())
}

#[kithara::test(serial, timeout(Quick))]
#[cfg_attr(any(), should_panic)]
fn inactive_should_panic() -> TestResult {
    Ok(())
}

#[kithara::test(serial, timeout(Quick))]
#[cfg_attr(all(), should_panic(expected = "body panic"))]
fn active_should_panic_accepts_unit_alias() -> Unit {
    panic!("body panic");
}

#[kithara::test(native, serial, soft_fail("expected"), timeout(Quick))]
fn native_serial_soft_fail() {}

#[kithara::test(serial, soft_fail("expected"), timeout(Quick))]
fn dual_serial_soft_fail() {}

#[kithara::test(soft_fail("expected"), timeout(Quick))]
fn sync_soft_fail() {}

#[kithara::test(
    native,
    browser,
    serial,
    soft_fail("expected"),
    timeout(Quick),
    cfg(not(target_arch = "wasm32"))
)]
fn browser_native_serial_soft_fail() {}
