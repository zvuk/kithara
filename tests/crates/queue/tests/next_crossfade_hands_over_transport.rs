#![cfg(not(target_arch = "wasm32"))]

use std::num::NonZeroU32;

use kithara::{
    events::{EventReceiver, TrackId},
    host::{HostConfig, HostSettings, MetronomeConfig, Tap},
    platform::time::{self, Duration, sleep},
    play::TrackSettingsChange,
    queue::{QueueControl, QueueEvent, Transition},
};
use kithara_integration_tests::{
    audio_artifact::{AudioArtifactTap, artifact_label},
    kithara,
    offline::{OfflinePlayer, OfflinePlayerOptions, TapProbe, asset_source},
    usdt_trace,
};
use kithara_test_fixtures::{assets, signal::rms};
use kithara_test_utils::pcm_oracle::{ContinuityOracle, OracleProfile};
use num_traits::AsPrimitive;

use crate::bufpool_ext::{TestPools, pools};

const SAMPLE_RATE: u32 = 44_100;
const CHANNELS: u16 = 2;
const BLOCK_FRAMES: usize = 512;
/// Blocks in one second of output at [`SAMPLE_RATE`], rounded up.
const BLOCKS_PER_SECOND: usize = (SAMPLE_RATE as usize).div_ceil(BLOCK_FRAMES);
const EDGE_FRAMES: usize = 4_410;

fn assert_continuity(pcm: &[f32], label: &str) {
    ContinuityOracle::check(OracleProfile::StrictUnit, pcm, CHANNELS, SAMPLE_RATE)
        .assert_clean(label);
}

fn window_rms(pcm: &[f32], end: usize, frames: usize) -> f32 {
    let width = frames * usize::from(CHANNELS);
    rms(&pcm[end - width..end])
}

fn assert_fixture_plateau(pcm: &[f32], end: usize, min: f32, max: f32, label: &str) {
    let level = window_rms(pcm, end, EDGE_FRAMES);
    assert!(
        level > min && level < max,
        "{label}: rms {level} outside ({min}, {max})"
    );
}

fn assert_crossfade_blend(pcm: &[f32]) {
    const ACTIVE_RMS: f32 = 0.05;
    const BLEND_MIN: f32 = 0.25;
    const BLEND_MAX: f32 = 0.70;
    const MIN_BLEND_WINDOWS: usize = 8;
    let width = BLOCK_FRAMES * usize::from(CHANNELS);
    let mut blend_windows = 0usize;
    let mut offset = 0usize;
    while offset + width <= pcm.len() {
        let level = rms(&pcm[offset..offset + width]);
        assert!(
            level > ACTIVE_RMS,
            "crossfade window at sample {offset} is silent: rms {level}"
        );
        if level > BLEND_MIN && level < BLEND_MAX {
            blend_windows += 1;
        }
        offset += width;
    }
    assert!(
        blend_windows >= MIN_BLEND_WINDOWS,
        "crossfade capture lacks intermediate quiet/loud blending: {blend_windows} windows"
    );
}

/// Renders `blocks` output blocks, giving the queue an owner pass before each
/// one the way the app's engine tick does, and returns the last block.
#[kithara_test_utils::kithara::hang_watchdog(ctx = String)]
async fn render(
    harness: &OfflinePlayer,
    queue: &QueueControl<TestPools>,
    blocks: usize,
    mut capture: Option<&mut (AudioArtifactTap, TapProbe)>,
    mut pcm: Option<&mut Vec<f32>>,
) -> Vec<f32> {
    let mut last = Vec::new();
    for block_index in 0..blocks {
        hang_tick!(format!("rendering transport block {block_index}/{blocks}"));
        harness
            .run(queue, QueueControl::tick)
            .await
            .expect("the queue takes its owner pass");
        last = harness.render(BLOCK_FRAMES).await;
        if let Some((artifact, master)) = capture.as_deref_mut() {
            artifact.push(&last);
            last = master.drain();
            assert_eq!(master.drops(), 0, "the master tap keeps every frame");
            assert_eq!(
                last.len(),
                BLOCK_FRAMES * 2,
                "the master tap sees the complete block"
            );
        }
        if let Some(pcm) = pcm.as_deref_mut() {
            pcm.extend_from_slice(&last);
        }
        hang_reset!();
    }
    last
}

