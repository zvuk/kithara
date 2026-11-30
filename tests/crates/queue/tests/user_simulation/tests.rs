#![cfg(not(target_arch = "wasm32"))]
#![forbid(unsafe_code)]

use kithara::{
    abr::AbrMode,
    audio::{AudioEvent, SeekLifecycleStage},
    decode::DecoderBackend,
    download::{Downloader, DownloaderConfig},
    events::{EventReceiver, TrackId, TryRecvError},
    host::HostConfig,
    net::NetOptions,
    platform::{
        CancelToken,
        sync::{Arc, Mutex},
        time::{Duration, sleep, timeout},
    },
    play::{PlayWorker, PlayWorkerConfig, Settled},
    queue::{Queue, QueueConfig, QueueEvent, TrackSource, TrackStatus, Transition},
    stream::AudioCodec,
};
use kithara_integration_tests::{
    HlsFixtureBuilder, TestServerHelper,
    event::TestEvent,
    hls_server::aes128_encryption,
    kithara,
    offline::{
        OfflineResident, QueueTicker, RENDER_PACE,
        linked::{LinkObservation, LinkReceiptOrigin, ObservedFactory},
    },
};
use kithara_test_fixtures::SignalAsset;
use kithara_test_utils::temp_dir;
use url::Url;

use super::{
    actions::Action,
    harness::{SimHarness, TrackSpec},
    scenarios,
};
use crate::bufpool_ext::pools;

const WARMUP: Duration = Duration::from_millis(500);

/// Matrix of track kinds the user-simulation harness exercises. Each
/// case lights up a different path through the player. Multi-variant
/// HLS kinds mirror the production `app.yaml` master playlists which
/// expose 3-4 quality levels (LQ AAC / MQ AAC / HQ AAC / lossless
/// FLAC) — driving ABR Auto from `enter_track` produces the same
/// up-switch cascade the user observes in the binary.
#[derive(Clone, Copy, Debug)]
enum TrackKind {
    /// Plain file pipeline, MP3 with extension in URL path.
    Mp3File,
    /// Plain file pipeline, extension-less URL (mirrors prod
    /// `cdn-edge.zvq.me/track/streamhq?id=*`).
    Mp3StreamHq,
    /// 4-variant AAC-LC master playlist with mixed bandwidths
    /// (1.28 Mb/s / 2.56 / 5.12 / 8 Mb/s). Same shape as the prod
    /// `low / mid / high / lossless` ladder minus the FLAC tail.
    HlsAacLcAbr4,
    /// 4-variant ladder with the top variant transcoded to FLAC,
    /// exactly like the production `master.m3u8` zvq.me ships.
    /// Forces the variant-switch path to handle a cross-codec move.
    HlsMixedCodecAbr4,
    /// Same 4-variant AAC-LC ladder under AES-128 — production DRM
    /// path. MANDATORY per the DRM-feedback memory.
    HlsAacLcDrmAbr4,
}

/// Build a track spec for `kind`. HLS fixtures get 16 segments ×
/// 4 s = 64 s of media so `SeekNearEnd` lands with room before
/// natural EOF.
type PreparedTrack = (TestServerHelper, Url);
type PreparedTracks = (TestServerHelper, Vec<Url>);

async fn prepared_track(kind: TrackKind) -> PreparedTrack {
    let helper = TestServerHelper::new().await;
    let url = track_url(&helper, kind).await;
    (helper, url)
}

async fn prepared_tracks(kinds: &[TrackKind]) -> PreparedTracks {
    let helper = TestServerHelper::new().await;
    let mut urls = Vec::with_capacity(kinds.len());
    for kind in kinds {
        urls.push(track_url(&helper, *kind).await);
    }
    (helper, urls)
}

async fn track_url(helper: &TestServerHelper, kind: TrackKind) -> Url {
    match kind {
        TrackKind::Mp3File => helper.signal(SignalAsset::MP3_SINE880_48K_162S),
        TrackKind::Mp3StreamHq => helper.streamhq(SignalAsset::MP3_SINE880_48K_162S),
        TrackKind::HlsAacLcAbr4 => build_hls_abr(helper, false, false).await,
        TrackKind::HlsMixedCodecAbr4 => build_hls_abr(helper, false, true).await,
        TrackKind::HlsAacLcDrmAbr4 => build_hls_abr(helper, true, false).await,
    }
}

fn build_spec(url: Url, abr: AbrMode, backend: DecoderBackend) -> TrackSpec {
    TrackSpec::new(url, backend)
        .with_abr_mode(abr)
        .with_backend(backend)
}

/// Production-shaped 4-variant AAC-LC ladder with optional DRM or FLAC tail.
async fn build_hls_abr(helper: &TestServerHelper, drm: bool, mixed_codec: bool) -> Url {
    let mut builder = HlsFixtureBuilder::new()
        .variant_count(4)
        .segments_per_variant(16)
        .segment_duration_secs(4.0)
        .variant_bandwidths(vec![1_280_000, 2_560_000, 5_120_000, 8_000_000])
        .packaged_audio_aac_lc(44_100, 2);
    if drm {
        builder = builder.encryption(aes128_encryption());
    }
    if mixed_codec {
        builder = builder.override_variant_codec(3, AudioCodec::Flac);
    }
    helper
        .create_hls(builder)
        .await
        .expect("create 4-variant HLS fixture")
        .master_url()
}

async fn run_scenario(specs: Vec<TrackSpec>, actions: Vec<Action>) {
    let temp = temp_dir();
    let closing = {
        let mut harness = SimHarness::new(temp.path(), &specs).await;
        harness.enter_track(0, WARMUP).await;
        for action in actions {
            let label = action.label();
            tracing::debug!(action = %label, "user_sim: applying");
            harness.apply(action).await;
        }
        harness.close()
    };
    closing.await;
}

async fn run_single(kind: PreparedTrack, abr: AbrMode, actions: Vec<Action>) {
    run_single_backend(kind, abr, DecoderBackend::default(), actions).await;
}

async fn run_single_backend(
    kind: PreparedTrack,
    abr: AbrMode,
    backend: DecoderBackend,
    actions: Vec<Action>,
) {
    let (_helper, url) = kind;
    let spec = build_spec(url, abr, backend);
    run_scenario(vec![spec], actions).await;
}

/// Multi-track helper. Builds N `TrackSpecs` and appends them to the
/// same Queue so scenarios can `SelectAt(idx)` between them. ABR
/// mode is `Auto(None)` for every track (production default).
async fn run_multi(kinds: PreparedTracks, actions: Vec<Action>) {
    let (_helper, urls) = kinds;
    let specs = urls
        .into_iter()
        .map(|url| build_spec(url, AbrMode::Auto(None), DecoderBackend::default()))
        .collect();
    run_scenario(specs, actions).await;
}

// ─── Repro pins for bugs #5 / #6 / #7 ────────────────────────────────────────

