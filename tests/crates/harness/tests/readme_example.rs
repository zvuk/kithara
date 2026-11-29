use kithara::platform::CancelToken;

#[kithara::test(native)]
fn readme_harness_example() {
    let token = CancelToken::root();
    let child = token.child();
    assert!(!child.is_cancelled());
}
