use std::num::NonZeroUsize;

use kithara::{
    self,
    broadcast::{Broadcast, BroadcastConfig, BroadcastHandle, BroadcastOutput},
    host::Tap,
    net::{HttpClient, NetOptions},
    output::{LiveOutput, OutputGroup},
    platform::{
        CancelScope,
        time::{Duration, WallInstant},
        tokio::task::spawn_blocking,
    },
    queue::TrackSource,
    signal::AudioSpec,
    worker::{Worker, WorkerConfig},
};
use kithara_integration_tests::{
    bufpool_ext::pools,
    offline::{
        LOCAL_LOAD_DEADLINE, OfflinePlayer, OfflinePlayerOptions, append_source_loaded,
        asset_source,
    },
};
use kithara_test_fixtures::unit_fixtures::broadcast_tone_wav;
use kithara_test_utils::wait_until;
use url::Url;

use super::origin::{Playlist, assert_carries_the_tone, decode_adts_left};

const SESSION_RATE: u32 = 44_100;
const TONE_HZ: f64 = 440.0;
const BLOCK_FRAMES: usize = 512;
const TARGET: Duration = Duration::from_millis(500);
const WINDOW: usize = 6;
const PRIMING_SKIP_FRAMES: usize = 4_410;
const MAX_BLOCKS: usize = 2_000;

async fn playing_harness() -> OfflinePlayer {
    let harness = OfflinePlayer::with_sample_rate(
        OfflinePlayerOptions::builder()
            .block_on_underrun(true)
            .build(),
        SESSION_RATE,
    )
    .await;
    let deck_source = TrackSource::Uri(asset_source(&broadcast_tone_wav()));
    let item = append_source_loaded(&harness, harness.player(), deck_source).await;
    harness
        .with_queue(move |player| {
            player
                .select(item, kithara::queue::Transition::None)
                .expect("select tone");
            player.play();
        })
        .await;
    harness
        .render_until_current(item, BLOCK_FRAMES, WallInstant::now() + LOCAL_LOAD_DEADLINE)
        .await;
    assert!(harness.player().playback_view().playing);
    harness
}

async fn render_blocks(harness: &OfflinePlayer, blocks: usize) -> Vec<f32> {
    let mut rendered = Vec::with_capacity(blocks * BLOCK_FRAMES * 2);
    for _ in 0..blocks {
        rendered.extend_from_slice(&harness.render(BLOCK_FRAMES).await);
        let _ = harness.tick_and_drain().await;
    }
    rendered
}

fn audible_frames(samples: &[f32]) -> usize {
    samples.iter().step_by(2).filter(|s| s.abs() > 0.0).count()
}

async fn render_tone(harness: &OfflinePlayer, frames: usize, prefix: &[f32]) {
    let mut audible = audible_frames(prefix);
    for _ in prefix.len() / (2 * BLOCK_FRAMES)..MAX_BLOCKS {
        let block = harness.render(BLOCK_FRAMES).await;
        let _ = harness.tick_and_drain().await;
        audible += audible_frames(&block);
        if audible >= frames {
            return;
        }
    }
    panic!("the session rendered {audible} of {frames} audible frames over {MAX_BLOCKS} blocks");
}

fn left_channel(interleaved: &[f32]) -> Vec<f32> {
    interleaved.iter().step_by(2).copied().collect()
}

struct OnAir {
    handle: BroadcastHandle,
    _worker: Worker,
    scope: CancelScope,
    client: HttpClient,
    base: Url,
}

struct GapOutput {
    gap_after_frames: Option<usize>,
    output: BroadcastOutput,
}

impl LiveOutput for GapOutput {
    fn reconfigure(&mut self, spec: AudioSpec) {
        self.output.reconfigure(spec);
    }

    fn write_stereo(&mut self, frames: usize, left: &[f32], right: &[f32]) {
        if let Some(remaining) = self.gap_after_frames {
            if remaining == 0 && frames > 0 {
                self.output.write_stereo(frames, &[], &[]);
                self.gap_after_frames = None;
            } else {
                self.gap_after_frames = Some(remaining.saturating_sub(frames));
            }
        }
        self.output.write_stereo(frames, left, right);
    }
}

impl OnAir {
    async fn get(&self, path: &str) -> Vec<u8> {
        let url = self.base.join(path).expect("a servable path");
        self.client
            .get_bytes(url, None)
            .await
            .unwrap_or_else(|error| panic!("the origin refused {path}: {error}"))
            .to_vec()
    }

    async fn listed_stream(&self, playlist: &Playlist) -> Vec<u8> {
        let mut stream = Vec::new();
        for entry in &playlist.entries {
            stream.extend_from_slice(&self.get(&format!("v/0/{}", entry.uri)).await);
        }
        stream
    }