/// Bug #5 — forward seek into the unbuffered tail triggers false EOF
/// and auto-advance. HLS cases are exercised under every ABR mode so
/// the same `seek_forward_unbuffered` path hits Auto's switch-decision
/// arm AND Manual's no-switch arm.
#[kithara::test(
    tokio,
    multi_thread,
    timeout(Duration::from_secs(60)),
    tracing("warn,kithara_integration_tests::user_sim::harness=debug")
)]
#[case::mp3_file(track_mp3_file().await, AbrMode::Auto(None); cfg(not(android)))]
#[case::mp3_streamhq(track_mp3_stream_hq().await, AbrMode::Auto(None); cfg(not(android)))]
#[case::aac_abr_auto(track_hls_aac_lc_abr4().await, AbrMode::Auto(None); cfg(not(android)))]
#[case::aac_abr_manual0(track_hls_aac_lc_abr4().await, AbrMode::manual(0); cfg(not(android)))]
#[case::aac_abr_manual_top(track_hls_aac_lc_abr4().await, AbrMode::manual(3); cfg(not(android)))]
#[case::mixed_codec_auto(track_hls_mixed_codec_abr4().await, AbrMode::Auto(None); cfg(not(android)))]
#[case::mixed_codec_manual_flac(track_hls_mixed_codec_abr4().await, AbrMode::manual(3); cfg(not(android)))]
#[case::aac_drm_auto(track_hls_aac_lc_drm_abr4().await, AbrMode::Auto(None); cfg(not(android)))]
#[case::aac_drm_manual0(track_hls_aac_lc_drm_abr4().await, AbrMode::manual(0); cfg(not(android)))]
#[case::aac_drm_manual_top(track_hls_aac_lc_drm_abr4().await, AbrMode::manual(3); cfg(not(android)))]
#[case::android_mp3_file(platform = android, track_mp3_file().await, AbrMode::Auto(None))]
#[case::android_mp3_streamhq(platform = android, track_mp3_stream_hq().await, AbrMode::Auto(None))]
#[case::android_aac_abr_auto(platform = android, track_hls_aac_lc_abr4().await, AbrMode::Auto(None))]
#[case::android_aac_abr_manual0(platform = android, track_hls_aac_lc_abr4().await, AbrMode::manual(0))]
#[case::android_aac_abr_manual_top(platform = android, track_hls_aac_lc_abr4().await, AbrMode::manual(3))]
#[case::android_mixed_codec_auto(platform = android, track_hls_mixed_codec_abr4().await, AbrMode::Auto(None))]
#[case::android_mixed_codec_manual_flac(platform = android, track_hls_mixed_codec_abr4().await, AbrMode::manual(3))]
#[case::android_aac_drm_auto(platform = android, track_hls_aac_lc_drm_abr4().await, AbrMode::Auto(None))]
#[case::android_aac_drm_manual0(platform = android, track_hls_aac_lc_drm_abr4().await, AbrMode::manual(0))]
#[case::android_aac_drm_manual_top(platform = android, track_hls_aac_lc_drm_abr4().await, AbrMode::manual(3))]
async fn user_sim_seek_forward_unbuffered_repro(#[case] kind: PreparedTrack, #[case] abr: AbrMode) {
    run_single(kind, abr, scenarios::seek_forward_unbuffered_repro()).await;
}

/// Bug #6 — backward seek causes silent hang. `RenderFor` watchdog in
/// the harness panics on stuck position.
#[kithara::test(tokio, multi_thread, timeout(Duration::from_secs(60)))]
#[case::mp3_file(track_mp3_file().await, AbrMode::Auto(None); cfg(not(android)))]
#[case::mp3_streamhq(track_mp3_stream_hq().await, AbrMode::Auto(None); cfg(not(android)))]
#[case::aac_abr_auto(track_hls_aac_lc_abr4().await, AbrMode::Auto(None); cfg(not(android)))]
#[case::aac_abr_manual0(track_hls_aac_lc_abr4().await, AbrMode::manual(0); cfg(not(android)))]
#[case::aac_abr_manual_top(track_hls_aac_lc_abr4().await, AbrMode::manual(3); cfg(not(android)))]
#[case::mixed_codec_auto(track_hls_mixed_codec_abr4().await, AbrMode::Auto(None); cfg(not(android)))]
#[case::mixed_codec_manual_flac(track_hls_mixed_codec_abr4().await, AbrMode::manual(3); cfg(not(android)))]
#[case::aac_drm_auto(track_hls_aac_lc_drm_abr4().await, AbrMode::Auto(None); cfg(not(android)))]
#[case::aac_drm_manual0(track_hls_aac_lc_drm_abr4().await, AbrMode::manual(0); cfg(not(android)))]
#[case::aac_drm_manual_top(track_hls_aac_lc_drm_abr4().await, AbrMode::manual(3); cfg(not(android)))]
#[case::android_mp3_file(platform = android, track_mp3_file().await, AbrMode::Auto(None))]
#[case::android_mp3_streamhq(platform = android, track_mp3_stream_hq().await, AbrMode::Auto(None))]
#[case::android_aac_abr_auto(platform = android, track_hls_aac_lc_abr4().await, AbrMode::Auto(None))]
#[case::android_aac_abr_manual0(platform = android, track_hls_aac_lc_abr4().await, AbrMode::manual(0))]
#[case::android_aac_abr_manual_top(platform = android, track_hls_aac_lc_abr4().await, AbrMode::manual(3))]
#[case::android_mixed_codec_auto(platform = android, track_hls_mixed_codec_abr4().await, AbrMode::Auto(None))]
#[case::android_mixed_codec_manual_flac(platform = android, track_hls_mixed_codec_abr4().await, AbrMode::manual(3))]
#[case::android_aac_drm_auto(platform = android, track_hls_aac_lc_drm_abr4().await, AbrMode::Auto(None))]
#[case::android_aac_drm_manual0(platform = android, track_hls_aac_lc_drm_abr4().await, AbrMode::manual(0))]
#[case::android_aac_drm_manual_top(platform = android, track_hls_aac_lc_drm_abr4().await, AbrMode::manual(3))]
async fn user_sim_seek_backward_repro(#[case] kind: PreparedTrack, #[case] abr: AbrMode) {
    run_single(kind, abr, scenarios::seek_backward_repro()).await;
}

/// Bug #7 — seek to 95-99 % crashes the decoder thread. With the
/// 64 s fixture, 97 % = 62.08 s leaves ~2 s before EOF.
#[kithara::test(tokio, multi_thread, timeout(Duration::from_secs(60)))]
#[case::mp3_file(track_mp3_file().await, AbrMode::Auto(None); cfg(not(android)))]
#[case::mp3_streamhq(track_mp3_stream_hq().await, AbrMode::Auto(None); cfg(not(android)))]
#[case::aac_abr_auto(track_hls_aac_lc_abr4().await, AbrMode::Auto(None); cfg(not(android)))]
#[case::aac_abr_manual0(track_hls_aac_lc_abr4().await, AbrMode::manual(0); cfg(not(android)))]
#[case::aac_abr_manual_top(track_hls_aac_lc_abr4().await, AbrMode::manual(3); cfg(not(android)))]
#[case::mixed_codec_auto(track_hls_mixed_codec_abr4().await, AbrMode::Auto(None); cfg(not(android)))]
#[case::mixed_codec_manual_flac(track_hls_mixed_codec_abr4().await, AbrMode::manual(3); cfg(not(android)))]
#[case::aac_drm_auto(track_hls_aac_lc_drm_abr4().await, AbrMode::Auto(None); cfg(not(android)))]
#[case::aac_drm_manual0(track_hls_aac_lc_drm_abr4().await, AbrMode::manual(0); cfg(not(android)))]
#[case::aac_drm_manual_top(track_hls_aac_lc_drm_abr4().await, AbrMode::manual(3); cfg(not(android)))]
#[case::android_mp3_file(platform = android, track_mp3_file().await, AbrMode::Auto(None))]
#[case::android_mp3_streamhq(platform = android, track_mp3_stream_hq().await, AbrMode::Auto(None))]
#[case::android_aac_abr_auto(platform = android, track_hls_aac_lc_abr4().await, AbrMode::Auto(None))]
#[case::android_aac_abr_manual0(platform = android, track_hls_aac_lc_abr4().await, AbrMode::manual(0))]
#[case::android_aac_abr_manual_top(platform = android, track_hls_aac_lc_abr4().await, AbrMode::manual(3))]
#[case::android_mixed_codec_auto(platform = android, track_hls_mixed_codec_abr4().await, AbrMode::Auto(None))]
#[case::android_mixed_codec_manual_flac(platform = android, track_hls_mixed_codec_abr4().await, AbrMode::manual(3))]
#[case::android_aac_drm_auto(platform = android, track_hls_aac_lc_drm_abr4().await, AbrMode::Auto(None))]
#[case::android_aac_drm_manual0(platform = android, track_hls_aac_lc_drm_abr4().await, AbrMode::manual(0))]
#[case::android_aac_drm_manual_top(platform = android, track_hls_aac_lc_drm_abr4().await, AbrMode::manual(3))]
async fn user_sim_seek_near_end_repro(#[case] kind: PreparedTrack, #[case] abr: AbrMode) {
    run_single(kind, abr, scenarios::seek_near_end_repro()).await;
}

