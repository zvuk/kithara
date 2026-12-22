//! Queue corpus: `rhythm_wav_deck_b_120bpm_48k`, fixed stereo 48 kHz pulses.
//! Asset ids are content addresses in the fixture manifest. The same asset
//! and product decoder supply an independent unity control.
//!
//! Commands request 0.8, 1.0, then 1.25; assertions use consumed
//! source/output coordinates, not command submission time or an assumed
//! render-ahead depth. Settled body PCM is bit-exact. Boundary gaps are at
//! most one frame. Three held-out control beats must land within 15 ms in
//! the unity body.

use ::kithara::{
    platform::time::{self, Duration},
    play::TrackSettingsChange,
    warp::StretchKind,
};
use kithara_integration_tests::{
    kithara,
    usdt_trace::{self, ProbeEvent},
};
use kithara_test_utils::{TestTempDir, temp_dir};

use super::speed_change::{onsets, playing_deck};

const CHANNELS: usize = 2;
const SAMPLE_RATE: usize = 48_000;
const BLOCK: usize = 512;
const BLOCKS: usize = 700;

struct Take {
    pcm: Vec<f32>,
    consumed: Vec<ProbeEvent>,
    requested: Vec<ProbeEvent>,
}

fn field(event: &ProbeEvent, name: &str) -> usize {
    usize::try_from(
        event
            .field(name)
            .unwrap_or_else(|| panic!("missing {name}")),
    )
    .expect("fixture coordinate fits usize")
}

#[kithara::flash(true)]
#[kithara_test_utils::kithara::hang_watchdog]
async fn capture(temp: &TestTempDir, backend: StretchKind, warped: bool) -> Take {
    let trace = usdt_trace::scope();
    let harness = playing_deck(temp, backend, true).await;
    let queue = harness.player();
    let mut pcm = Vec::with_capacity(BLOCKS * BLOCK * CHANNELS);
    let period = Duration::from_secs_f64(
        f64::from(u32::try_from(BLOCK).expect("block fits u32"))
            / f64::from(u32::try_from(SAMPLE_RATE).expect("rate fits u32")),
    );
    let mut warmed = None;
    let mut playback_start = None;
    for block in 0..BLOCKS {
        hang_tick!();
        if playback_start.is_none()
            && queue.playback_view().playing
            && queue.current().is_some_and(|current| {
                harness.deck_snapshot().slots.iter().any(|slot| {
                    slot.mark.is_some()
                        && slot
                            .binding
                            .is_some_and(|binding| binding.item() == current.id)
                })
            })
        {
            playback_start = Some(block);
        }
        if warped
            && let Some(start) = playback_start
            && let Some((_, speed)) = [(0, 0.8), (160, 1.0), (440, 1.25)]
                .iter()
                .find(|(at, _)| *at == block - start)
        {
            let speed = *speed;
            harness
                .run(queue, move |q| {
                    q.configure_track(TrackSettingsChange::Speed(speed))
                })
                .await
                .expect("accepted rate");
        }
        if block == 48 {
            warmed = Some(harness.metrics().underruns());
        }
        let (started, output) = harness.render_timed(BLOCK).await;
        assert_eq!(output.len(), BLOCK * CHANNELS);
        assert!(output.iter().all(|sample| sample.is_finite()));
        pcm.extend(output);
        time::sleep(period.saturating_sub(started.elapsed())).await;
        hang_reset!();
    }
    assert!(
        playback_start.expect("playback started with a source mark") + 440 < BLOCKS,
        "capture includes both warped edges"
    );
    assert_eq!(
        harness.metrics().underruns(),
        warmed.expect("warmup completed")
    );
    assert_eq!(
        trace.events_of("source_opened").len(),
        1,
        "one source, no reload"
    );
    let consumed = trace.events_of("pcm_consumed");
    let requested = trace.events_of("rate_requested");
    assert!(!usdt_trace::recorded().1, "complete native event tape");
    drop(trace);
    let mut budget = Duration::ZERO;
    hang_park!(|remaining| budget = remaining);
    time::timeout(budget, harness.close())
        .await
        .expect("queue shutdown");
    hang_tick!();
    Take {
        pcm,
        consumed,
        requested,
    }
}

fn revision(take: &Take, speed: f32) -> u64 {
    take.requested
        .iter()
        .rev()
        .find(|event| event.field("target_rate_bits") == Some(u64::from(speed.to_bits())))
        .and_then(|event| event.field("request_revision"))
        .expect("requested region revision")
}

