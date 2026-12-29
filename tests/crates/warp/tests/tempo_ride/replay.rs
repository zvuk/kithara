use ::kithara::{
    render::LaneFrame,
    signal::{AudioChunk, AudioChunkInfo, AudioSpec, SourceSpan},
    sync::SpeedCurve,
    warp::{StretchKind, Warp, WarpRenderer},
};
use assert_no_alloc::assert_no_alloc;
use kithara_integration_tests::{audio_artifact::write_audio_artifact, source_geometry::Interval};
use kithara_test_fixtures::{assets::rhythm_wav_deck_b_120bpm_48k, reference};
use kithara_test_utils::{
    bufpool::{Pools, TestPools, pools, sample_buffer},
    kithara,
    tracing::subscriber::{self, NoSubscriber},
};
use num_traits::ToPrimitive;
use serde::Serialize;

use super::session::{
    BEAT_TOLERANCE, BLOCK, CHANGES, CHANNELS, SAMPLE_RATE, Take, field, request, revision,
};
use crate::{
    prepared::{drain_prepared, render_prepared, reset_prepared},
    speed_change::{deck_config, onsets},
};

#[derive(Serialize)]
struct Change {
    speed: f32,
    revision: u64,
    requested_at: usize,
    scheduled_at: Option<usize>,
    applied_at: usize,
    presented_at: usize,
    expected_source_frame: f64,
    live_latency_frames: usize,
    replay_latency_frames: usize,
}

#[derive(Serialize)]
struct Beat {
    source: usize,
    expected: usize,
    queue: usize,
    replay: usize,
}

fn source_at(origin: usize, change: Option<&Change>, frame: usize) -> f64 {
    let (start, source, speed) = change.map_or((origin, 0.0, 1.0), |change| {
        (
            change.applied_at,
            change.expected_source_frame,
            change.speed,
        )
    });
    source + (frame - start).to_f64().expect("output distance") * f64::from(speed)
}

fn check_span(span: SourceSpan, at: usize, origin: usize, change: Option<&Change>) {
    assert!(span.is_affine(), "each command sets a constant rate");
    for offset in [0, span.output_frames()] {
        let frame = at + usize::try_from(offset).expect("output offset");
        let expected = source_at(origin, change, frame);
        let actual =
            span.seconds_at(offset).expect("source boundary") * f64::from(span.sample_rate().get());
        assert!(
            (actual - expected).abs() < 1e-6,
            "output {frame}: expected source {expected}, heard {actual}"
        );
    }
}

struct Replay<'a> {
    renderer: WarpRenderer<TestPools>,
    pools: Pools,
    spec: AudioSpec,
    input: &'a [f32],
    cursor: usize,
    pcm: Vec<f32>,
}

