use kithara_decode::InputState;

use super::*;
use crate::pipeline::source::core::OwnerPhase;

#[kithara::test(tokio)]
async fn rebuild_releases_busy_active_input_before_starting() {
    let RebuildFixture {
        drops, mut source, ..
    } = test_source(1).await;
    install_test_factory(&mut source, 2, drops.clone());

    // Swap in an active decoder whose input reports Busy so the replacement
    // path must retire it through release_input before it can rebuild.
    let input_state = Arc::new(Mutex::new(InputState::Busy));
    let mut decoder = TestDecoder::new(1, drops.clone());
    decoder.input_state = input_state.clone();
    drop(source.decode.replace_active(DecoderGeneration::new(
        Box::new(decoder),
        Some(media_info(1)),
        0,
        None,
        None,
        GaplessMode::Disabled,
    )));

    let wake = PreparationWake::install(&mut source);
    source
        .install_replacement(recreate_state(1), None)
        .expect("replacement admission");
    // First release retires Busy -> Retiring and parks the change.
    assert!(matches!(source.phase, OwnerPhase::Changing(_)));
    assert_eq!(*input_state.lock(), InputState::Retiring);

    // Second release retires Retiring -> Retired and starts the rebuild,
    // returning promptly with no seek settlement.
    assert!(
        source
            .drive_source_change()
            .expect("second release drive")
            .is_none()
    );
    assert_eq!(*input_state.lock(), InputState::Retired);

    wait_for_source_change(&mut source, &wake).await;
    assert!(matches!(source.phase, OwnerPhase::Decoding));
}

#[kithara::test(tokio)]
async fn supersede_installs_latest_command_generation() {
    let RebuildFixture {
        drops, mut source, ..
    } = test_source(1).await;
    install_test_factory(&mut source, 2, drops.clone());
    let wake = PreparationWake::install(&mut source);

    source
        .install_replacement(recreate_state(1), None)
        .expect("first admission");
    install_test_factory(&mut source, 3, drops.clone());
    source
        .install_replacement(recreate_state(1), None)
        .expect("second admission");

    wait_for_source_change(&mut source, &wake).await;

    // The latest command wins: the initial decoder is retired and the second
    // replacement's decoder stays active.
    assert!(drops.lock().contains(&1));
    assert!(!drops.lock().contains(&3));
}