/// Renders one block at a time until `done` holds, failing after `within`.
#[kithara_test_utils::kithara::hang_watchdog(ctx = String)]
#[kithara_test_utils::kithara::flash(io)]
async fn render_until(
    harness: &OfflinePlayer,
    queue: &QueueControl<TestPools>,
    what: &str,
    within: Duration,
    mut done: impl FnMut(&QueueControl<TestPools>) -> bool,
    mut capture: Option<&mut (AudioArtifactTap, TapProbe)>,
    mut pcm: Option<&mut Vec<f32>>,
) {
    let deadline = time::Instant::now() + within;
    loop {
        hang_tick!(format!(
            "{what}: current={:?}",
            queue.current().map(|track| track.id)
        ));
        render(
            harness,
            queue,
            1,
            capture.as_deref_mut(),
            pcm.as_deref_mut(),
        )
        .await;
        if done(queue) {
            hang_reset!();
            return;
        }
        assert!(
            time::Instant::now() < deadline,
            "{what}: not within {within:?}: current={:?}, playing={}, position={:?}",
            queue.current().map(|track| (track.id, track.status)),
            queue.is_playing(),
            queue.position_seconds()
        );
        sleep(Duration::from_millis(1)).await;
    }
}

#[kithara_test_utils::kithara::hang_watchdog(ctx = String)]
fn current_changed_to(events: &mut EventReceiver<QueueEvent>, id: TrackId) -> bool {
    let mut seen = false;
    while let Ok(event) = events.try_recv() {
        hang_tick!(format!("draining changes while waiting for track {id:?}"));
        seen |= matches!(event.event, QueueEvent::CurrentTrackChanged { id: Some(current) } if current == id);
        hang_reset!();
    }
    seen
}

