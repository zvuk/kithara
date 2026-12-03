use kithara::{
    events::TrackId,
    platform::time::Duration,
    play::Resource,
    queue::{TrackSource, Transition},
};
use kithara_test_fixtures::assets;

use super::{OfflinePlayer, OfflinePlayerOptions, asset_source};
use crate::{bufpool_ext::TestPools, waits::wait_for_loader_done};

mod consts {
    use super::Duration;

    pub(super) const BLOCK_FRAMES: usize = 512;
    pub(super) const CHANNELS: usize = 2;
    pub(super) const LOAD_TIMEOUT: Duration = Duration::from_secs(30);
    pub(super) const SAMPLE_RATE: u32 = 44_100;
}

/// Ring-buffer capacity that avoids mix-tap overflow in offline host tests.
pub const ROOMY_CAPACITY: usize = 65_536;

/// Queues `deck_source` on `harness`'s player, starts playback, and waits for loading to complete.
pub async fn load_source(
    harness: OfflinePlayer,
    deck_source: TrackSource<TestPools>,
) -> OfflinePlayer {
    let deck_id = harness
        .with_queue(move |player| {
            let deck_id = TrackId::allocate();
            player
                .append_with_id(deck_id, deck_source)
                .expect("append PCM deck");
            player
                .select(deck_id, Transition::None)
                .expect("select the item");
            player.play();
            deck_id
        })
        .await;
    wait_for_loader_done(harness.player(), deck_id, consts::LOAD_TIMEOUT)
        .await
        .expect("PCM deck loads before the first render");
    harness
}

/// Queues `deck_source` on `harness`'s player, plays it, and renders the first block.
pub async fn play_source(
    harness: OfflinePlayer,
    deck_source: TrackSource<TestPools>,
) -> OfflinePlayer {
    let harness = load_source(harness, deck_source).await;
    harness.render(consts::BLOCK_FRAMES).await;
    let _ = harness.tick_and_drain().await;
    harness
}

/// Queues the resource `make` builds on `harness`'s player, plays it, and renders the first block.
pub async fn play_resource(
    harness: OfflinePlayer,
    make: impl FnOnce() -> Resource + Send + 'static,
) -> OfflinePlayer {
    let deck_source = harness.pcm_deck((make()).into());
    play_source(harness, deck_source).await
}

/// Builds a 44.1 kHz offline player already sounding a constant half-scale WAV fixture.
pub async fn playing_harness() -> OfflinePlayer {
    let harness = OfflinePlayer::with_sample_rate(
        OfflinePlayerOptions::builder().build(),
        consts::SAMPLE_RATE,
    )
    .await;
    play_source(
        harness,
        asset_source(&assets::fixed_constant_wav_cd_half_4410()).into(),
    )
    .await
}

/// Renders `blocks` consecutive 512-frame stereo blocks, ticking and draining after each block.
pub async fn render_blocks(harness: &OfflinePlayer, blocks: usize) -> Vec<f32> {
    let mut rendered = Vec::with_capacity(blocks * consts::BLOCK_FRAMES * consts::CHANNELS);
    for _ in 0..blocks {
        rendered.extend_from_slice(&harness.render(consts::BLOCK_FRAMES).await);
        let _ = harness.tick_and_drain().await;
    }
    rendered
}
