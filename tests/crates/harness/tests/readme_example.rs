use kithara::platform::CancelScope;

#[kithara::test(native)]
fn readme_harness_example() {
    let scope = CancelScope::new(None);
    let child = scope.token().child();
    assert!(!child.is_cancelled());

    scope.cancel();
    assert!(child.is_cancelled());
}
