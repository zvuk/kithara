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
use kithara_test_utils::TestTempDir;

use super::receipts;
use crate::speed_change::playing_deck;

pub(crate) const CHANNELS: usize = 2;
pub(crate) const SAMPLE_RATE: usize = 48_000;
pub(super) const BLOCK: usize = 512;
const BLOCKS: usize = 700;
pub(crate) const CHANGES: [(usize, f32); 3] = [(0, 0.8), (160, 1.0), (440, 1.25)];
pub(crate) const BEAT_TOLERANCE: usize = SAMPLE_RATE * 15 / 1000;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Timing {
    Control,
    Next,
    Scheduled,
}

pub(crate) struct Take {
    pub(crate) pcm: Vec<f32>,
    pub(crate) consumed: Vec<ProbeEvent>,
    pub(super) requested: Vec<ProbeEvent>,
    pub(super) applied: Vec<ProbeEvent>,
    pub(super) geometry: Capture,
    pub(super) mark: SlotMark,
    pub(super) receipts: Vec<receipts::Applied>,
    pub(super) scheduled_start: Option<usize>,
}

pub(crate) fn field(event: &ProbeEvent, name: &str) -> usize {
    usize::try_from(
        event
            .field(name)
            .unwrap_or_else(|| panic!("missing {name}")),
    )
    .expect("fixture coordinate fits usize")
}

#[kithara::flash(true)]
#[kithara_test_utils::kithara::hang_watchdog]
pub(crate) async fn capture(temp: &TestTempDir, backend: StretchKind, timing: Timing) -> Take {
    const SCHEDULE_LEAD: usize = 32 * BLOCK + BLOCK / 2;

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

pub(super) fn request(take: &Take, speed: f32) -> &ProbeEvent {
    take.requested
        .iter()
        .rev()
        .find(|event| event.field("target_rate_bits") == Some(u64::from(speed.to_bits())))
        .expect("requested region")
}

pub(crate) fn revision(take: &Take, speed: f32) -> u64 {
    request(take, speed)
        .field("request_revision")
        .expect("requested region revision")
}