#[kithara::test(tokio, platform = all, timeout(Long))]
#[case::one_second_fade(1.0, None)]
#[case::the_apps_five_second_fade(5.0, None)]
#[case::five_second_fade_at_a_set_tempo(5.0, Some(1.06))]
async fn a_next_press_hands_the_transport_to_the_track_it_crossfades_in(
    #[case] crossfade_seconds: f32,
    #[case] tempo: Option<f32>,
) {
    let artifact = AudioArtifactTap::from_env(&artifact_label(), SAMPLE_RATE, 2)
        .expect("crossfade listening artifact");
    let _trace = artifact.as_ref().map(|_| usdt_trace::scope());
    let session = HostConfig::offline(pools())
        .settings(
            HostSettings::builder()
                .sample_rate(NonZeroU32::new(SAMPLE_RATE).expect("sample rate"))
                .metronome(
                    MetronomeConfig::builder()
                        .enabled(artifact.is_some())
                        .build(),
                )
                .build(),
        )
        .build();
    let harness = OfflinePlayer::with_options(
        OfflinePlayerOptions::builder()
            .crossfade_duration(crossfade_seconds)
            .block_on_underrun(true)
            .build(),
        session,
    )
    .await;
    let mut capture = match artifact {
        Some(mut artifact) => {
            artifact.evidence(
                "capture_origin_session_frame",
                serde_json::json!(harness.host().position()),
            );
            artifact.evidence(
                "signal",
                serde_json::json!("constant-level DC transport diagnostic"),
            );
            artifact.evidence("crossfade_seconds", serde_json::json!(crossfade_seconds));
            artifact.evidence("requested_playing_rate", serde_json::json!(tempo));
            artifact.evidence("listening_tap", serde_json::json!("Host Output"));
            artifact.evidence("assertion_tap", serde_json::json!("Host Master"));
            let master = harness
                .host()
                .attach_tap(Tap::Master, BLOCK_FRAMES * 2)
                .await
                .expect("capture the same pre-metronome PCM as the ordinary scenario");
            Some((artifact, master))
        }
        None => None,
    };
    let queue = harness.player().clone();
    let mut pcm = Vec::new();
    let quiet = asset_source(&assets::constant_wav_quiet_30s());
    let loud = asset_source(&assets::constant_wav_loud_30s());
    let outgoing = harness
        .run(&queue, move |q| q.append(quiet))
        .await
        .expect("the deck takes the first track");
    let incoming = harness
        .run(&queue, move |q| q.append(loud))
        .await
        .expect("the deck takes the next track");
    harness
        .run(&queue, move |q| q.select(outgoing, Transition::None))
        .await
        .expect("the first track is selected");
    if let Some(rate) = tempo {
        harness
            .run(&queue, move |q| {
                q.configure_track(TrackSettingsChange::Speed(rate))
            })
            .await
            .expect("the deck takes the tempo");
    }
    harness.run(&queue, QueueControl::play).await;
    render_until(
        &harness,
        &queue,
        "the first track plays",
        Duration::from_secs(10),
        |q| q.is_playing() && q.position_seconds().is_some_and(|seconds| seconds > 1.0),
        capture.as_mut(),
        Some(&mut pcm),
    )
    .await;
    assert_eq!(queue.current().map(|track| track.id), Some(outgoing));
    assert_fixture_plateau(&pcm, pcm.len(), 0.05, 0.25, "quiet outgoing plateau");
    let fade_from = pcm.len();

    let mut events: EventReceiver<QueueEvent> = queue.subscribe();
    if let Some((artifact, _)) = capture.as_mut() {
        artifact.mark("Next requested");
    }
    harness
        .run(&queue, move |q| q.next(Transition::Crossfade))
        .await
        .expect("the Next press is accepted");
    let mut handed_over = false;
    render_until(
        &harness,
        &queue,
        "the crossfade hands the deck to the incoming track",
        Duration::from_secs_f32(crossfade_seconds + 10.0),
        |_| {
            handed_over |= current_changed_to(&mut events, incoming);
            handed_over
        },
        capture.as_mut(),
        Some(&mut pcm),
    )
    .await;
    assert_eq!(queue.current().map(|track| track.id), Some(incoming));
    if let Some((artifact, _)) = capture.as_mut() {
        artifact.mark("CurrentTrackChanged observed for incoming track");
        artifact.evidence(
            "handover_observed_session_frame",
            serde_json::json!(harness.host().position()),
        );
        artifact.evidence("incoming_track", serde_json::json!(u64::from(incoming)));
    }
    let fade_seconds: usize = crossfade_seconds.ceil().as_();
    render(
        &harness,
        &queue,
        (fade_seconds + 1) * BLOCKS_PER_SECOND,
        capture.as_mut(),
        Some(&mut pcm),
    )
    .await;
    let seam_samples = pcm.len();
    assert!(!pcm.is_empty(), "the crossfade capture keeps every block");
    assert_eq!(
        pcm.len() % (BLOCK_FRAMES * usize::from(CHANNELS)),
        0,
        "the crossfade capture keeps complete frames"
    );
    assert_fixture_plateau(
        &pcm[..seam_samples],
        seam_samples,
        0.50,
        0.98,
        "loud incoming plateau",
    );
    assert_crossfade_blend(&pcm[fade_from..seam_samples]);
    assert_continuity(&pcm[..seam_samples], "crossfade_seam");

    if let Some((artifact, _)) = capture.as_mut() {
        artifact.mark("Pause requested");
    }
    harness.run(&queue, QueueControl::pause).await;
    render(
        &harness,
        &queue,
        BLOCKS_PER_SECOND / 2,
        capture.as_mut(),
        Some(&mut pcm),
    )
    .await;
    let fade_samples = pcm.len();
    assert!(
        !queue.is_playing(),
        "Pause reaches the track that now sounds"
    );
    let held = queue
        .position_seconds()
        .expect("the paused track keeps a position");
    let paused = render(
        &harness,
        &queue,
        BLOCKS_PER_SECOND,
        capture.as_mut(),
        Some(&mut pcm),
    )
    .await;
    let silent_samples = pcm.len();
    let after = queue
        .position_seconds()
        .expect("the paused track keeps a position");
    assert!(
        (after - held).abs() < 0.05,
        "the paused track holds its position: {held:.3} -> {after:.3}"
    );
    assert!(
        rms(&paused) < 1e-4,
        "the paused deck is silent: rms {}",
        rms(&paused)
    );
    assert!(
        rms(&pcm[fade_samples..silent_samples]) < 1e-4,
        "the commanded pause interior is silent: rms {}",
        rms(&pcm[fade_samples..silent_samples])
    );
    let edge_samples = EDGE_FRAMES * usize::from(CHANNELS);
    let pause_from = seam_samples.saturating_sub(edge_samples);
    assert_continuity(&pcm[pause_from..fade_samples], "pause_resume");

    if let Some((artifact, _)) = capture.as_mut() {
        artifact.mark("Play requested after pause");
    }
    harness.run(&queue, QueueControl::play).await;
    let resumed = render(
        &harness,
        &queue,
        BLOCKS_PER_SECOND,
        capture.as_mut(),
        Some(&mut pcm),
    )
    .await;
    let resume_from = silent_samples.saturating_sub(edge_samples);
    assert_continuity(&pcm[resume_from..], "pause_resume");
    assert!(queue.is_playing(), "Play reaches the track that now sounds");
    assert_eq!(queue.current().map(|track| track.id), Some(incoming));
    let moved = queue
        .position_seconds()
        .expect("the resumed track keeps a position");
    assert!(
        moved > after + 0.5,
        "the resumed track advances: {after:.3} -> {moved:.3}"
    );
    assert!(
        rms(&resumed) > 1e-3,
        "the resumed track sounds: rms {}",
        rms(&resumed)
    );

    if let Some((artifact, _)) = capture.as_mut() {
        artifact.mark("incoming track resumed; all transport assertions passed");
    }
    drop(capture);
    drop(events);
    drop(queue);
    harness.close().await;
}