/// Production symptom: long playback → backward seek → silent hang
/// or false-EOF.
#[kithara::test(tokio, multi_thread, timeout(Duration::from_secs(90)))]
#[case::mp3_file(track_mp3_file().await, AbrMode::Auto(None); cfg(not(android)))]
#[case::aac_abr_auto(track_hls_aac_lc_abr4().await, AbrMode::Auto(None); cfg(not(android)))]
#[case::aac_abr_manual0(track_hls_aac_lc_abr4().await, AbrMode::manual(0); cfg(not(android)))]
#[case::aac_abr_manual_top(track_hls_aac_lc_abr4().await, AbrMode::manual(3); cfg(not(android)))]
#[case::mixed_codec_auto(track_hls_mixed_codec_abr4().await, AbrMode::Auto(None); cfg(not(android)))]
#[case::aac_drm_auto(track_hls_aac_lc_drm_abr4().await, AbrMode::Auto(None); cfg(not(android)))]
#[case::aac_drm_manual0(track_hls_aac_lc_drm_abr4().await, AbrMode::manual(0); cfg(not(android)))]
#[case::aac_drm_manual_top(track_hls_aac_lc_drm_abr4().await, AbrMode::manual(3); cfg(not(android)))]
#[case::android_mp3_file(platform = android, track_mp3_file().await, AbrMode::Auto(None))]
#[case::android_aac_abr_auto(platform = android, track_hls_aac_lc_abr4().await, AbrMode::Auto(None))]
#[case::android_aac_abr_manual0(platform = android, track_hls_aac_lc_abr4().await, AbrMode::manual(0))]
#[case::android_aac_abr_manual_top(platform = android, track_hls_aac_lc_abr4().await, AbrMode::manual(3))]
#[case::android_mixed_codec_auto(platform = android, track_hls_mixed_codec_abr4().await, AbrMode::Auto(None))]
#[case::android_aac_drm_auto(platform = android, track_hls_aac_lc_drm_abr4().await, AbrMode::Auto(None))]
#[case::android_aac_drm_manual0(platform = android, track_hls_aac_lc_drm_abr4().await, AbrMode::manual(0))]
#[case::android_aac_drm_manual_top(platform = android, track_hls_aac_lc_drm_abr4().await, AbrMode::manual(3))]
async fn user_sim_seek_backward_after_long_play(#[case] kind: PreparedTrack, #[case] abr: AbrMode) {
    run_single(kind, abr, scenarios::seek_backward_after_long_play_repro()).await;
}

/// Pinpoint: play to natural EOF, then seek backward.
#[kithara::test(tokio, multi_thread, timeout(Duration::from_secs(90)))]
#[case::mp3_file(track_mp3_file().await, AbrMode::Auto(None); cfg(not(android)))]
#[case::aac_abr_auto(track_hls_aac_lc_abr4().await, AbrMode::Auto(None); cfg(not(android)))]
#[case::aac_abr_manual0(track_hls_aac_lc_abr4().await, AbrMode::manual(0); cfg(not(android)))]
#[case::aac_abr_manual_top(track_hls_aac_lc_abr4().await, AbrMode::manual(3); cfg(not(android)))]
#[case::mixed_codec_auto(track_hls_mixed_codec_abr4().await, AbrMode::Auto(None); cfg(not(android)))]
#[case::aac_drm_auto(track_hls_aac_lc_drm_abr4().await, AbrMode::Auto(None); cfg(not(android)))]
#[case::aac_drm_manual0(track_hls_aac_lc_drm_abr4().await, AbrMode::manual(0); cfg(not(android)))]
#[case::aac_drm_manual_top(track_hls_aac_lc_drm_abr4().await, AbrMode::manual(3); cfg(not(android)))]
#[case::android_mp3_file(platform = android, track_mp3_file().await, AbrMode::Auto(None))]
#[case::android_aac_abr_auto(platform = android, track_hls_aac_lc_abr4().await, AbrMode::Auto(None))]
#[case::android_aac_abr_manual0(platform = android, track_hls_aac_lc_abr4().await, AbrMode::manual(0))]
#[case::android_aac_abr_manual_top(platform = android, track_hls_aac_lc_abr4().await, AbrMode::manual(3))]
#[case::android_mixed_codec_auto(platform = android, track_hls_mixed_codec_abr4().await, AbrMode::Auto(None))]
#[case::android_aac_drm_auto(platform = android, track_hls_aac_lc_drm_abr4().await, AbrMode::Auto(None))]
#[case::android_aac_drm_manual0(platform = android, track_hls_aac_lc_drm_abr4().await, AbrMode::manual(0))]
#[case::android_aac_drm_manual_top(platform = android, track_hls_aac_lc_drm_abr4().await, AbrMode::manual(3))]
async fn user_sim_seek_backward_after_natural_eof(
    #[case] kind: PreparedTrack,
    #[case] abr: AbrMode,
) {
    run_single(
        kind,
        abr,
        scenarios::seek_backward_after_natural_eof_repro(),
    )
    .await;
}

// ─── Scripted "obligatory" scenario ──────────────────────────────────────────

/// Scripted scenario from the plan: 90 % → 10 % → 50 %. Each ABR
/// mode separately because Auto changes variant during the trajectory.
#[kithara::test(tokio, multi_thread, timeout(Duration::from_secs(120)))]
#[case::mp3_file(track_mp3_file().await, AbrMode::Auto(None); cfg(not(android)))]
#[case::aac_abr_auto(track_hls_aac_lc_abr4().await, AbrMode::Auto(None); cfg(not(android)))]
#[case::aac_abr_manual0(track_hls_aac_lc_abr4().await, AbrMode::manual(0); cfg(not(android)))]
#[case::aac_abr_manual_top(track_hls_aac_lc_abr4().await, AbrMode::manual(3); cfg(not(android)))]
#[case::mixed_codec_auto(track_hls_mixed_codec_abr4().await, AbrMode::Auto(None); cfg(not(android)))]
#[case::mixed_codec_manual_flac(track_hls_mixed_codec_abr4().await, AbrMode::manual(3); cfg(not(android)))]
#[case::aac_drm_auto(track_hls_aac_lc_drm_abr4().await, AbrMode::Auto(None); cfg(not(android)))]
#[case::aac_drm_manual0(track_hls_aac_lc_drm_abr4().await, AbrMode::manual(0); cfg(not(android)))]
#[case::aac_drm_manual_top(track_hls_aac_lc_drm_abr4().await, AbrMode::manual(3); cfg(not(android)))]
#[case::android_mp3_file(platform = android, track_mp3_file().await, AbrMode::Auto(None))]
#[case::android_aac_abr_auto(platform = android, track_hls_aac_lc_abr4().await, AbrMode::Auto(None))]
#[case::android_aac_abr_manual0(platform = android, track_hls_aac_lc_abr4().await, AbrMode::manual(0))]
#[case::android_aac_abr_manual_top(platform = android, track_hls_aac_lc_abr4().await, AbrMode::manual(3))]
#[case::android_mixed_codec_auto(platform = android, track_hls_mixed_codec_abr4().await, AbrMode::Auto(None))]
#[case::android_mixed_codec_manual_flac(platform = android, track_hls_mixed_codec_abr4().await, AbrMode::manual(3))]
#[case::android_aac_drm_auto(platform = android, track_hls_aac_lc_drm_abr4().await, AbrMode::Auto(None))]
#[case::android_aac_drm_manual0(platform = android, track_hls_aac_lc_drm_abr4().await, AbrMode::manual(0))]
#[case::android_aac_drm_manual_top(platform = android, track_hls_aac_lc_drm_abr4().await, AbrMode::manual(3))]
async fn user_sim_scripted_forward_back_end(#[case] kind: PreparedTrack, #[case] abr: AbrMode) {
    run_single(kind, abr, scenarios::scripted_forward_back_end()).await;
}