    async fn start(
        harness: &OfflinePlayer,
        ring_samples: usize,
        gap_after_frames: Option<usize>,
    ) -> Self {
        let buffer_frames = ring_samples / 2;
        let scope = CancelScope::new(None);
        let worker = Worker::new(WorkerConfig::new());
        let pools = pools();
        let config = BroadcastConfig::builder(worker.clone(), pools.clone())
            .cancel(scope.token())
            .sample_rate(SESSION_RATE)
            .channels(2)
            .segment_target(TARGET)
            .window(WINDOW)
            .tick_frames(NonZeroUsize::new(BLOCK_FRAMES).expect("nonzero render block"))
            .buffer_frames(
                NonZeroUsize::new(buffer_frames).expect("test broadcast buffer is non-zero"),
            )
            .build();
        let (output, handle) = Broadcast::start(config).expect("go on air");
        let mut outputs = OutputGroup::new();
        outputs.push(GapOutput {
            gap_after_frames,
            output,
        });
        harness
            .host()
            .attach_outputs(Tap::Master, outputs)
            .await
            .expect("enable the master output group");
        let base = Url::parse(handle.url()).expect("the handle reports a URL");
        let client = HttpClient::new(NetOptions::default(), pools, scope.token());

        Self {
            handle,
            _worker: worker,
            scope,
            client,
            base,
        }
    }

    async fn finish(self) -> (Self, Playlist) {
        let on_air = spawn_blocking(move || {
            self.handle.stop();
            self
        })
        .await
        .expect("broadcast drain task completes");
        let status = on_air.handle.status();
        assert!(status.last_error.is_none(), "{:?}", status.last_error);
        assert!(!status.is_live, "the packager did not finish");
        let text = String::from_utf8(on_air.get("v/0/live.m3u8").await).expect("playlist text");
        assert!(text.contains("#EXT-X-ENDLIST\n"), "{text}");
        (on_air, Playlist::parse(text))
    }
}

impl Drop for OnAir {
    fn drop(&mut self) {
        self.scope.cancel();
    }
}

#[kithara::test(tokio)]
async fn the_session_renders_the_source_tone() {
    let harness = playing_harness().await;
    let rendered = render_blocks(&harness, 200).await;
    assert_carries_the_tone(
        &left_channel(&rendered),
        TONE_HZ,
        SESSION_RATE,
        "the rendered mix",
    );
    harness.close().await;
}

#[kithara::test(tokio, timeout(Heavy))]
async fn the_engine_mix_reaches_an_http_client_as_the_source_tone() {
    const ROOMY_RING: usize = MAX_BLOCKS * BLOCK_FRAMES * 2;
    const TONE_RENDER_FRAMES: usize = 110_250;

    let harness = playing_harness().await;
    let on_air = OnAir::start(&harness, ROOMY_RING, None).await;

    render_tone(&harness, TONE_RENDER_FRAMES, &[]).await;
    let (on_air, playlist) = on_air.finish().await;

    let decoded = decode_adts_left(on_air.listed_stream(&playlist).await).await;

    assert_eq!(
        on_air.handle.status().dropped_samples,
        0,
        "a ring sized for the whole render leaves the packager no reason to drop"
    );
    assert!(
        decoded.len() >= TONE_RENDER_FRAMES / 2,
        "the fetched segments must carry the tone that went on air, got {} of \
         {TONE_RENDER_FRAMES} frames",
        decoded.len()
    );
    assert_carries_the_tone(
        &decoded[PRIMING_SKIP_FRAMES..],
        TONE_HZ,
        SESSION_RATE,
        "the fetched stream",
    );
    drop(on_air);
    harness.close().await;
}

#[kithara::test(tokio, timeout(Heavy))]
async fn an_intake_gap_breaks_the_served_playlist() {
    const PREFIX_BLOCKS: usize = 100;
    const PREFIX_FRAMES: usize = PREFIX_BLOCKS * BLOCK_FRAMES;
    const ROOMY_RING: usize = MAX_BLOCKS * BLOCK_FRAMES * 2;
    const TONE_FRAMES: usize = 119_070;
    const PUBLICATION_DEADLINE: Duration = Duration::from_secs(20);
    const TAIL_TONE_FRAMES: usize = 4_410;

    let harness = playing_harness().await;
    let on_air = OnAir::start(&harness, ROOMY_RING, Some(PREFIX_FRAMES)).await;
    let start = harness.host().position();

    let prefix = render_blocks(&harness, PREFIX_BLOCKS).await;
    wait_until(PUBLICATION_DEADLINE, "publish the pre-gap segments", || {
        on_air.handle.status().segments >= 2
    })
    .await
    .expect("the worker publishes audio before the gap");
    let before_gap = on_air.handle.status().segments;
    render_tone(&harness, TONE_FRAMES, &prefix).await;
    let (on_air, playlist) = on_air.finish().await;

    let rendered_frames = harness.host().position() - start;
    assert!(
        playlist
            .entries
            .iter()
            .zip(playlist.sequences())
            .any(|(entry, seq)| seq >= before_gap && entry.discontinuity),
        "no break after {before_gap} published segments in {rendered_frames} frames: {}",
        playlist.text
    );
    let after_break = playlist
        .uris_after_last_discontinuity()
        .expect("the published break starts a new sequence");
    assert!(
        on_air.handle.status().dropped_samples > 0,
        "the service counts what the producer lost"
    );

    let mut stream = Vec::new();
    for uri in &after_break {
        stream.extend_from_slice(&on_air.get(&format!("v/0/{uri}")).await);
    }
    let decoded = decode_adts_left(stream).await;

    assert!(
        decoded.len() >= TAIL_TONE_FRAMES,
        "the segments after the break must carry {TAIL_TONE_FRAMES} frames to judge, got {}",
        decoded.len()
    );
    assert_carries_the_tone(
        &decoded[decoded.len() - TAIL_TONE_FRAMES..],
        TONE_HZ,
        SESSION_RATE,
        "the stream after the break",
    );
    drop(on_air);
    harness.close().await;
}