/// A track at a set tempo keeps sounding during an offline render.
/// The render waits for the stretched lane instead of outrunning it. No
/// window is silent, and the playhead moves at the tempo.
#[kithara::test(tokio, platform = all)]
#[kithara_test_utils::kithara::hang_watchdog(ctx = String)]
async fn a_track_at_a_set_tempo_keeps_sounding_through_an_offline_render() {
    const RATE: f32 = 1.06;
    const WINDOWS: usize = 12;
    let harness = OfflinePlayer::with_sample_rate(
        OfflinePlayerOptions::builder()
            .block_on_underrun(true)
            .build(),
        SAMPLE_RATE,
    )
    .await;
    let queue = harness.player().clone();
    let source = asset_source(&assets::constant_wav_quiet_30s());
    let track = harness
        .run(&queue, move |q| q.append(source))
        .await
        .expect("the deck takes the track");
    harness
        .run(&queue, move |q| q.select(track, Transition::None))
        .await
        .expect("the track is selected");
    harness
        .run(&queue, move |q| {
            q.configure_track(TrackSettingsChange::Speed(RATE))
        })
        .await
        .expect("the deck takes the tempo");
    harness.run(&queue, QueueControl::play).await;
    render_until(
        &harness,
        &queue,
        "the track plays",
        Duration::from_secs(10),
        |q| q.is_playing() && q.position_seconds().is_some_and(|seconds| seconds > 0.0),
        None,
        None,
    )
    .await;

    let window_blocks = BLOCKS_PER_SECOND / 4;
    let window_frames: f64 = (window_blocks * BLOCK_FRAMES).as_();
    let window_seconds = window_frames / f64::from(SAMPLE_RATE);
    let start = queue
        .position_seconds()
        .expect("the playing track has a position");
    for window in 0..WINDOWS {
        hang_tick!(format!("tempo render window {window}"));
        let block = render(&harness, &queue, window_blocks, None, None).await;
        hang_reset!();
        assert!(
            rms(&block) > 0.05,
            "window {window} sounds: rms {}",
            rms(&block)
        );
    }
    let moved = queue
        .position_seconds()
        .expect("the playing track has a position")
        - start;
    let windows: f64 = WINDOWS.as_();
    let expected = window_seconds * windows * f64::from(RATE);
    assert!(
        (moved - expected).abs() < 0.1,
        "the playhead moves at the tempo: {moved:.3}s against {expected:.3}s"
    );
    drop(queue);
    harness.close().await;
}