// ─── Seeded random fuzz ──────────────────────────────────────────────────────

#[kithara::test(tokio, multi_thread, timeout(Duration::from_secs(240)))]
#[case::mp3_file(track_mp3_file().await, AbrMode::Auto(None); cfg(not(android)))]
#[case::aac_abr_auto(track_hls_aac_lc_abr4().await, AbrMode::Auto(None); cfg(not(android)))]
#[case::aac_abr_manual0(track_hls_aac_lc_abr4().await, AbrMode::manual(0); cfg(not(android)))]
#[case::aac_abr_manual_top(track_hls_aac_lc_abr4().await, AbrMode::manual(3); cfg(not(android)))]
#[case::mixed_codec_auto(track_hls_mixed_codec_abr4().await, AbrMode::Auto(None); cfg(not(android)))]
#[case::aac_drm_auto(track_hls_aac_lc_drm_abr4().await, AbrMode::Auto(None); cfg(not(android)))]
#[case::aac_drm_manual0(track_hls_aac_lc_drm_abr4().await, AbrMode::manual(0); cfg(not(android)))]
#[case::aac_drm_manual_top(track_hls_aac_lc_drm_abr4().await, AbrMode::manual(3); cfg(not(android)))]
#[case::android_mp3_file(platform = android, track_mp3_file().await, AbrMode::Auto(None))]
#[case::android_aac_abr_auto(platform = android, track_hls_aac_lc_abr4().await, AbrMode::Auto(None))]
#[case::android_aac_abr_manual0(platform = android, track_hls_aac_lc_abr4().await, AbrMode::manual(0))]
#[case::android_aac_abr_manual_top(platform = android, track_hls_aac_lc_abr4().await, AbrMode::manual(3))]
#[case::android_mixed_codec_auto(platform = android, track_hls_mixed_codec_abr4().await, AbrMode::Auto(None))]
#[case::android_aac_drm_auto(platform = android, track_hls_aac_lc_drm_abr4().await, AbrMode::Auto(None))]
#[case::android_aac_drm_manual0(platform = android, track_hls_aac_lc_drm_abr4().await, AbrMode::manual(0))]
#[case::android_aac_drm_manual_top(platform = android, track_hls_aac_lc_drm_abr4().await, AbrMode::manual(3))]
async fn user_sim_random_seed_42(#[case] kind: PreparedTrack, #[case] abr: AbrMode) {
    run_single(kind, abr, scenarios::random_seed(42, 12)).await;
}

#[kithara::test(tokio, multi_thread, timeout(Duration::from_secs(240)))]
#[case::mp3_file(track_mp3_file().await, AbrMode::Auto(None); cfg(not(android)))]
#[case::aac_abr_auto(track_hls_aac_lc_abr4().await, AbrMode::Auto(None); cfg(not(android)))]
#[case::aac_abr_manual0(track_hls_aac_lc_abr4().await, AbrMode::manual(0); cfg(not(android)))]
#[case::aac_abr_manual_top(track_hls_aac_lc_abr4().await, AbrMode::manual(3); cfg(not(android)))]
#[case::mixed_codec_auto(track_hls_mixed_codec_abr4().await, AbrMode::Auto(None); cfg(not(android)))]
#[case::aac_drm_auto(track_hls_aac_lc_drm_abr4().await, AbrMode::Auto(None); cfg(not(android)))]
#[case::aac_drm_manual0(track_hls_aac_lc_drm_abr4().await, AbrMode::manual(0); cfg(not(android)))]
#[case::aac_drm_manual_top(track_hls_aac_lc_drm_abr4().await, AbrMode::manual(3); cfg(not(android)))]
#[case::android_mp3_file(platform = android, track_mp3_file().await, AbrMode::Auto(None))]
#[case::android_aac_abr_auto(platform = android, track_hls_aac_lc_abr4().await, AbrMode::Auto(None))]
#[case::android_aac_abr_manual0(platform = android, track_hls_aac_lc_abr4().await, AbrMode::manual(0))]
#[case::android_aac_abr_manual_top(platform = android, track_hls_aac_lc_abr4().await, AbrMode::manual(3))]
#[case::android_mixed_codec_auto(platform = android, track_hls_mixed_codec_abr4().await, AbrMode::Auto(None))]
#[case::android_aac_drm_auto(platform = android, track_hls_aac_lc_drm_abr4().await, AbrMode::Auto(None))]
#[case::android_aac_drm_manual0(platform = android, track_hls_aac_lc_drm_abr4().await, AbrMode::manual(0))]
#[case::android_aac_drm_manual_top(platform = android, track_hls_aac_lc_drm_abr4().await, AbrMode::manual(3))]
async fn user_sim_random_seed_1337(#[case] kind: PreparedTrack, #[case] abr: AbrMode) {
    run_single(kind, abr, scenarios::random_seed(1337, 12)).await;
}

// ─── Long-play scenarios ─────────────────────────────────────────────────────

/// 30 s playback then backward seek — the production manual repro.
/// HLS + DRM matrix; ABR Auto since that's the default users hit.
#[kithara::test(tokio, multi_thread, timeout(Duration::from_secs(120)))]
#[case::aac_abr_auto(track_hls_aac_lc_abr4().await, AbrMode::Auto(None); cfg(not(android)))]
#[case::aac_abr_manual_top(track_hls_aac_lc_abr4().await, AbrMode::manual(3); cfg(not(android)))]
#[case::mixed_codec_auto(track_hls_mixed_codec_abr4().await, AbrMode::Auto(None); cfg(not(android)))]
#[case::aac_drm_auto(track_hls_aac_lc_drm_abr4().await, AbrMode::Auto(None); cfg(not(android)))]
#[case::aac_drm_manual_top(track_hls_aac_lc_drm_abr4().await, AbrMode::manual(3); cfg(not(android)))]
#[case::android_aac_abr_auto(platform = android, track_hls_aac_lc_abr4().await, AbrMode::Auto(None))]
#[case::android_aac_abr_manual_top(platform = android, track_hls_aac_lc_abr4().await, AbrMode::manual(3))]
#[case::android_mixed_codec_auto(platform = android, track_hls_mixed_codec_abr4().await, AbrMode::Auto(None))]
#[case::android_aac_drm_auto(platform = android, track_hls_aac_lc_drm_abr4().await, AbrMode::Auto(None))]
#[case::android_aac_drm_manual_top(platform = android, track_hls_aac_lc_drm_abr4().await, AbrMode::manual(3))]
async fn user_sim_long_play_then_seek_backward(#[case] kind: PreparedTrack, #[case] abr: AbrMode) {
    run_single(kind, abr, scenarios::long_play_then_seek_backward()).await;
}

