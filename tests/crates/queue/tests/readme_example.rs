use kithara::queue::Transition;

#[kithara::test(native)]
fn readme_queue_example() {
    assert_eq!(Transition::None, Transition::None);
}
