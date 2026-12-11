#![forbid(unsafe_code)]
#![cfg(not(target_arch = "wasm32"))]

//! Regression: the on-device "track doesn't start" livelock.
//!
//! Field signature (two HE-AAC-v2 zvuk tracks): the reader parks right after
//! the init segment, `current_variant` stays pinned at 0, and the bandwidth
//! controller re-emits `Stay { BufferTooLowForUpSwitch }` on every tick while
//! the switch never lands — a livelock.
//!
//! Root (codec-agnostic, upstream of the decoder): the active variant's first
//! media segment is withheld, so `download_head` never advances and
//! `buffer_ahead` is pinned at `0`. The ABR up-switch buffer-too-low gate then
//! returns `Stay` on every tick even though the throughput estimate trivially
//! justifies a faster variant — no decision, no pending switch, no escape. The
//! gate's premise ("staying grows the buffer") is false for a variant that
//! delivers nothing.
//!
//! Fix: the HLS stall detector (`on_slow` → slot SLOW flag →
//! `segment_stalled_at_boundary`) flags the variant non-viable in `AbrState`
//! (`mark_escape`); `evaluate()` then excludes it from candidacy and skips the
//! buffer gate, producing an `EscapeStalled` up-switch that commits off the
//! existing boundary path.
//!
//! Deterministic trigger: variant 0 (the `auto(0)` start variant) has its
//! first media segment withheld far longer than the test budget while variants
//! 1/2 stay instant and the playlists/init fetch fast — the cached-playlist /
//! inflated-estimate shape that makes the controller want a higher variant
//! immediately. A healthy player escapes to a faster variant and decodes audio.
//!
//! Acceptance gates, bus-independent (HLS abr/downloader events ride a
//! track-scoped child bus and are not mirrored to `Audio::events()` on the
//! direct-`Audio`/no-queue path, so a typed-event assertion cannot observe
//! them here):
//!   1. Functional: variant 0 / segment 0 never arrives, so decoding
//!      `MIN_CHUNKS` with non-zero PCM frames is impossible WITHOUT switching
//!      to another variant.
//!   2. Mechanism: the live `AbrState` leaves variant 0. With `buffer_ahead`
//!      pinned at 0, the buffer-too-low gate bars every normal up-switch, so
//!      the ONLY decision that can move off variant 0 is `EscapeStalled` —
//!      `current_variant != 0` and drained chunk variants therefore pin the
//!      fix specifically.
//!   3. Progress: the default two-second downloader soft timeout remains
//!      load-bearing (virtual elapsed through open ≥ 2 s). Under Flash the
//!      modeled fixture must finish the whole scenario in under one wall
//!      second. The rejected readiness-only patch that waited on the first
//!      `OutputAvailable` after `load()` is not this proof — it left both
//!      clocks at ~2.1 s wall and is not reintroduced here.
use std::num::NonZeroUsize;

use kithara::{
    assets::{AssetStore, StorageBackend},
    audio::{AudioConfig, AudioRead, AudioSession, ChunkOutcome},
    decode::DecoderBackend,
    hls::{Hls, HlsConfig},
    platform::{
        flash,
        time::{Duration, Instant, WallInstant},
        tokio::task::spawn_blocking,
    },
    play::{PlayWorker, PlayWorkerConfig, TrackConfig},
};
use kithara_integration_tests::{
    HlsFixtureBuilder, TestServerHelper, auto,
    bufpool_ext::{TestPools, pools},
    fixture_protocol::DelayRule,
};
use url::Url;

mod consts {
    use super::Duration;

    pub(super) const VARIANT_COUNT: usize = 3;
    pub(super) const SEGMENTS_PER_VARIANT: usize = 8;
    pub(super) const SEGMENT_DURATION_S: f64 = 2.0;
    /// Variant 0 cheapest so `auto(0)` starts there and even a modest
    /// throughput estimate justifies an up-switch off it.
    pub(super) const BANDWIDTHS: [u64; 3] = [48_000, 512_000, 2_048_000];
    /// Withhold variant 0 / segment 0 far longer than the whole test —
    /// effectively "this segment never arrives".
    pub(super) const STALL_MS: u64 = 600_000;
    /// Chunks that prove real playback advanced past startup.
    pub(super) const MIN_CHUNKS: usize = 10;
    /// Default [`DownloaderConfig::soft_timeout`]: the stall detector must
    /// still wait this virtual interval before `EscapeStalled`.
    pub(super) const SOFT_TIMEOUT: Duration = Duration::from_secs(2);
    /// Drain budget. A healthy escape fills the ring in well under a second;
    /// the livelock spins on `Pending` for the whole window.
    pub(super) const DRAIN_BUDGET: Duration = Duration::from_secs(10);
    /// Flash wall bound for the complete modeled scenario.
    pub(super) const FLASH_WALL_BUDGET: Duration = Duration::from_secs(1);
}