/// 30 s playback then forward seek — Bug #5 path on long playback.
#[kithara::test(tokio, multi_thread, timeout(Duration::from_secs(120)))]
#[case::aac_abr_auto(track_hls_aac_lc_abr4().await, AbrMode::Auto(None); cfg(not(android)))]
#[case::aac_abr_manual_top(track_hls_aac_lc_abr4().await, AbrMode::manual(3); cfg(not(android)))]
#[case::mixed_codec_auto(track_hls_mixed_codec_abr4().await, AbrMode::Auto(None); cfg(not(android)))]
#[case::aac_drm_auto(track_hls_aac_lc_drm_abr4().await, AbrMode::Auto(None); cfg(not(android)))]
#[case::aac_drm_manual_top(track_hls_aac_lc_drm_abr4().await, AbrMode::manual(3); cfg(not(android)))]
#[case::android_aac_abr_auto(platform = android, track_hls_aac_lc_abr4().await, AbrMode::Auto(None))]
#[case::android_aac_abr_manual_top(platform = android, track_hls_aac_lc_abr4().await, AbrMode::manual(3))]
#[case::android_mixed_codec_auto(platform = android, track_hls_mixed_codec_abr4().await, AbrMode::Auto(None))]
#[case::android_aac_drm_auto(platform = android, track_hls_aac_lc_drm_abr4().await, AbrMode::Auto(None))]
#[case::android_aac_drm_manual_top(platform = android, track_hls_aac_lc_drm_abr4().await, AbrMode::manual(3))]
async fn user_sim_long_play_then_seek_forward(#[case] kind: PreparedTrack, #[case] abr: AbrMode) {
    run_single(kind, abr, scenarios::long_play_then_seek_forward()).await;
}

/// Local repro for the "`PastEof` on fresh Loaded" race. The user's
/// production bug fires on the very first seek after a track changes
/// status to `Loaded`, before the demuxer has parsed the mvhd box.
/// `Queue::duration_seconds()` returns `Some(0.0)` in that window, and
/// `Player::seek_seconds` then evaluates `target_secs >= dur` as
/// `0 >= 0 == true` → `SeekOutcome::PastEof` → false-EOF auto-advance.
///
/// This test loads a multi-variant HLS DRM track (matching the
/// production playlist shape) and seeks the moment status flips to
/// `Loaded`, exactly like the prod UI does.
#[kithara::test(tokio, multi_thread, timeout(Duration::from_secs(60)))]
#[case::aac_drm(track_hls_aac_lc_drm_abr4().await, 0.50; cfg(not(android)))]
#[case::aac_drm_low(track_hls_aac_lc_drm_abr4().await, 0.20; cfg(not(android)))]
#[case::aac_drm_high(track_hls_aac_lc_drm_abr4().await, 0.95; cfg(not(android)))]
#[case::aac_plain(track_hls_aac_lc_abr4().await, 0.50; cfg(not(android)))]
#[case::mp3_streamhq(track_mp3_stream_hq().await, 0.50; cfg(not(android)))]
#[case::android_aac_drm(platform = android, track_hls_aac_lc_drm_abr4().await, 0.50)]
#[case::android_aac_drm_low(platform = android, track_hls_aac_lc_drm_abr4().await, 0.20)]
#[case::android_aac_drm_high(platform = android, track_hls_aac_lc_drm_abr4().await, 0.95)]
#[case::android_aac_plain(platform = android, track_hls_aac_lc_abr4().await, 0.50)]
#[case::android_mp3_streamhq(platform = android, track_mp3_stream_hq().await, 0.50)]
async fn user_sim_seek_immediately_after_loaded(#[case] kind: PreparedTrack, #[case] ratio: f64) {
    const LANDING_SLACK_S: f64 = 1.0;
    let (_helper, url) = kind;
    let spec = build_spec(url, AbrMode::Auto(None), DecoderBackend::default());
    let temp = temp_dir();
    let pools = pools();
    let downloader = Downloader::new(
        DownloaderConfig::for_client(TestServerHelper::shared_client(
            NetOptions::default(),
            CancelToken::never(),
        ))
        .runtime(kithara::platform::tokio::runtime::Handle::current())
        .build(),
    );
    let store = kithara_integration_tests::disk_asset_store(temp.path());
    let worker = PlayWorker::new(PlayWorkerConfig::builder(pools.clone()).build());
    let cfg = kithara::play::ResourceConfig::for_src(
        kithara::play::ResourceSrc::parse(spec.url.as_str()).expect("valid track URL"),
    )
    .downloader(downloader.clone())
    .store(store)
    .decoder(
        kithara::audio::AudioDecoderConfig::builder()
            .backend(DecoderBackend::default())
            .build(),
    )
    .initial_abr_mode(AbrMode::Auto(None))
    .build();
    let session_config = HostConfig::offline(pools).build();
    let player = kithara::play::ResourcePrep::builder()
        .worker(worker)
        .build();
    let observation = Arc::new(Mutex::new(LinkObservation::default()));
    let queue = OfflineResident::paced(
        session_config,
        Queue::new(
            QueueConfig::with_factory(ObservedFactory::new(observation.clone()))
                .prep(player)
                .build(),
        ),
        RENDER_PACE,
    )
    .await
    .expect("create product offline queue");
    let q_for_tick = queue.control();
    let mut tick = QueueTicker::spawn(q_for_tick, Duration::from_millis(50));
    let track_id = queue
        .run(move |queue| queue.append(TrackSource::Config(Box::new(cfg))))
        .await
        .expect("append immediate-seek track");

    use super::harness::wait_for_loaded;
    wait_for_loaded(&queue, track_id, Duration::from_secs(30))
        .await
        .unwrap_or_else(|e| panic!("load fail: {e}"));
    queue
        .run(move |queue| queue.select(track_id, Transition::None))
        .await
        .expect("select track");

    // IMMEDIATELY (no warmup) seek — exactly like the user's UI click
    // right after the track turns "ready" in the playlist.
    let dur_at_seek = queue
        .duration_seconds()
        .filter(|duration| duration.is_finite() && *duration > 0.0)
        .expect("fresh Loaded track publishes its positive duration before seek");
    let target = (dur_at_seek * ratio).clamp(0.0, dur_at_seek);
    let mut seeks = queue.subscribe();
    queue
        .run(move |queue| queue.seek(target))
        .await
        .unwrap_or_else(|e| panic!("queue.seek Err: {e}"));
    let landed = committed_seek_position(&mut seeks, track_id, &observation)
        .await
        .as_secs_f64();
    assert!(
        (landed - target).abs() < LANDING_SLACK_S,
        "FRESH-LOADED SEEK RACE BUG: ratio={ratio:.2} target={target:.2}s landed at \
         {landed:?}, queue.duration={dur_at_seek:.2}s — Loaded status fires before mvhd \
         is parsed; the target reads past the end and never lands → false-EOF auto-advance"
    );

    tick.stop().await;
}