fn boundary(take: &Take, from: u64, to: u64) -> usize {
    let at = take
        .consumed
        .iter()
        .position(|event| event.field("render_revision") == Some(to))
        .expect("region reached the device");
    let previous = &take.consumed[at.checked_sub(1).expect("preceding warped region")];
    let next = &take.consumed[at];
    assert_eq!(
        previous.field("render_revision"),
        Some(from),
        "preceding region"
    );
    assert!(
        field(previous, "output_end").abs_diff(field(next, "output_start")) <= 1,
        "region output seam loses no frame"
    );
    assert!(
        field(previous, "source_end").abs_diff(field(next, "source_start")) <= 1,
        "region source seam stays within one frame"
    );
    field(next, "output_start")
}

fn unity_reference(take: &Take) -> Vec<Option<[f32; CHANNELS]>> {
    let end = take
        .consumed
        .iter()
        .map(|event| field(event, "source_end"))
        .max()
        .expect("unity source coverage");
    let mut reference = vec![None; end];
    for event in &take.consumed {
        let output = field(event, "output_start")..field(event, "output_end");
        let source = field(event, "source_start")..field(event, "source_end");
        assert_eq!(output.len(), source.len(), "control stays at native unity");
        let samples = take.pcm[output.start * CHANNELS..output.end * CHANNELS]
            .as_chunks::<CHANNELS>()
            .0;
        for (frame, samples) in source.zip(samples) {
            reference[frame] = Some(*samples);
        }
    }
    reference
}

/// A half-second margin excludes the finite retirement tail from PCM identity.
fn assert_body(control: &Take, candidate: &Take) {
    let body_revision = revision(candidate, 1.0);
    let first = boundary(candidate, revision(candidate, 0.8), body_revision);
    let last = boundary(candidate, body_revision, revision(candidate, 1.25));
    let interior = first + SAMPLE_RATE / 2..last;
    assert!(
        interior.len() >= SAMPLE_RATE * 2,
        "two-second settled unity body"
    );
    let reference = unity_reference(control);
    let mut checked = 0;
    for event in &candidate.consumed {
        let output = field(event, "output_start")..field(event, "output_end");
        let start = output.start.max(interior.start);
        let end = output.end.min(interior.end);
        if start >= end {
            continue;
        }
        assert_eq!(event.field("render_revision"), Some(body_revision));
        assert_eq!(
            output.len(),
            field(event, "source_end") - field(event, "source_start")
        );
        for frame in start..end {
            let source = field(event, "source_start") + frame - output.start;
            let expected = reference[source].expect("control covers the exact body source");
            let actual = &candidate.pcm[frame * CHANNELS..(frame + 1) * CHANNELS];
            assert_eq!(
                actual[0].to_bits(),
                expected[0].to_bits(),
                "left source frame {source}"
            );
            assert_eq!(
                actual[1].to_bits(),
                expected[1].to_bits(),
                "right source frame {source}"
            );
            checked += 1;
        }
    }
    assert_eq!(checked, interior.len(), "no uncovered body frames");
    assert_body_beats(control, candidate, interior);
}

fn assert_body_beats(control: &Take, candidate: &Take, interior: std::ops::Range<usize>) {
    let heard = onsets(&candidate.pcm);
    let mut checked = 0;
    for beat in onsets(&control.pcm) {
        let event = control
            .consumed
            .iter()
            .find(|event| {
                (field(event, "output_start")..field(event, "output_end")).contains(&beat.frame)
            })
            .expect("control beat source mapping");
        let source = field(event, "source_start") + beat.frame - field(event, "output_start");
        let Some(event) = candidate.consumed.iter().find(|event| {
            (field(event, "source_start")..field(event, "source_end")).contains(&source)
                && interior.contains(&field(event, "output_start"))
        }) else {
            continue;
        };
        let expected = field(event, "output_start") + source - field(event, "source_start");
        let actual = heard
            .iter()
            .min_by_key(|beat| beat.frame.abs_diff(expected))
            .expect("candidate body beats")
            .frame;
        assert!(
            actual.abs_diff(expected) <= SAMPLE_RATE * 15 / 1000,
            "held-out body beat: {actual} vs {expected}"
        );
        checked += 1;
    }
    assert!(
        checked >= 3,
        "three held-out body beats required, got {checked}"
    );
}

#[kithara::test(tokio, multi_thread, serial, timeout(Heavy), hang_timeout_secs(5))]
#[case::signalsmith(StretchKind::Signalsmith)]
#[case::bungee(StretchKind::Bungee; cfg(all(not(android), not(all(target_os = "windows", target_env = "msvc")))))]
async fn native_unity_body_between_warped_edges_keeps_source_pcm_and_beats(
    temp_dir: TestTempDir,
    #[case] backend: StretchKind,
) {
    let control = capture(&temp_dir, backend, false).await;
    let candidate = capture(&temp_dir, backend, true).await;
    assert_body(&control, &candidate);
}
