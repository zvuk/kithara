#![cfg(not(target_arch = "wasm32"))]

use ::kithara::{
    platform::time::Duration,
    play::{DeckMixSettingsChange, PlayError},
    queue::{OutputMeter, QueueControl, QueueError},
};
use kithara_command::When;
use kithara_integration_tests::offline::{OfflinePlayer, offline_queue_fixture};
use kithara_test_utils::kithara;

use crate::bufpool_ext::TestPools;

const SAMPLE_RATE: u32 = 44_100;
/// Frames in one meter window at `SAMPLE_RATE`.
const WINDOW: usize = 1470;

async fn open(harness: &OfflinePlayer) -> OutputMeter<TestPools> {
    harness
        .with_queue(QueueControl::open_output_meter)
        .await
        .expect("open output meter")
}

/// Renders `frames` in blocks no longer than the harness default.
async fn render(harness: &OfflinePlayer, mut frames: usize) {
    while frames > 0 {
        let block = frames.min(512);
        harness.render(block).await;
        frames -= block;
    }
}

#[kithara::test(native, tokio, timeout(Duration::from_secs(10)), platform = all)]
async fn readers_share_one_measurement_with_independent_poll_cursors() {
    const HALF: usize = WINDOW / 2;

    let (harness, _queue) = offline_queue_fixture(SAMPLE_RATE).await;

    let mut first = open(&harness).await;
    assert_eq!(first.poll(), None);
    render(&harness, WINDOW - 1).await;
    assert_eq!(first.latest(), None, "no complete window yet");
    assert_eq!(first.poll(), None);
    harness.render(1).await;
    assert_eq!(
        first.latest(),
        Some([0.0; 2]),
        "silence is a measured window"
    );
    assert_eq!(first.latest(), first.latest(), "latest never consumes");
    assert_eq!(first.poll(), Some([0.0; 2]));
    assert_eq!(first.poll(), None, "one poll per window");
    let activation = harness.deck_snapshot().output_meter.expect("window");

    render(&harness, HALF).await;
    let mut second = open(&harness).await;
    assert_eq!(
        second.poll(),
        Some([0.0; 2]),
        "a new reader's first poll returns the available window"
    );
    render(&harness, WINDOW - HALF).await;
    let next = harness.deck_snapshot().output_meter.expect("next window");
    assert_eq!(
        next.activation, activation.activation,
        "opening kept the activation"
    );
    assert_eq!(
        next.sequence,
        activation.sequence + 1,
        "opening a second reader kept the running window"
    );
    assert_eq!(second.poll(), Some([0.0; 2]));
    assert_eq!(second.poll(), None);
    assert_eq!(
        first.poll(),
        Some([0.0; 2]),
        "the other cursor is independent"
    );

    render(&harness, HALF).await;
    first.close();
    first.close();
    assert_eq!(first.latest(), None, "a closed reader reads nothing");
    assert_eq!(first.poll(), None);
    render(&harness, WINDOW - HALF).await;
    let kept = harness.deck_snapshot().output_meter.expect("kept window");
    assert_eq!(kept.activation, activation.activation);
    assert_eq!(
        kept.sequence,
        next.sequence + 1,
        "closing one of two kept the window"
    );
    assert_eq!(second.poll(), Some([0.0; 2]));

    drop(second);
    harness
        .with_queue(QueueControl::tick)
        .await
        .expect("owner pass");
    for _ in 0..3 {
        render(&harness, WINDOW).await;
        assert!(
            harness.deck_snapshot().output_meter.is_none(),
            "the last release stops the deck measuring"
        );
    }

    let mut resumed = open(&harness).await;
    render(&harness, WINDOW - 1).await;
    assert_eq!(resumed.poll(), None, "reopening starts a fresh activation");
    harness.render(1).await;
    assert_eq!(resumed.poll(), Some([0.0; 2]));
    let fresh = harness.deck_snapshot().output_meter.expect("fresh window");
    assert_ne!(fresh.activation, activation.activation);
    drop(resumed);
    harness.close().await;
}

