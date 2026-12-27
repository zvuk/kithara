use ::kithara::{
    command::When,
    platform::{
        sync::mpsc,
        time::{self, Duration, Instant},
    },
    play::TrackSettingsChange,
    queue::QueueCommand,
    render::bridge::SlotMark,
    signal::SessionFrame,
    warp::StretchKind,
};
use kithara_integration_tests::{
    kithara,
    source_geometry::Capture,
    usdt_trace::{self, ProbeEvent},
};
use kithara_test_utils::{TestTempDir, temp_dir};

use super::speed_change::{onsets, playing_deck};

mod receipts;
mod ride;

const CHANNELS: usize = 2;
const SAMPLE_RATE: usize = 48_000;
const BLOCK: usize = 512;
const BLOCKS: usize = 700;
const CHANGES: [(usize, f32); 3] = [(0, 0.8), (160, 1.0), (440, 1.25)];
const BEAT_TOLERANCE: usize = SAMPLE_RATE * 15 / 1000;
const SCHEDULE_LEAD: usize = 32 * BLOCK + BLOCK / 2;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Timing {
    Control,
    Next,
    Scheduled,
}

struct Take {
    pcm: Vec<f32>,
    consumed: Vec<ProbeEvent>,
    requested: Vec<ProbeEvent>,
    applied: Vec<ProbeEvent>,
    geometry: Capture,
    mark: SlotMark,
    receipts: Vec<receipts::Applied>,
    scheduled_start: Option<usize>,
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
async fn capture(temp: &TestTempDir, backend: StretchKind, timing: Timing) -> Take {
    let trace = usdt_trace::scope();
    let (sender, receiver) = mpsc::channel();
    let harness = playing_deck(temp, backend, true, receipts::Factory(sender)).await;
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
            && let Some(current) = queue.current()
            && let Some(mark) = harness
                .deck_snapshot()
                .slots
                .iter()
                .find(|slot| {
                    slot.binding
                        .is_some_and(|binding| binding.item() == current.id)
                })
                .and_then(|slot| slot.mark)
        {
            playback_start = Some((block, mark));
        }
        if timing != Timing::Control
            && let Some((start, _)) = playback_start
            && let Some((_, speed)) = CHANGES.iter().find(|(at, _)| *at == block - start)
        {
            let change = TrackSettingsChange::Speed(*speed);
            let remaining = __hang_detector.remaining();
            harness
                .run(queue, move |q| {
                    if timing == Timing::Next {
                        q.configure_track(change).expect("accepted rate");
                        return;
                    }
                    let target = block * BLOCK + SCHEDULE_LEAD;
                    let frame = i64::try_from(target).expect("session frame");
                    let at = When::At(SessionFrame::new(frame));
                    q.post(QueueCommand::ConfigureTrack(change, at))
                        .expect("post scheduled rate")
                        .wait_until(Instant::now() + remaining)
                        .ok()
                        .expect("queue answered the timed command")
                        .expect("accepted scheduled rate");
                })
                .await;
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
    let (start, mark) = playback_start.expect("playback started with a source mark");
    let scheduled_start = (timing == Timing::Scheduled).then_some(start * BLOCK + SCHEDULE_LEAD);
    assert!(start + CHANGES[2].0 < BLOCKS, "capture includes both edges");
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
    let applied = trace.events_of("rate_applied");
    let item = queue.current().expect("playing pulse track").id;
    let (events, truncated) = usdt_trace::recorded();
    assert!(!truncated, "complete native event tape");
    drop(trace);
    let mut budget = Duration::ZERO;
    hang_park!(|remaining| budget = remaining);
    time::timeout(budget, harness.close())
        .await
        .expect("queue shutdown");
    hang_tick!();
    let geometry = Capture::from_events(
        u64::from(item),
        u32::try_from(SAMPLE_RATE).expect("fixture rate"),
        &events,
    )
    .expect("complete consumed source geometry");
    Take {
        pcm,
        consumed,
        requested,
        applied,
        geometry,
        mark,
        receipts: receiver.try_iter().collect(),
        scheduled_start,
    }
}

fn request(take: &Take, speed: f32) -> &ProbeEvent {
    take.requested
        .iter()
        .rev()
        .find(|event| event.field("target_rate_bits") == Some(u64::from(speed.to_bits())))
        .expect("requested region")
}

fn revision(take: &Take, speed: f32) -> u64 {
    request(take, speed)
        .field("request_revision")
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

fn assert_body(control: &Take, candidate: &Take) {
    let [intro, body_revision, outro] = CHANGES.map(|(_, speed)| revision(candidate, speed));
    let first = boundary(candidate, intro, body_revision);
    let last = boundary(candidate, body_revision, outro);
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
            actual.abs_diff(expected) <= BEAT_TOLERANCE,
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
    let control = capture(&temp_dir, backend, Timing::Control).await;
    let candidate = capture(&temp_dir, backend, Timing::Next).await;
    assert_body(&control, &candidate);
    ride::check(backend, &candidate);
}

#[kithara::test(tokio, multi_thread, serial, timeout(Heavy), hang_timeout_secs(5))]
#[case::signalsmith(StretchKind::Signalsmith)]
#[case::bungee(StretchKind::Bungee; cfg(all(not(android), not(all(target_os = "windows", target_env = "msvc")))))]
async fn scheduled_keylock_changes_reach_the_admitted_session_frame(
    temp_dir: TestTempDir,
    #[case] backend: StretchKind,
) {
    let take = capture(&temp_dir, backend, Timing::Scheduled).await;
    ride::check(backend, &take);
}
