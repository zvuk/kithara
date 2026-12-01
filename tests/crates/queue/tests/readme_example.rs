use kithara::queue::{NavigationState, PlaybackOrder, RepeatMode};

#[kithara::test(native)]
fn readme_queue_example() {
    let mut nav = NavigationState::new(8);
    assert_eq!(nav.playback_order(), PlaybackOrder::Sequential);
    assert_eq!(nav.history_limit(), 8);

    nav.set_repeat(RepeatMode::All);
    assert_eq!(nav.repeat_mode(), RepeatMode::All);
}