#[kithara::test(tokio, native, serial, timeout(Duration::from_secs(40)))]
#[case::symphonia(platform = not(android), DecoderBackend::Symphonia)]
#[case::android(platform = android, DecoderBackend::default())]
#[case::apple(platform = apple, DecoderBackend::Apple)]
async fn abr_escapes_stalled_initial_variant(
    #[case] backend: DecoderBackend,
    #[future(awt)] stalled_hls: (TestServerHelper, Url),
) {
    let (helper, url) = stalled_hls;
    let pools = pools();
    let worker = PlayWorker::new(PlayWorkerConfig::builder(pools.clone()).build());
    let store = AssetStore::builder(pools.clone())
        .backend(StorageBackend::Memory)
        .cache_capacity(NonZeroUsize::new(64).expect("nonzero"))
        .build();

    let hls_config = HlsConfig::for_url(url)
        .downloader(helper.modeled_downloader())
        .store(store)
        .pools(pools)
        .initial_abr_mode(auto(0))
        .build();
    let config = (
        AudioConfig::<Hls<TestPools>>::for_stream(hls_config)
            .decoder(
                kithara::audio::AudioDecoderConfig::builder()
                    .backend(backend)
                    .build(),
            )
            .build(),
        TrackConfig::builder().block_on_underrun(true).build(),
    );
    // Soft-timeout progress is owned by the open/preload receipt: the stalled
    // variant 0 fetch must cross the default 2 s detector before EscapeStalled
    // can admit a deliverable variant's decoded preload.
    let proof_wall = WallInstant::now();
    let proof_virtual = Instant::now();
    let mut audio = kithara_integration_tests::mock::load_audio(&worker, config)
        .await
        .expect("audio creation");
    let load_virtual = proof_virtual.elapsed();

    // Clone the live ABR handle to read `current_variant` after the drain —
    // the `Arc<AbrState>` it holds outlives `audio` (dropped inside the
    // blocking closure), so the read reflects the last committed variant.
    let abr = audio.abr_handle();

    // Offline-pull drain on a dedicated thread (`block_on_underrun`): a ring
    // underrun blocks in the engine-aware park (`ThreadWake::wait_timeout`) instead of
    // returning `Pending`, so this thread yields the CPU to the current-thread
    // runtime that drives the HLS fetch/scheduler tasks. A sleep-poll loop is
    // the wrong pattern here: under the flash virtual clock `thread::sleep`
    // collapses to ~0 real time, so the poll loop busy-spins and starves the
    // runtime's in-flight segment fetch — the escape commits and the recreate
    // starts, but the new variant's bytes never land. The engine-aware park is
    // the canonical offline-consumer contract (pull, never sleep-poll).
    let drained = spawn_blocking(move || {
        let deadline = Instant::now() + consts::DRAIN_BUDGET;
        let mut chunks = 0usize;
        let mut frames = 0u64;
        let mut escaped_chunks = 0usize;
        while chunks < consts::MIN_CHUNKS && Instant::now() < deadline {
            match AudioRead::next_chunk(&mut audio) {
                Ok(ChunkOutcome::Chunk(chunk)) => {
                    chunks += 1;
                    frames += u64::from(chunk.meta.frames);
                    if chunk.meta.variant_index.is_some_and(|variant| variant != 0) {
                        escaped_chunks += 1;
                    }
                }
                Ok(ChunkOutcome::Eof { .. } | ChunkOutcome::Pending { .. }) => break,
                Err(e) => panic!("decode error: {e}"),
            }
        }
        (chunks, frames, escaped_chunks)
    })
    .await
    .expect("drain join");
    let (drained, frames, escaped_chunks) = drained;

    let final_variant = abr
        .as_ref()
        .and_then(kithara::abr::AbrHandle::current_variant_index);
    let flash = flash::ambient_snapshot();
    let wall = proof_wall.elapsed();

    assert!(
        load_virtual >= consts::SOFT_TIMEOUT,
        "default two-second soft timeout must remain load-bearing through open: \
         load_virtual={load_virtual:?}. backend={backend:?}.",
    );
    assert!(
        drained >= consts::MIN_CHUNKS,
        "variant 0 / segment 0 is withheld and the player could not switch to a \
         deliverable variant — decoded only {drained} chunks (expected >= {min}). \
         The buffer-too-low up-switch gate blocks every tick (buffer_ahead pinned \
         at 0 on the non-delivering variant) so no EscapeStalled decision is \
         produced. final_variant={final_variant:?}. backend={backend:?}.",
        min = consts::MIN_CHUNKS,
    );
    assert!(
        frames > 0,
        "EscapeStalled playback must deliver PCM frames, got {frames} across \
         {drained} chunks. final_variant={final_variant:?}. backend={backend:?}.",
    );
    assert!(
        final_variant.is_some_and(|v| v != 0),
        "decoded {drained} chunks but ABR never left variant 0 \
         (final_variant={final_variant:?}) — the chunks must come from a \
         deliverable variant via the EscapeStalled switch, not from reading past \
         the withheld segment on variant 0. backend={backend:?}.",
    );
    assert!(
        escaped_chunks >= consts::MIN_CHUNKS,
        "decoded PCM must name the escaped variant on every retained chunk: \
         escaped_chunks={escaped_chunks}, drained={drained}, \
         final_variant={final_variant:?}. backend={backend:?}.",
    );
    if flash {
        assert!(
            wall < consts::FLASH_WALL_BUDGET,
            "modeled stalled-ABR open, escape and PCM drain must finish below one \
             wall second under Flash: wall={wall:?}, load_virtual={load_virtual:?}, \
             frames={frames}. backend={backend:?}.",
        );
    }
}

#[kithara::fixture]
async fn stalled_hls() -> (TestServerHelper, Url) {
    let helper = TestServerHelper::new().await;
    let builder = HlsFixtureBuilder::new()
        .variant_count(consts::VARIANT_COUNT)
        .segments_per_variant(consts::SEGMENTS_PER_VARIANT)
        .segment_duration_secs(consts::SEGMENT_DURATION_S)
        .variant_bandwidths(consts::BANDWIDTHS.to_vec())
        .packaged_audio_aac_lc(44_100, 2)
        .push_delay_rule(DelayRule {
            variant: Some(0),
            segment_eq: Some(0),
            delay_ms: consts::STALL_MS,
            ..Default::default()
        });
    let url = helper
        .create_hls(builder)
        .await
        .expect("create HLS fixture")
        .master_url();

    (helper, url)
}
