#![forbid(unsafe_code)]
#![cfg(not(target_arch = "wasm32"))]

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
    pub(super) const BANDWIDTHS: [u64; 3] = [48_000, 512_000, 2_048_000];
    pub(super) const STALL_MS: u64 = 600_000;
    pub(super) const MIN_CHUNKS: usize = 10;
    pub(super) const SOFT_TIMEOUT: Duration = Duration::from_secs(2);
    pub(super) const DRAIN_BUDGET: Duration = Duration::from_secs(10);
    pub(super) const FLASH_WALL_BUDGET: Duration = Duration::from_secs(1);
}

#[kithara::test(tokio, native, serial, timeout(Heavy))]
#[case::symphonia(platform = not(android), DecoderBackend::Symphonia)]
#[case::android(platform = android, DecoderBackend::default())]
#[case::apple(platform = apple, DecoderBackend::Apple)]
async fn abr_escapes_stalled_initial_variant(#[case] backend: DecoderBackend) {
    let proof_wall = WallInstant::now();
    let (helper, url) = stalled_hls().await;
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
    let proof_virtual = Instant::now();
    let mut audio = kithara_integration_tests::mock::load_audio(&worker, config)
        .await
        .expect("audio creation");
    let load_virtual = proof_virtual.elapsed();

    let abr = audio.abr_handle();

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

    assert!(
        load_virtual >= consts::SOFT_TIMEOUT,
        "default two-second soft timeout must remain load-bearing through open: \
         load_virtual={load_virtual:?}. backend={backend:?}.",
    );
    assert!(
        drained >= consts::MIN_CHUNKS,
        "variant 0 / segment 0 is withheld and the player could not switch to a \
         deliverable variant - decoded only {drained} chunks (expected >= {min}). \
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
         (final_variant={final_variant:?}) - the chunks must come from a \
         deliverable variant via the EscapeStalled switch, not from reading past \
         the withheld segment on variant 0. backend={backend:?}.",
    );
    assert!(
        escaped_chunks >= consts::MIN_CHUNKS,
        "decoded PCM must name the escaped variant on every retained chunk: \
         escaped_chunks={escaped_chunks}, drained={drained}, \
         final_variant={final_variant:?}. backend={backend:?}.",
    );
    drop(abr);
    spawn_blocking(move || {
        worker
            .shutdown_and_join()
            .expect("stalled-ABR worker teardown");
    })
    .await
    .expect("worker teardown join");
    drop(helper);
    let wall = proof_wall.elapsed();
    if flash {
        assert!(
            wall < consts::FLASH_WALL_BUDGET,
            "modeled stalled-ABR setup, escape, PCM drain and teardown must finish below one \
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