#[kithara::flash(io)]
#[kithara_test_utils::kithara::hang_watchdog(timeout = Duration::from_secs(1), ctx = String)]
async fn committed_seek_position(
    seeks: &mut EventReceiver<TestEvent>,
    track: TrackId,
    observation: &Arc<Mutex<LinkObservation>>,
) -> Duration {
    let mut command: Option<(LinkReceiptOrigin, kithara_command::Seq)> = None;
    let mut receipt_applied = false;
    let mut lifecycle = None;
    let mut source_clock = None;
    let mut complete = None;
    loop {
        hang_tick!(format!(
            "fresh Loaded seek {track:?}: command={command:?}, receipt={receipt_applied}, lifecycle={lifecycle:?}, complete={complete:?}"
        ));
        {
            let observed = observation.lock();
            if command.is_none() {
                let mut commands = observed.seeks.iter().filter(|(item, _, _)| *item == track);
                if let Some(&(_, origin, seq)) = commands.next() {
                    assert!(commands.next().is_none(), "one fresh Loaded seek is issued");
                    command = Some((origin, seq));
                    hang_reset!();
                }
            }
            if source_clock.is_none()
                && let Some((_, info)) = observed
                    .source_clocks
                    .iter()
                    .find(|(item, _)| *item == track)
            {
                source_clock = Some(info.media_origin.expect("loaded source owns media zero"));
            }
            if !receipt_applied && let Some((origin, seq)) = command {
                let applied = match origin {
                    LinkReceiptOrigin::Deck => {
                        observed
                            .placement_receipts
                            .iter()
                            .find_map(|(item, owner, settled)| match settled {
                                Settled::Applied { seq: answered, .. }
                                    if *item == track && *owner == origin && *answered == seq =>
                                {
                                    Some(true)
                                }
                                Settled::Rejected {
                                    seq: answered,
                                    reason,
                                } if *item == track && *owner == origin && *answered == seq => {
                                    panic!("fresh Loaded seek {seq:?} rejected: {reason:?}");
                                }
                                _ => None,
                            })
                    }
                    LinkReceiptOrigin::Lane => {
                        observed
                            .seek_applied
                            .iter()
                            .find_map(|&(item, answered, applied)| {
                                (item == track && answered == seq).then_some(applied)
                            })
                    }
                };
                if let Some(applied) = applied {
                    assert!(
                        applied,
                        "fresh Loaded seek {seq:?} was rejected by its lane"
                    );
                    receipt_applied = true;
                    hang_reset!();
                }
            }
        }
        loop {
            let envelope = match seeks.try_recv() {
                Ok(envelope) => envelope,
                Err(TryRecvError::Empty) => break,
                Err(error) => panic!("first seek event stream must remain complete: {error:?}"),
            };
            match envelope.event {
                TestEvent::Audio(AudioEvent::SeekLifecycle { stage, .. })
                    if envelope.meta.track == Some(track)
                        && stage != SeekLifecycleStage::DecodeStarted =>
                {
                    match stage {
                        SeekLifecycleStage::SeekRequest => assert!(
                            lifecycle.is_none(),
                            "first seek has one source request: {lifecycle:?}"
                        ),
                        SeekLifecycleStage::SeekApplied => assert!(
                            matches!(lifecycle, Some((_, _, SeekLifecycleStage::SeekRequest))),
                            "first seek request precedes source application: {lifecycle:?}"
                        ),
                        SeekLifecycleStage::OutputCommitted => assert!(
                            matches!(lifecycle, Some((_, _, SeekLifecycleStage::SeekApplied))),
                            "first seek application precedes source output: {lifecycle:?}"
                        ),
                        SeekLifecycleStage::DecodeStarted => unreachable!(),
                    }
                    if let Some((origin, seq, _)) = lifecycle {
                        assert_eq!(
                            envelope.meta.origin, origin,
                            "one decoded source owns the seek"
                        );
                        assert!(
                            envelope.meta.seq > seq,
                            "source seek events keep their order"
                        );
                    }
                    lifecycle = Some((envelope.meta.origin, envelope.meta.seq, stage));
                    hang_reset!();
                }
                TestEvent::Audio(AudioEvent::SeekComplete { position })
                    if envelope.meta.track == Some(track) =>
                {
                    let (origin, seq, stage) = lifecycle.expect("first seek has lifecycle events");
                    assert_eq!(stage, SeekLifecycleStage::OutputCommitted);
                    assert_eq!(
                        envelope.meta.origin, origin,
                        "completion belongs to the seeking source"
                    );
                    assert!(
                        envelope.meta.seq > seq,
                        "completion follows the first source output"
                    );
                    assert!(
                        complete.replace(position).is_none(),
                        "first seek completes once"
                    );
                    hang_reset!();
                }
                TestEvent::Audio(AudioEvent::SeekRejected { target })
                    if envelope.meta.track == Some(track) =>
                {
                    panic!("fresh Loaded seek was rejected at {target:?}");
                }
                TestEvent::Audio(AudioEvent::TrackFailed { failure })
                    if envelope.meta.track == Some(track) =>
                {
                    panic!("fresh Loaded source seek failed: {failure}");
                }
                TestEvent::Queue(QueueEvent::TrackStatusChanged {
                    id,
                    status: TrackStatus::Failed(error),
                }) if id == track => panic!("fresh Loaded seek failed: {error}"),
                TestEvent::Queue(QueueEvent::QueueEnded) => {
                    panic!("fresh Loaded seek falsely reached EOF before output committed");
                }
                _ => {}
            }
        }
        if receipt_applied && let (Some(position), Some(origin)) = (complete, source_clock) {
            return position.saturating_sub(origin);
        }
        timeout(
            __hang_detector.remaining(),
            sleep(Duration::from_millis(10)),
        )
        .await
        .expect("first seek command and source output settle within the liveness budget");
    }
}

/// Aggressive seek storm — many seeks in rapid succession, like a
/// user dragging the slider. Loader has to cancel and restart fetches.
#[kithara::test(tokio, multi_thread, timeout(Duration::from_secs(60)))]
#[case::aac_abr_auto(track_hls_aac_lc_abr4().await, AbrMode::Auto(None); cfg(not(android)))]
#[case::aac_abr_manual0(track_hls_aac_lc_abr4().await, AbrMode::manual(0); cfg(not(android)))]
#[case::mixed_codec_auto(track_hls_mixed_codec_abr4().await, AbrMode::Auto(None); cfg(not(android)))]
#[case::aac_drm_auto(track_hls_aac_lc_drm_abr4().await, AbrMode::Auto(None); cfg(not(android)))]
#[case::aac_drm_manual0(track_hls_aac_lc_drm_abr4().await, AbrMode::manual(0); cfg(not(android)))]
#[case::android_aac_abr_auto(platform = android, track_hls_aac_lc_abr4().await, AbrMode::Auto(None))]
#[case::android_aac_abr_manual0(platform = android, track_hls_aac_lc_abr4().await, AbrMode::manual(0))]
#[case::android_mixed_codec_auto(platform = android, track_hls_mixed_codec_abr4().await, AbrMode::Auto(None))]
#[case::android_aac_drm_auto(platform = android, track_hls_aac_lc_drm_abr4().await, AbrMode::Auto(None))]
#[case::android_aac_drm_manual0(platform = android, track_hls_aac_lc_drm_abr4().await, AbrMode::manual(0))]
async fn user_sim_seek_storm(#[case] kind: PreparedTrack, #[case] abr: AbrMode) {
    run_single(kind, abr, scenarios::seek_storm()).await;
}