impl Replay<'_> {
    fn change(
        &mut self,
        take: &Take,
        at: usize,
        span: SourceSpan,
        index: usize,
        source: f64,
    ) -> Change {
        let &(block, speed) = CHANGES.get(index).expect("scheduled rate change");
        let revision = revision(take, speed);
        assert_eq!(span.render_revision(), revision);
        let requested_at = field(request(take, speed), "session_frame");
        let receipt = take
            .receipts
            .iter()
            .find(|receipt| receipt.revision == revision)
            .expect("applied lane receipt");
        let session = take.mark.session_at(receipt.at).expect("same playing lane");
        let applied_at = usize::try_from(i64::from(session)).expect("session frame");
        let scheduled_at = take.scheduled_start.map(|start| start + block * BLOCK);
        if let Some(target) = scheduled_at {
            assert_eq!(applied_at, target, "lane missed the scheduled speed change");
        }
        assert!(
            requested_at <= applied_at,
            "rate applied before its request"
        );
        assert_eq!(at, applied_at, "device missed the admitted lane boundary");
        let applied = take
            .applied
            .iter()
            .find(|event| event.field("request_revision") == Some(revision))
            .expect("Warp applied the requested revision");
        assert_eq!(
            applied.field("applied_rate_bits"),
            Some(u64::from(speed.to_bits()))
        );
        self.renderer
            .set_speed(SpeedCurve::Constant(speed), revision)
            .expect("accepted queue speed");
        let latency = self
            .renderer
            .prepare_engine_latency(self.spec)
            .expect("prepared latency")
            .get();
        assert_eq!(latency == 0, speed == 1.0, "native keylock latency");
        assert_eq!(
            receipt.latency, latency,
            "published lane latency at {speed}"
        );
        Change {
            speed,
            revision,
            requested_at,
            scheduled_at,
            applied_at,
            presented_at: at,
            expected_source_frame: if speed == 1.0 { source.round() } else { source },
            live_latency_frames: receipt.latency,
            replay_latency_frames: latency,
        }
    }

    fn finish(&mut self) {
        self.renderer.prepare(self.spec);
        let tail = assert_no_alloc(|| drain_prepared(&mut self.renderer, BLOCK))
            .expect("bounded drain")
            .expect("native lookahead remains");
        assert!((1..=BLOCK).contains(&tail.frames()));
        assert!(tail.samples.iter().all(|sample| sample.is_finite()));
        drop(tail);
        assert_no_alloc(|| reset_prepared(&mut self.renderer));
        self.renderer.prepare(self.spec);
        assert!(
            assert_no_alloc(|| drain_prepared(&mut self.renderer, BLOCK))
                .expect("reset drain")
                .is_none()
        );
    }

    #[kithara::hang_watchdog]
    fn render(&mut self, interval: Interval) {
        let span = interval.source;
        let mut offset = 0;
        while offset < span.output_frames() {
            hang_tick!();
            let left = usize::try_from(span.output_frames() - offset).expect("output count");
            let budget = BLOCK.min(left);
            self.renderer.prepare(self.spec);
            let mut meta = AudioChunkInfo {
                spec: self.spec,
                frame_offset: u64::try_from(self.cursor).expect("source cursor"),
                source_revision: interval.identity.source_revision,
                media_origin: interval.identity.media_origin,
                ..Default::default()
            };
            let remaining = self.input.len() / CHANNELS - self.cursor;
            let frames = self
                .renderer
                .prepare_source_window(meta, remaining, budget)
                .expect("prepared source")
                .get();
            let protected = self
                .renderer
                .prepared_output_frontier()
                .expect("protected output")
                .get();
            let latency = self.renderer.engine_latency().get();
            let end = self.cursor + frames;
            meta.frames = u32::try_from(frames).expect("source frames");
            let samples = &self.input[self.cursor * CHANNELS..end * CHANNELS];
            let input = AudioChunk::new(meta, sample_buffer(&self.pools, samples));
            let output = assert_no_alloc(|| render_prepared(&mut self.renderer, input))
                .continue_value()
                .expect("prepared quantum")
                .expect("audible output");
            assert!((1..=budget).contains(&output.frames()));
            assert!(protected >= output.frames() + latency);
            assert!(output.samples.iter().all(|sample| sample.is_finite()));
            let actual = output.meta.source_span.expect("rendered source span");
            assert!(actual.is_affine());
            assert_eq!(actual.render_revision(), span.render_revision());
            let frames = u64::try_from(output.frames()).expect("PCM frames");
            assert_eq!(actual.output_frames(), frames);
            assert_eq!(frames, u64::from(output.meta.frames));
            for frame in [0, actual.output_frames()] {
                assert_eq!(
                    actual.source_ratio_at(frame),
                    span.source_ratio_at(offset + frame),
                    "queue and prepared render disagree at revision {}",
                    span.render_revision()
                );
            }
            self.cursor = end;
            self.pcm.extend_from_slice(&output.samples);
            offset += actual.output_frames();
            hang_reset!();
        }
    }
}

