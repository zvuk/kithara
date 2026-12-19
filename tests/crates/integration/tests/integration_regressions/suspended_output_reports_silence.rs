#![cfg(not(target_arch = "wasm32"))]

use kithara::play::InterruptionKind;
use kithara_integration_tests::offline::{
    OfflinePlayer, OfflinePlayerOptions, append_source_loaded,
};
use kithara_test_fixtures::assets;

const SAMPLE_RATE: u32 = 44_100;
const BLOCK_FRAMES: usize = 512;
const WARMUP_BLOCKS: usize = 8;

/// A platform interruption stops callbacks below the engine.
/// The RT processor cannot see or report it, leaving published values frozen.
/// Rendering nothing models the outage; the next render models recovery.
#[kithara::test(tokio)]
async fn a_suspended_output_reports_silence_until_the_rt_processor_runs_again() {
    let harness = loaded_harness().await;
    assert_eq!(harness.player().rate(), 1.0);
    assert!(harness.player().is_playing());

    harness
        .with_queue(move |player| {
            player
                .notify_interruption(InterruptionKind::Began)
                .expect("begin interruption")
        })
        .await;
    assert_eq!(
        harness.player().rate(),
        0.0,
        "a suspended output publishes no rate of its own, and nothing is audible"
    );
    assert!(
        !harness.player().is_playing(),
        "playback cannot be playing while the platform holds the output"
    );

    // Ending the interruption is not the output coming back: the system hands
    // it over, the stream rebuild takes it, and until the processor runs the
    // last thing it published still describes an output that is gone.
    harness
        .with_queue(move |player| {
            player
                .notify_interruption(InterruptionKind::Ended {
                    should_resume: true,
                })
                .expect("end interruption")
        })
        .await;
    assert_eq!(
        harness.player().rate(),
        0.0,
        "an interruption that has ended does not by itself drive the output"
    );

    // The first block past the interruption counts itself as it starts and
    // publishes as it ends. A reader cannot tell it from a block still
    // rendering, which would hand back what the output published before the
    // interruption: a pause sent before it would read as resumed playback.
    let _ = harness.render(BLOCK_FRAMES).await;
    assert_eq!(
        harness.player().rate(),
        0.0,
        "the first block past the interruption may still be publishing when a reader looks"
    );

    let _ = harness.render(BLOCK_FRAMES).await;
    assert_eq!(
        harness.player().rate(),
        1.0,
        "once the next block starts the first one has published, and the processor speaks for itself"
    );

    harness.close().await;
}

async fn loaded_harness() -> OfflinePlayer {
    let harness =
        OfflinePlayer::with_sample_rate(OfflinePlayerOptions::builder().build(), SAMPLE_RATE).await;
    let deck_source = assets::constant_half_wav_default()
        .path()
        .expect("prepared float WAV has a store path")
        .to_str()
        .expect("UTF-8 fixture path")
        .to_owned();
    let deck_id = append_source_loaded(&harness, harness.player(), deck_source).await;
    harness
        .with_queue(move |player| {
            player
                .select(deck_id, kithara::queue::Transition::None)
                .expect("select the item");
            player.play();
        })
        .await;

    for _ in 0..WARMUP_BLOCKS {
        let _ = harness.render(BLOCK_FRAMES).await;
        let _ = harness.tick_and_drain().await;
    }
    harness
}