/// **Auto-ABR up-switch + seek burst** — repro for the prod bug user
/// reports in `app.log`: after `commit_variant_switch reason=UpSwitch`
/// every subsequent seek returns `SeekOutOfRange` / false-EOF / hang.
/// Manual ABR (no switch) plays + seeks fine.
///
/// Parametrised over Auto (the bug path) AND Manual (the pin — must
/// always stay green). The Manual cases protect against accidentally
/// breaking the working path while fixing the Auto one.
#[kithara::test(tokio, multi_thread, timeout(Duration::from_secs(120)))]
#[case::aac_abr_auto(track_hls_aac_lc_abr4().await, AbrMode::Auto(None); cfg(not(android)))]
#[case::aac_abr_manual_top(track_hls_aac_lc_abr4().await, AbrMode::manual(3); cfg(not(android)))]
#[case::aac_abr_manual0(track_hls_aac_lc_abr4().await, AbrMode::manual(0); cfg(not(android)))]
#[case::mixed_codec_auto(track_hls_mixed_codec_abr4().await, AbrMode::Auto(None); cfg(not(android)))]
#[case::mixed_codec_manual_flac(track_hls_mixed_codec_abr4().await, AbrMode::manual(3); cfg(not(android)))]
#[case::aac_drm_auto(track_hls_aac_lc_drm_abr4().await, AbrMode::Auto(None); cfg(not(android)))]
#[case::aac_drm_manual_top(track_hls_aac_lc_drm_abr4().await, AbrMode::manual(3); cfg(not(android)))]
#[case::aac_drm_manual0(track_hls_aac_lc_drm_abr4().await, AbrMode::manual(0); cfg(not(android)))]
#[case::android_aac_abr_auto(platform = android, track_hls_aac_lc_abr4().await, AbrMode::Auto(None))]
#[case::android_aac_abr_manual_top(platform = android, track_hls_aac_lc_abr4().await, AbrMode::manual(3))]
#[case::android_aac_abr_manual0(platform = android, track_hls_aac_lc_abr4().await, AbrMode::manual(0))]
#[case::android_mixed_codec_auto(platform = android, track_hls_mixed_codec_abr4().await, AbrMode::Auto(None))]
#[case::android_mixed_codec_manual_flac(platform = android, track_hls_mixed_codec_abr4().await, AbrMode::manual(3))]
#[case::android_aac_drm_auto(platform = android, track_hls_aac_lc_drm_abr4().await, AbrMode::Auto(None))]
#[case::android_aac_drm_manual_top(platform = android, track_hls_aac_lc_drm_abr4().await, AbrMode::manual(3))]
#[case::android_aac_drm_manual0(platform = android, track_hls_aac_lc_drm_abr4().await, AbrMode::manual(0))]
async fn user_sim_auto_abr_upswitch_then_seek_burst(
    #[case] kind: PreparedTrack,
    #[case] abr: AbrMode,
) {
    run_single(kind, abr, scenarios::auto_abr_upswitch_then_seek_burst()).await;
}

// ─── Multi-track (DRM ↔ non-DRM) scenarios ──────────────────────────────────
// User reports the seek bug specifically on DRM. To stress the
// cleanup/re-init seam between encrypted and plain pipelines we
// queue mixed content and bounce between tracks. The matrix below
// covers each ordering of DRM/non-DRM combinations.

#[kithara::test(tokio, multi_thread, timeout(Duration::from_secs(120)))]
#[case::drm_then_plain(tracks_hls_aac_lc_drm_abr4_hls_aac_lc_abr4().await; cfg(not(android)))]
#[case::plain_then_drm(tracks_hls_aac_lc_abr4_hls_aac_lc_drm_abr4().await; cfg(not(android)))]
#[case::drm_then_mp3(tracks_hls_aac_lc_drm_abr4_mp3_file().await; cfg(not(android)))]
#[case::mp3_then_drm(tracks_mp3_file_hls_aac_lc_drm_abr4().await; cfg(not(android)))]
#[case::drm_then_flac(tracks_hls_aac_lc_drm_abr4_hls_mixed_codec_abr4().await; cfg(not(android)))]
#[case::flac_then_drm(tracks_hls_mixed_codec_abr4_hls_aac_lc_drm_abr4().await; cfg(not(android)))]
#[case::android_drm_then_plain(platform = android, tracks_hls_aac_lc_drm_abr4_hls_aac_lc_abr4().await)]
#[case::android_plain_then_drm(platform = android, tracks_hls_aac_lc_abr4_hls_aac_lc_drm_abr4().await)]
#[case::android_drm_then_mp3(platform = android, tracks_hls_aac_lc_drm_abr4_mp3_file().await)]
#[case::android_mp3_then_drm(platform = android, tracks_mp3_file_hls_aac_lc_drm_abr4().await)]
#[case::android_drm_then_flac(platform = android, tracks_hls_aac_lc_drm_abr4_hls_mixed_codec_abr4().await)]
#[case::android_flac_then_drm(platform = android, tracks_hls_mixed_codec_abr4_hls_aac_lc_drm_abr4().await)]
async fn user_sim_switch_track_then_seek(#[case] kinds: PreparedTracks) {
    run_multi(kinds, scenarios::switch_track_then_seek()).await;
}

/// Many `SelectAt` + seek bounces between two tracks. Lights up the
/// "previous DRM key state still mounted" path if there is one.
#[kithara::test(tokio, multi_thread, timeout(Duration::from_secs(180)))]
#[case::drm_plain(tracks_hls_aac_lc_drm_abr4_hls_aac_lc_abr4().await; cfg(not(android)))]
#[case::plain_drm(tracks_hls_aac_lc_abr4_hls_aac_lc_drm_abr4().await; cfg(not(android)))]
#[case::drm_mp3(tracks_hls_aac_lc_drm_abr4_mp3_file().await; cfg(not(android)))]
#[case::drm_flac(tracks_hls_aac_lc_drm_abr4_hls_mixed_codec_abr4().await; cfg(not(android)))]
#[case::android_drm_plain(platform = android, tracks_hls_aac_lc_drm_abr4_hls_aac_lc_abr4().await)]
#[case::android_plain_drm(platform = android, tracks_hls_aac_lc_abr4_hls_aac_lc_drm_abr4().await)]
#[case::android_drm_mp3(platform = android, tracks_hls_aac_lc_drm_abr4_mp3_file().await)]
#[case::android_drm_flac(platform = android, tracks_hls_aac_lc_drm_abr4_hls_mixed_codec_abr4().await)]
async fn user_sim_bounce_between_tracks_with_seeks(#[case] kinds: PreparedTracks) {
    run_multi(kinds, scenarios::bounce_between_tracks_with_seeks()).await;
}

/// Long play on first track, switch to next, seek inside immediately.
/// Mirrors the user's manual ride: settle into a track for a while,
/// then jump to another in the playlist and drag the playhead.
#[kithara::test(tokio, multi_thread, timeout(Duration::from_secs(180)))]
#[case::drm_then_plain(tracks_hls_aac_lc_drm_abr4_hls_aac_lc_abr4().await; cfg(not(android)))]
#[case::plain_then_drm(tracks_hls_aac_lc_abr4_hls_aac_lc_drm_abr4().await; cfg(not(android)))]
#[case::drm_then_mp3(tracks_hls_aac_lc_drm_abr4_mp3_file().await; cfg(not(android)))]
#[case::drm_then_flac(tracks_hls_aac_lc_drm_abr4_hls_mixed_codec_abr4().await; cfg(not(android)))]
#[case::android_drm_then_plain(platform = android, tracks_hls_aac_lc_drm_abr4_hls_aac_lc_abr4().await)]
#[case::android_plain_then_drm(platform = android, tracks_hls_aac_lc_abr4_hls_aac_lc_drm_abr4().await)]
#[case::android_drm_then_mp3(platform = android, tracks_hls_aac_lc_drm_abr4_mp3_file().await)]
#[case::android_drm_then_flac(platform = android, tracks_hls_aac_lc_drm_abr4_hls_mixed_codec_abr4().await)]
async fn user_sim_long_play_then_switch_then_seek(#[case] kinds: PreparedTracks) {
    run_multi(kinds, scenarios::long_play_then_switch_then_seek()).await;
}