fn beats(take: &Take, origin: usize, replay: &Replay<'_>, changes: &[Change]) -> Vec<Beat> {
    let queue = onsets(&take.pcm);
    let prepared = onsets(&replay.pcm);
    let mut beats = Vec::new();
    let period = SAMPLE_RATE / 2;
    let source_end = replay.input.len() / CHANNELS;
    let output_end = take.pcm.len() / CHANNELS;
    for (index, change) in changes.iter().enumerate() {
        let end = changes
            .get(index + 1)
            .map_or(output_end, |next| next.applied_at);
        let before = beats.len();
        for source in (period..source_end).step_by(period) {
            let delta = source.to_f64().expect("source beat") - change.expected_source_frame;
            if delta < 0.0 {
                continue;
            }
            let offset = (delta / f64::from(change.speed))
                .round()
                .to_usize()
                .expect("beat output");
            let expected = change.applied_at + offset;
            if expected >= end || expected + BEAT_TOLERANCE >= output_end {
                break;
            }
            let heard = queue
                .iter()
                .map(|beat| beat.frame)
                .min_by_key(|frame| frame.abs_diff(expected))
                .expect("queue beats");
            let rendered = prepared
                .iter()
                .map(|beat| origin + beat.frame)
                .min_by_key(|frame| frame.abs_diff(expected))
                .expect("prepared beats");
            beats.push(Beat {
                source,
                expected,
                queue: heard,
                replay: rendered,
            });
        }
        assert!(beats.len() > before, "no complete beat at {}", change.speed);
    }
    beats
}

pub(crate) fn check(backend: StretchKind, take: &Take) {
    let asset = rhythm_wav_deck_b_120bpm_48k();
    let source = reference::authored(&asset).expect("authored pulse track");
    let entry_frame = LaneFrame {
        segment: take.mark.lane.segment,
        frame: 0,
    };
    let first = i64::from(take.mark.session_at(entry_frame).expect("lane origin"));
    assert_eq!(take.geometry.first_frame(), Some(first));
    let end = i64::try_from(take.pcm.len() / CHANNELS).expect("output length");
    let intervals = take.geometry.trajectory(first..end).expect("unbroken ride");
    let entry = intervals.first_key_value().expect("presented track").1;
    let origin = usize::try_from(first).expect("device origin");
    let spec = entry.identity.spec;
    assert_eq!(source.sample_rate, spec.sample_rate.get());
    assert_eq!(source.channels, spec.channels());
    assert_eq!(entry.segment, take.mark.lane.segment.get());
    assert_eq!(entry.source.start(), 0);
    let config = deck_config(backend, true);
    let pools = pools();
    let mut replay = Replay {
        renderer: Warp::new((), &config).renderer(spec, pools.clone()),
        pools,
        spec,
        input: &source.samples,
        cursor: 0,
        pcm: Vec::with_capacity(take.pcm.len()),
    };
    let mut changes = Vec::new();
    let _detached = subscriber::set_default(NoSubscriber::default());
    for (&at, &interval) in &intervals {
        assert_eq!(interval.identity, entry.identity);
        assert_eq!(interval.segment, entry.segment);
        let at = usize::try_from(at).expect("device frame");
        assert_eq!(origin + replay.pcm.len() / CHANNELS, at);
        let span = interval.source;
        let current = span.render_revision();
        if changes.is_empty() && current != revision(take, CHANGES[0].1) {
            replay
                .renderer
                .set_speed(SpeedCurve::Constant(1.0), current)
                .expect("unity lead");
        } else if changes.is_empty() || replay.renderer.render_revision() != current {
            let start = source_at(origin, changes.last(), at);
            changes.push(replay.change(take, at, span, changes.len(), start));
        }
        check_span(span, at, origin, changes.last());
        replay.render(interval);
    }
    assert_eq!(changes.len(), CHANGES.len());
    assert_eq!(origin * CHANNELS + replay.pcm.len(), take.pcm.len());
    replay.finish();
    let beats = beats(take, origin, &replay, &changes);
    let timing = if take.scheduled_start.is_some() {
        "scheduled"
    } else {
        "next"
    };
    write_audio_artifact(
        &format!("warp-native-ride-{timing}-{backend}"),
        source.sample_rate,
        source.channels,
        &[("queue", &take.pcm), ("prepared", &replay.pcm)],
        &serde_json::json!({
            "asset": asset.entry().id,
            "backend": backend.to_string(),
            "keylock": true,
            "prepared_output_origin": origin,
            "changes": changes,
            "beats": beats,
            "tolerance_frames": BEAT_TOLERANCE,
        }),
    )
    .expect("native ride evidence");
    for beat in beats {
        assert!(
            beat.queue.abs_diff(beat.expected) <= BEAT_TOLERANCE
                && beat.replay.abs_diff(beat.expected) <= BEAT_TOLERANCE,
            "{backend} source {}: expected {}, queue {}, prepared {}",
            beat.source,
            beat.expected,
            beat.queue,
            beat.replay,
        );
    }
}