#[kithara::test(native, tokio, timeout(Duration::from_secs(10)), platform = all)]
async fn a_reader_that_misses_windows_reads_only_the_latest() {
    let (harness, _queue) = offline_queue_fixture(SAMPLE_RATE).await;

    let mut prompt = open(&harness).await;
    render(&harness, WINDOW).await;
    let first = harness.deck_snapshot().output_meter.expect("first window");
    assert_eq!(prompt.poll(), Some([0.0; 2]));

    let mut slow = open(&harness).await;
    assert_eq!(
        slow.poll(),
        Some([0.0; 2]),
        "a new reader's first poll returns the available window"
    );
    assert_eq!(slow.poll(), None);

    render(&harness, WINDOW * 3).await;
    let newest = harness.deck_snapshot().output_meter.expect("newest window");
    assert_eq!(newest.activation, first.activation);
    assert_eq!(
        newest.sequence,
        first.sequence + 3,
        "three windows completed between the slow reader's polls"
    );

    assert_eq!(
        slow.poll(),
        Some([0.0; 2]),
        "the next poll returns the latest window"
    );
    assert_eq!(slow.poll(), None, "the windows it missed are not held");
    assert_eq!(
        prompt.poll(),
        Some([0.0; 2]),
        "another reader's cursor is unchanged"
    );
    assert_eq!(prompt.poll(), None);

    drop(slow);
    drop(prompt);
    harness.close().await;
}

#[kithara::test(native, tokio, timeout(Duration::from_secs(10)), platform = all)]
async fn last_release_under_deck_backpressure_stops_the_measurement() {
    let (harness, _queue) = offline_queue_fixture(SAMPLE_RATE).await;
    let reader = open(&harness).await;
    render(&harness, WINDOW).await;
    assert_eq!(reader.latest(), Some([0.0; 2]));

    let filled = harness
        .with_queue(move |queue| {
            let mut filled = 0;
            while queue
                .mix(When::Next, DeckMixSettingsChange::Muted(filled % 2 == 0))
                .is_ok()
            {
                filled += 1;
            }
            drop(reader);
            queue.tick()?;
            let still_full = queue.mix(When::Next, DeckMixSettingsChange::Muted(false));
            assert!(
                matches!(still_full, Err(QueueError::Play(PlayError::Full("deck")))),
                "the release reached the owner while the deck inbox was full: {still_full:?}"
            );
            Ok::<_, QueueError>(filled)
        })
        .await
        .expect("fill the deck inbox and release the reader");
    assert!(filled > 0);

    render(&harness, WINDOW).await;
    for _ in 0..3 {
        render(&harness, WINDOW).await;
        assert!(
            harness.deck_snapshot().output_meter.is_none(),
            "the owner retired the activation once the inbox had room"
        );
    }
    harness.close().await;
}

#[kithara::test(native, tokio, timeout(Duration::from_secs(10)), platform = all)]
async fn readers_read_nothing_after_queue_shutdown_and_release_without_the_owner() {
    let (harness, _queue) = offline_queue_fixture(SAMPLE_RATE).await;
    let mut kept = open(&harness).await;
    let dropped = open(&harness).await;
    render(&harness, WINDOW).await;
    assert_eq!(kept.latest(), Some([0.0; 2]));

    harness
        .with_queue(QueueControl::close)
        .await
        .expect("close queue");
    assert_eq!(
        kept.latest(),
        None,
        "a closed queue invalidates its readers"
    );
    assert_eq!(kept.poll(), None);
    assert!(matches!(
        harness.with_queue(QueueControl::open_output_meter).await,
        Err(QueueError::Play(PlayError::Closed))
    ));
    drop(dropped);

    harness.close().await;
    assert_eq!(kept.poll(), None);
    kept.close();
    drop(kept);
}