/// Three-track DRM-heavy playlist: DRM → plain → DRM. The second
/// DRM track must initialise fresh — covers the per-track DRM key
/// state isolation path.
#[kithara::test(tokio, multi_thread, timeout(Duration::from_secs(180)))]
#[case::drm_plain_drm(tracks_hls_aac_lc_drm_abr4_hls_aac_lc_abr4_hls_aac_lc_drm_abr4().await; cfg(not(android)))]
#[case::plain_drm_plain(tracks_hls_aac_lc_abr4_hls_aac_lc_drm_abr4_hls_aac_lc_abr4().await; cfg(not(android)))]
#[case::android_drm_plain_drm(platform = android, tracks_hls_aac_lc_drm_abr4_hls_aac_lc_abr4_hls_aac_lc_drm_abr4().await)]
#[case::android_plain_drm_plain(platform = android, tracks_hls_aac_lc_abr4_hls_aac_lc_drm_abr4_hls_aac_lc_abr4().await)]
async fn user_sim_three_track_bounce_with_seeks(#[case] kinds: PreparedTracks) {
    // Walk all three with seeks: 0 → seek mid → 1 → seek mid → 2 → seek mid.
    let actions = vec![
        Action::RenderFor(Duration::from_secs(2)),
        Action::SeekRatio(0.5),
        Action::RenderFor(Duration::from_millis(800)),
        Action::SelectAt(1),
        Action::RenderFor(Duration::from_secs(2)),
        Action::SeekRatio(0.5),
        Action::RenderFor(Duration::from_millis(800)),
        Action::SelectAt(2),
        Action::RenderFor(Duration::from_secs(2)),
        Action::SeekRatio(0.5),
        Action::RenderFor(Duration::from_secs(2)),
    ];
    run_multi(kinds, actions).await;
}

// ─── Apple decoder backend (macOS/iOS) ─────────────────────────────────────
// Hardware-decoder path. Production users on Mac/iOS see the
// AudioToolbox path — repro the seek bugs on this backend too.
#[kithara::test(tokio, multi_thread, platform = apple, timeout(Duration::from_secs(60)))]
#[case::aac_abr_auto(track_hls_aac_lc_abr4().await, AbrMode::Auto(None); cfg(not(android)))]
#[case::aac_drm_auto(track_hls_aac_lc_drm_abr4().await, AbrMode::Auto(None); cfg(not(android)))]
#[case::android_aac_abr_auto(platform = android, track_hls_aac_lc_abr4().await, AbrMode::Auto(None))]
#[case::android_aac_drm_auto(platform = android, track_hls_aac_lc_drm_abr4().await, AbrMode::Auto(None))]
async fn user_sim_seek_storm_apple(#[case] kind: PreparedTrack, #[case] abr: AbrMode) {
    kithara_integration_tests::apple_warmup::warm_if_apple(DecoderBackend::Apple);
    run_single_backend(kind, abr, DecoderBackend::Apple, scenarios::seek_storm()).await;
}

#[kithara::test(tokio, multi_thread, platform = apple, timeout(Duration::from_secs(120)))]
#[case::aac_abr_auto(track_hls_aac_lc_abr4().await, AbrMode::Auto(None); cfg(not(android)))]
#[case::aac_drm_auto(track_hls_aac_lc_drm_abr4().await, AbrMode::Auto(None); cfg(not(android)))]
#[case::android_aac_abr_auto(platform = android, track_hls_aac_lc_abr4().await, AbrMode::Auto(None))]
#[case::android_aac_drm_auto(platform = android, track_hls_aac_lc_drm_abr4().await, AbrMode::Auto(None))]
async fn user_sim_long_play_then_seek_backward_apple(
    #[case] kind: PreparedTrack,
    #[case] abr: AbrMode,
) {
    kithara_integration_tests::apple_warmup::warm_if_apple(DecoderBackend::Apple);
    run_single_backend(
        kind,
        abr,
        DecoderBackend::Apple,
        scenarios::long_play_then_seek_backward(),
    )
    .await;
}

#[kithara::fixture]
async fn track_mp3_file() -> PreparedTrack {
    prepared_track(TrackKind::Mp3File).await
}

#[kithara::fixture]
async fn track_mp3_stream_hq() -> PreparedTrack {
    prepared_track(TrackKind::Mp3StreamHq).await
}

#[kithara::fixture]
async fn track_hls_aac_lc_abr4() -> PreparedTrack {
    prepared_track(TrackKind::HlsAacLcAbr4).await
}

#[kithara::fixture]
async fn track_hls_mixed_codec_abr4() -> PreparedTrack {
    prepared_track(TrackKind::HlsMixedCodecAbr4).await
}

#[kithara::fixture]
async fn track_hls_aac_lc_drm_abr4() -> PreparedTrack {
    prepared_track(TrackKind::HlsAacLcDrmAbr4).await
}

#[kithara::fixture]
async fn tracks_hls_aac_lc_drm_abr4_hls_aac_lc_abr4() -> PreparedTracks {
    prepared_tracks(&[TrackKind::HlsAacLcDrmAbr4, TrackKind::HlsAacLcAbr4]).await
}

#[kithara::fixture]
async fn tracks_hls_aac_lc_abr4_hls_aac_lc_drm_abr4() -> PreparedTracks {
    prepared_tracks(&[TrackKind::HlsAacLcAbr4, TrackKind::HlsAacLcDrmAbr4]).await
}

#[kithara::fixture]
async fn tracks_hls_aac_lc_drm_abr4_mp3_file() -> PreparedTracks {
    prepared_tracks(&[TrackKind::HlsAacLcDrmAbr4, TrackKind::Mp3File]).await
}

#[kithara::fixture]
async fn tracks_mp3_file_hls_aac_lc_drm_abr4() -> PreparedTracks {
    prepared_tracks(&[TrackKind::Mp3File, TrackKind::HlsAacLcDrmAbr4]).await
}

#[kithara::fixture]
async fn tracks_hls_aac_lc_drm_abr4_hls_mixed_codec_abr4() -> PreparedTracks {
    prepared_tracks(&[TrackKind::HlsAacLcDrmAbr4, TrackKind::HlsMixedCodecAbr4]).await
}

#[kithara::fixture]
async fn tracks_hls_mixed_codec_abr4_hls_aac_lc_drm_abr4() -> PreparedTracks {
    prepared_tracks(&[TrackKind::HlsMixedCodecAbr4, TrackKind::HlsAacLcDrmAbr4]).await
}

#[kithara::fixture]
async fn tracks_hls_aac_lc_drm_abr4_hls_aac_lc_abr4_hls_aac_lc_drm_abr4() -> PreparedTracks {
    prepared_tracks(&[
        TrackKind::HlsAacLcDrmAbr4,
        TrackKind::HlsAacLcAbr4,
        TrackKind::HlsAacLcDrmAbr4,
    ])
    .await
}

#[kithara::fixture]
async fn tracks_hls_aac_lc_abr4_hls_aac_lc_drm_abr4_hls_aac_lc_abr4() -> PreparedTracks {
    prepared_tracks(&[
        TrackKind::HlsAacLcAbr4,
        TrackKind::HlsAacLcDrmAbr4,
        TrackKind::HlsAacLcAbr4,
    ])
    .await
}
