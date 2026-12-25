use std::{collections::BTreeMap, num::NonZeroU32, panic::AssertUnwindSafe};

use futures::FutureExt;
use kithara::{
    abr::{AbrEvent, AbrHandle, AbrReason},
    audio::DecoderBackend as EventDecoderBackend,
    command::When,
    decode::DecoderBackend,
    events::{EventReceiver, TryRecvError},
    hls::AbrMode,
    platform::{
        sync::mpsc,
        time::{Duration, Instant, sleep},
    },
    play::{DeckFxChange, RouteKnob, TrackStatus},
    render::bridge::SlotState,
    signal::{AudioSpec, ChannelLayout},
};
use kithara_integration_tests::{auto, kithara, source_geometry::Interval, usdt_trace};
use kithara_test_fixtures::{
    hls_fixtures::load_variant,
    variant_input::{AlignmentLadder, TWO_DECK_ALIGNMENT_FRAMES, two_deck_alignment_inputs},
};

use super::{
    super::{LOAD_TIMEOUT, ProductHarness, SEQUENTIAL_SYNC, SyncCase, native_start_at},
    capture::{DeckProbe, capture_slot},
    ladder,
    measurement::{ALIGNMENT_FRAMES, Offset, offset},
};

const RATE: usize = 48_000;
const BLOCK: usize = 128;
const CASE: SyncCase = SyncCase {
    id: "two-deck-variant-alignment",
    paused: true,
    ..SEQUENTIAL_SYNC
}
.gridded();
const POSITION_FAILURE_CAP: usize = 32;
const SEEK_SECS: f64 = 4.0;
const SEEK_WINDOW_END: f64 = 6.5;
const TEMPO_RATIO: f64 = 1.08;
const TEMPO_TOLERANCE: f64 = 0.0001;
const SWITCH_BUDGET_BLOCKS: usize = 8 * RATE / BLOCK;
const AUTO_WINDOWS: usize = 16;
const AUTO_EXTRA_WINDOWS: usize = 4;
const AUTO_FINAL_WINDOW_MULTIPLIER: usize = 2;
const MIN_SWITCH_INTERVAL: Duration = Duration::from_millis(250);
const AUTO_POLL: Duration = Duration::from_millis(60);
const AUTO_DOWN_CAP_BPS: u64 = 64_000;
const CLICK_PERIOD_FRAMES: usize = 24_000;
const CLICK_BURST_FRAMES: usize = 240;
const CLICK_PEAK_FRAME: usize = 12;

#[derive(Clone, Copy, Debug)]
enum Scenario {
    Start,
    Seek,
    Switch,
    Auto,
    Tempo,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum AutoConsumption {
    Proven,
    Pending,
    Failed,
}

#[derive(Clone, Copy, Debug)]
struct SharedOnset {
    session_frame: i64,
    content_frame: usize,
}

#[derive(Clone, Copy, Debug)]
struct DeckOnsetSnapshot {
    applied_start: Option<i64>,
    playing_since: Option<i64>,
    ready: bool,
    mark_session: Option<i64>,
    content_frame: Option<u64>,
}

#[derive(Default)]
struct Take {
    failures: Vec<String>,
    pcm: [Vec<f32>; 2],
}

impl Take {
    fn measure(&mut self, label: &str, start: usize, end: usize) {
        if start >= end || end * 2 > self.pcm[0].len() || end * 2 > self.pcm[1].len() {
            self.failures.push(format!(
                "{label}: capture window {start}..{end} is incomplete; suspected owner=kithara-decode"
            ));
            return;
        }
        self.record_offset(
            label,
            offset(
                &self.pcm[0][start * 2..end * 2],
                &self.pcm[1][start * 2..end * 2],
            ),
        );
    }

    fn measure_against_truth(
        &mut self,
        label: &str,
        truth_start: usize,
        start: usize,
        end: usize,
        truth: &[f32],
    ) {
        let Some(truth_end) = truth_start.checked_add(end) else {
            self.failures.push(format!(
                "{label}: truth window {truth_start}+{end} overflows; suspected owner=kithara-decode"
            ));
            return;
        };
        if start >= end || truth_end * 2 > truth.len() {
            self.failures.push(format!(
                "{label}: truth window {truth_start}..{truth_end} is incomplete; suspected owner=kithara-decode"
            ));
            return;
        }
        let truth_window = &truth[truth_start * 2..truth_end * 2];
        for deck in 0..self.pcm.len() {
            if end * 2 > self.pcm[deck].len() {
                self.failures.push(format!(
                    "{label}: deck {deck} window {start}..{end} is incomplete; suspected owner=kithara-decode"
                ));
                continue;
            }
            let measured = offset(&self.pcm[deck][start * 2..end * 2], truth_window);
            self.record_offset(&format!("{label} deck {deck}"), measured);
        }
    }

    fn record_offset(&mut self, label: &str, measured: Result<Offset, String>) {
        match measured {
            Ok(measured_offset) => {
                kithara_test_utils::tracing::info!(
                    window = label,
                    offset_frames = measured_offset.frames,
                    correlation = measured_offset.correlation,
                    "two-deck variant alignment"
                );
                if measured_offset.frames.unsigned_abs() > ALIGNMENT_FRAMES {
                    self.failures.push(format!(
                        "{label}: offset={} frames, correlation={:.6}; suspected owner=kithara-decode",
                        measured_offset.frames, measured_offset.correlation,
                    ));
                }
            }
            Err(error) => self
                .failures
                .push(format!("{label}: {error}; suspected owner=kithara-decode")),
        }
    }

    async fn capture(&mut self, rig: &mut ProductHarness, probes: &mut [DeckProbe], frames: usize) {
        assert_eq!(
            probes.len(),
            3,
            "shared-send probe followed by the two deck probes"
        );
        let spec = AudioSpec::new(
            ChannelLayout::STEREO,
            NonZeroU32::new(CASE.sample_rate).expect("48 kHz is a nonzero output rate"),
        );
        let mut left = frames;
        while left > 0 {
            let count = left.min(BLOCK);
            let _ = rig.render(CASE, count).await;
            let _ = probes[0].drain();
            for (deck, pcm) in self.pcm.iter_mut().enumerate() {
                let batch = probes[deck + 1].drain();
                assert_eq!(
                    batch.len(),
                    count * 2,
                    "deck {deck}: capture keeps every Host frame"
                );
                pcm.extend(batch);
            }
            for probe in &*probes {
                assert_eq!(probe.drops(), 0, "capture has no dropped frames");
            }
            let mut positions = Vec::new();
            for deck in &rig.decks {
                let snapshot = deck.read_snapshot().await;
                assert_eq!(snapshot.len(), 1, "one selected track per deck");
                let (track, _) = &snapshot[0];
                positions.push(
                    spec.frame_at(track.track.position)
                        .expect("reported content position maps to a frame"),
                );
            }
            if positions[0] != positions[1] && self.failures.len() < POSITION_FAILURE_CAP {
                self.failures.push(format!(
                    "block ending at capture frame {}: reported content frames={positions:?}; suspected owner=kithara-link/kithara-play",
                    self.pcm[0].len() / 2,
                ));
            }
            left -= count;
        }
    }

    fn consumed_variants(
        rig: &ProductHarness,
        geometry: &BTreeMap<i64, Interval>,
    ) -> Vec<(usize, usize)> {
        let mut variants = Vec::new();
        {
            let mut recorder = rig.decoded[1].lock();
            let decoded = recorder.view();
            for (frame, interval) in geometry {
                let variant = decoded
                    .variant_at(interval.identity, interval.source.start())
                    .expect("consumed source identity resolves to decoded PCM")
                    .expect("decoded HLS variant");
                if variants
                    .last()
                    .is_none_or(|(_, previous)| *previous != variant)
                {
                    variants.push((
                        usize::try_from(*frame).expect("capture-relative frame is nonnegative"),
                        variant,
                    ));
                }
            }
            drop(recorder);
        }
        variants
    }

    async fn window(
        &mut self,
        rig: &mut ProductHarness,
        probes: &mut [DeckProbe],
        label: &str,
        frames: usize,
    ) {
        let start = self.pcm[0].len() / 2;
        self.capture(rig, probes, frames).await;
        self.measure(label, start, self.pcm[0].len() / 2);
    }
}

async fn open_capture(rig: &ProductHarness) {
    let controls: Vec<_> = rig
        .decks
        .iter()
        .map(|deck| deck.control().clone())
        .collect();
    rig.host
        .run(move || {
            for control in controls {
                control
                    .fx(
                        When::Next,
                        vec![DeckFxChange::Route {
                            unit: 0,
                            value: RouteKnob::MAX,
                        }],
                    )
                    .expect("open the installed capture effect");
            }
        })
        .await;
}

async fn sample_deck_onset(
    rig: &ProductHarness,
    deck_index: usize,
    prior_starts: usize,
) -> DeckOnsetSnapshot {
    let deck = &rig.decks[deck_index];
    let item = deck.current().expect("loaded alignment item").id;
    let pair = deck.read_snapshot().await;
    let Some((track, slot)) = pair
        .iter()
        .find(|(snapshot, _)| snapshot.track.item == item)
    else {
        return DeckOnsetSnapshot {
            applied_start: None,
            playing_since: None,
            ready: false,
            mark_session: None,
            content_frame: None,
        };
    };
    let playing_since = match track.track.status {
        TrackStatus::Playing { since } => Some(i64::from(since)),
        _ => None,
    };
    let slot_id = track.track.slot;
    let applied_start = deck.observe(|observation| {
        let &(_, seq) = observation
            .starts
            .get(prior_starts..)
            .unwrap_or(&[])
            .iter()
            .rev()
            .find(|(owner, _)| *owner == item)?;
        native_start_at(observation, item, seq, slot_id?)
    });
    let mark_session = slot.mark.map(|mark| i64::from(mark.session));
    let content_frame = slot.mark.zip(slot.source).and_then(|(mark, info)| {
        let origin = info.media_origin?;
        let elapsed = mark.position.checked_sub(origin)?;
        info.spec.frame_at(elapsed).ok()
    });
    let ready = !track.track.pending_lane
        && playing_since.is_some()
        && applied_start.is_some()
        && slot.state == SlotState::Playing
        && slot.gain == 1.0
        && slot
            .mark
            .zip(slot.source)
            .is_some_and(|(mark, info)| mark.lane.segment == info.segment);
    DeckOnsetSnapshot {
        applied_start,
        playing_since,
        ready,
        mark_session,
        content_frame,
    }
}

async fn await_common_onset(rig: &mut ProductHarness, probes: &mut [DeckProbe]) -> SharedOnset {
    let sample_rate = NonZeroU32::new(CASE.sample_rate).expect("48 kHz is a nonzero output rate");
    let declick = i64::try_from(ProductHarness::declick_frames(sample_rate))
        .expect("configured declick fits i64")
        .max(1);
    let pre_play_frame = i64::try_from(rig.output_frames).expect("observed session frame fits i64");
    let mut prior_starts = [0usize; 2];
    for (index, deck) in rig.decks.iter().enumerate() {
        prior_starts[index] = deck.observe(|observation| observation.starts.len());
    }
    rig.play_all().await;
    let deadline = Instant::now() + LOAD_TIMEOUT;
    loop {
        rig.tick_all(CASE).await;
        let first = sample_deck_onset(rig, 0, prior_starts[0]).await;
        let second = sample_deck_onset(rig, 1, prior_starts[1]).await;
        if let (Some(start_a), Some(start_b)) = (first.applied_start, second.applied_start) {
            assert_eq!(
                first.playing_since, first.applied_start,
                "deck 0 Playing since must match its applied Start frame"
            );
            assert_eq!(
                second.playing_since, second.applied_start,
                "deck 1 Playing since must match its applied Start frame"
            );
            assert_eq!(
                start_a, start_b,
                "both decks must start together at the shared onset"
            );
            assert!(
                start_a >= pre_play_frame,
                "shared start onset {start_a} must not precede play_all frame {pre_play_frame}"
            );
            if first.ready
                && second.ready
                && let (Some(mark_a), Some(mark_b), Some(content_a), Some(content_b)) = (
                    first.mark_session,
                    second.mark_session,
                    first.content_frame,
                    second.content_frame,
                )
                && mark_a >= start_a + declick
                && mark_b >= start_b + declick
            {
                let onset =
                    i64::try_from(rig.output_frames).expect("observed session frame fits i64");
                assert!(
                    onset >= start_a + declick && onset > start_a,
                    "shared onset frame {onset} must lie strictly after start {start_a} and declick {declick}"
                );
                assert_eq!(
                    content_a, content_b,
                    "both decks must share one consumed content frame at onset"
                );
                for probe in &mut *probes {
                    let _ = probe.drain();
                }
                return SharedOnset {
                    session_frame: onset,
                    content_frame: usize::try_from(content_a)
                        .expect("nonnegative consumed content frame"),
                };
            }
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for synchronized two-deck consumed onset after play_all"
        );
        let _ = rig.render(CASE, BLOCK).await;
        for probe in &mut *probes {
            let _ = probe.drain();
        }
    }
}

async fn seek_together(rig: &ProductHarness) {
    let controls: Vec<_> = rig
        .decks
        .iter()
        .map(|deck| deck.control().clone())
        .collect();
    rig.host
        .run(move || {
            for control in controls {
                control
                    .seek(SEEK_SECS)
                    .expect("seek both decks to the same content time");
            }
        })
        .await;
}

async fn assert_consumed(rig: &ProductHarness, a: usize, b: usize) {
    for (deck, expected) in rig.decks.iter().zip([a, b]) {
        let snapshot = deck.read_snapshot().await;
        let source = snapshot[0].1.source.expect("consumed source");
        assert_eq!(
            source.variant_index,
            Some(expected),
            "quality command reaches sounding PCM"
        );
    }
}

async fn wait_switch_interval(last_eval: Instant) {
    let elapsed = Instant::now().saturating_duration_since(last_eval);
    if elapsed < MIN_SWITCH_INTERVAL {
        sleep(AUTO_POLL).await;
        let remaining =
            MIN_SWITCH_INTERVAL.saturating_sub(Instant::now().saturating_duration_since(last_eval));
        if !remaining.is_zero() {
            sleep(remaining).await;
        }
    }
}

fn is_highest_variant(handle: &AbrHandle) -> bool {
    let Some(current) = handle.current_variant_index() else {
        return false;
    };
    let variants = handle.variants();
    let current_bw = variants
        .iter()
        .find(|variant| variant.variant_index.get() == current)
        .and_then(|variant| variant.bandwidth_bps);
    let Some(current_bw) = current_bw else {
        return false;
    };
    variants
        .iter()
        .all(|variant| variant.bandwidth_bps.unwrap_or(0) <= current_bw)
}

fn expected_backend(backend: DecoderBackend) -> EventDecoderBackend {
    match backend {
        #[cfg(not(target_os = "android"))]
        DecoderBackend::Symphonia => EventDecoderBackend::Symphonia,
        #[cfg(any(target_os = "macos", target_os = "ios"))]
        DecoderBackend::Apple => EventDecoderBackend::Apple,
        #[cfg(target_os = "android")]
        DecoderBackend::Android => EventDecoderBackend::Android,
        backend => panic!("unlisted decoder backend {backend:?}"),
    }
}

async fn run_seek_scenario(rig: &mut ProductHarness, probes: &mut [DeckProbe], take: &mut Take) {
    seek_together(rig).await;
    take.window(rig, probes, "across seek", RATE).await;
    for (deck, handle) in rig.decks.iter().enumerate() {
        let snapshot = handle.read_snapshot().await;
        let position = snapshot[0].0.track.position.as_secs_f64();
        if !(SEEK_SECS..SEEK_WINDOW_END).contains(&position) {
            take.failures.push(format!(
                "deck {deck}: seek must reach the requested content: {position}; suspected owner=kithara-link/kithara-play"
            ));
        }
    }
    take.window(rig, probes, "after seek", RATE * 2).await;
}

fn drain_abr_events(
    events: &mut EventReceiver<AbrEvent>,
    mut on_event: impl FnMut(AbrEvent),
) -> u64 {
    let mut lagged = 0u64;
    loop {
        match events.try_recv() {
            Ok(envelope) => on_event(envelope.event),
            Err(TryRecvError::Lagged(lost)) => {
                lagged = lagged.saturating_add(lost);
            }
            Err(TryRecvError::Empty | TryRecvError::Closed) => break,
        }
    }
    lagged
}

fn record_abr_lag(take: &mut Take, label: &str, lagged: u64) {
    if lagged > 0 {
        take.failures.push(format!(
            "{label}: AbrEvent receiver lagged by {lagged} events; suspected owner=kithara-abr"
        ));
    }
}

fn is_manual_applied(event: &AbrEvent, next: usize) -> bool {
    matches!(
        event,
        AbrEvent::VariantApplied {
            to,
            reason: AbrReason::ManualOverride,
            ..
        } if to.get() == next
    )
}

async fn run_switch_scenario(
    rig: &mut ProductHarness,
    probes: &mut [DeckProbe],
    take: &mut Take,
    ladder_kind: AlignmentLadder,
    pair: [usize; 2],
) {
    let handle = rig.decks[1]
        .current_abr_handle()
        .expect("deck B HLS quality handle");
    let variant_count = two_deck_alignment_inputs(ladder_kind).len();
    for target in 0..variant_count {
        if target == pair[1] {
            continue;
        }
        for next in [target, pair[1]] {
            let label = format!("B quality to {next}");
            let start = take.pcm[0].len() / 2;
            let mut events = rig.decks[1].subscribe::<AbrEvent>();
            handle
                .set_mode(AbrMode::manual(next))
                .expect("manual variant exists");
            let mut switched = false;
            let mut applied = false;
            for _ in 0..SWITCH_BUDGET_BLOCKS {
                take.capture(rig, probes, BLOCK).await;
                let lagged = drain_abr_events(&mut events, |event| {
                    if is_manual_applied(&event, next) {
                        applied = true;
                    }
                });
                record_abr_lag(take, &label, lagged);
                let snapshot = rig.decks[1].read_snapshot().await;
                if snapshot[0]
                    .1
                    .source
                    .is_some_and(|source| source.variant_index == Some(next))
                {
                    switched = true;
                    break;
                }
            }
            if !switched {
                take.failures.push(format!(
                    "{label}: sounding PCM did not switch within {SWITCH_BUDGET_BLOCKS} blocks; suspected owner=kithara-decode"
                ));
            }
            take.window(rig, probes, &format!("after {label}"), RATE)
                .await;
            let lagged = drain_abr_events(&mut events, |event| {
                if is_manual_applied(&event, next) {
                    applied = true;
                }
            });
            record_abr_lag(take, &label, lagged);
            if handle.current_variant_index() != Some(next) {
                take.failures.push(format!(
                    "{label}: selected variant is {:?}; suspected owner=kithara-decode",
                    handle.current_variant_index()
                ));
            }
            if !applied {
                take.failures.push(format!(
                    "{label}: must apply an actual quality transition; suspected owner=kithara-decode"
                ));
            }
            assert_consumed(rig, pair[0], next).await;
            take.measure(
                &format!("before/across/after {label}"),
                start.saturating_sub(RATE),
                take.pcm[0].len() / 2,
            );
        }
    }
}

fn steer_auto_cap(
    handle: &AbrHandle,
    changes: usize,
    cap_is_low: &mut bool,
    last_eval: &mut Instant,
) {
    if changes == 0 {
        let initial_low = is_highest_variant(handle);
        *cap_is_low = initial_low;
        handle.set_max_bandwidth_bps(initial_low.then_some(AUTO_DOWN_CAP_BPS));
        handle.reevaluate();
        *last_eval = Instant::now();
        return;
    }
    if changes >= 2 {
        return;
    }
    *cap_is_low = !*cap_is_low;
    handle.set_max_bandwidth_bps((*cap_is_low).then_some(AUTO_DOWN_CAP_BPS));
    handle.reevaluate();
    *last_eval = Instant::now();
}

fn verify_auto_consumed(
    rig: &ProductHarness,
    take: &mut Take,
    capture_origin: i64,
    auto_start: usize,
    extra: &mut usize,
) -> AutoConsumption {
    let (recorded, overflowed) = usdt_trace::recorded();
    if overflowed {
        take.failures.push(
            "Auto requires complete native observations; suspected owner=kithara-decode".to_owned(),
        );
        return AutoConsumption::Failed;
    }
    let Ok(end) = i64::try_from(rig.output_frames) else {
        take.failures.push(
            "Auto output frame overflows session axis; suspected owner=kithara-decode".to_owned(),
        );
        return AutoConsumption::Failed;
    };
    match rig.source_geometry_from_range(CASE, capture_origin, end, &recorded) {
        Err(error) => {
            take.failures.push(format!(
                "Auto consumption coordinates: {error}; suspected owner=kithara-decode"
            ));
            AutoConsumption::Failed
        }
        Ok(geometry) => {
            let automatic_variants = Take::consumed_variants(rig, &geometry[1]);
            let consumed_changes = automatic_variants
                .iter()
                .skip(1)
                .filter(|(at, _)| *at >= auto_start)
                .count();
            if consumed_changes >= 2 {
                return AutoConsumption::Proven;
            }
            *extra += 1;
            if *extra > AUTO_EXTRA_WINDOWS {
                take.failures.push(format!(
                    "at least two transitions must reach sounding PCM inside Auto from frame {auto_start}: {automatic_variants:?}; suspected owner=kithara-decode"
                ));
                return AutoConsumption::Failed;
            }
            AutoConsumption::Pending
        }
    }
}

fn note_auto_variant(take: &mut Take, event: &AbrEvent, start: usize, changes: &mut usize) {
    if let AbrEvent::VariantApplied { from, to, reason } = *event
        && from != to
        && reason != AbrReason::ManualOverride
    {
        *changes += 1;
        take.measure(
            &format!("auto {from:?}->{to:?} #{}", *changes),
            start.saturating_sub(RATE),
            take.pcm[0].len() / 2,
        );
    }
}

async fn settle_auto_consumed(
    rig: &mut ProductHarness,
    probes: &mut [DeckProbe],
    take: &mut Take,
    capture_origin: i64,
    auto_start: usize,
    extra: &mut usize,
) -> AutoConsumption {
    for _ in 0..AUTO_EXTRA_WINDOWS {
        take.window(rig, probes, "automatic quality settle", RATE)
            .await;
        match verify_auto_consumed(rig, take, capture_origin, auto_start, extra) {
            AutoConsumption::Proven => return AutoConsumption::Proven,
            AutoConsumption::Failed => return AutoConsumption::Failed,
            AutoConsumption::Pending => {}
        }
    }
    AutoConsumption::Pending
}

async fn run_auto_scenario(
    rig: &mut ProductHarness,
    probes: &mut [DeckProbe],
    take: &mut Take,
    pair: [usize; 2],
    capture_origin: i64,
) {
    let handle = rig.decks[1]
        .current_abr_handle()
        .expect("deck B HLS quality handle");
    let mut events = rig.decks[1].subscribe::<AbrEvent>();
    let auto_start = take.pcm[0].len() / 2;
    handle
        .set_mode(auto(pair[1]))
        .expect("automatic quality on B");
    let mut changes = 0usize;
    let mut cap_is_low = false;
    let mut last_eval = Instant::now();
    let mut extra = 0usize;
    let mut auto_proven = false;
    let mut auto_failed = false;
    for _ in 0..AUTO_WINDOWS {
        if changes > 0 && changes < 2 {
            wait_switch_interval(last_eval).await;
        }
        steer_auto_cap(&handle, changes, &mut cap_is_low, &mut last_eval);
        let start = take.pcm[0].len() / 2;
        take.window(rig, probes, "automatic quality window", RATE)
            .await;
        let lagged = drain_abr_events(&mut events, |event| {
            note_auto_variant(take, &event, start, &mut changes);
        });
        record_abr_lag(take, "automatic quality window", lagged);
        if changes >= 2 && !auto_proven && !auto_failed {
            match verify_auto_consumed(rig, take, capture_origin, auto_start, &mut extra) {
                AutoConsumption::Proven => {
                    auto_proven = true;
                    break;
                }
                AutoConsumption::Failed => {
                    auto_failed = true;
                    break;
                }
                AutoConsumption::Pending => {}
            }
        }
    }
    if changes < 2 {
        take.failures.push(format!(
            "throttled Auto applied {changes} transitions; expected >= 2"
        ));
    } else if !auto_proven && !auto_failed {
        match settle_auto_consumed(rig, probes, take, capture_origin, auto_start, &mut extra).await
        {
            AutoConsumption::Proven | AutoConsumption::Failed => {}
            AutoConsumption::Pending => {
                take.failures.push(format!(
                    "throttled Auto did not prove two consumed transitions inside Auto from frame {auto_start} before leaving Auto"
                ));
            }
        }
    }
    handle.set_max_bandwidth_bps(None);
    let selected = handle
        .current_variant_index()
        .expect("automatic selected variant");
    handle
        .set_mode(AbrMode::manual(selected))
        .expect("retain the final automatic quality");
    take.window(
        rig,
        probes,
        "after final automatic change",
        RATE * AUTO_FINAL_WINDOW_MULTIPLIER,
    )
    .await;
    assert_consumed(rig, pair[0], selected).await;
}

async fn run_tempo_scenario(rig: &mut ProductHarness, probes: &mut [DeckProbe], take: &mut Take) {
    rig.set_tempo(CASE, 120.0 * TEMPO_RATIO, true).await;
    take.window(rig, probes, "across +8 percent tempo", RATE)
        .await;
    take.window(rig, probes, "at +8 percent tempo", RATE * 3)
        .await;
    for (deck, handle) in rig.decks.iter().enumerate() {
        let snapshot = handle.read_snapshot().await;
        let speed = f64::from(snapshot[0].0.track.speed);
        if (speed - TEMPO_RATIO).abs() >= TEMPO_TOLERANCE {
            take.failures.push(format!(
                "deck {deck}: +8 percent must reach both tracks: {speed}; suspected owner=kithara-link/kithara-play"
            ));
        }
    }
}

fn measure_consumed_transitions(rig: &mut ProductHarness, take: &mut Take, capture_origin: i64) {
    let (events, overflowed) = usdt_trace::recorded();
    assert!(!overflowed, "capture requires complete native observations");
    let end = i64::try_from(rig.output_frames).expect("observed session frame fits i64");
    let geometry = rig
        .source_geometry_from_range(CASE, capture_origin, end, &events)
        .expect("complete native consumption coordinates for the take");
    let consumed = Take::consumed_variants(rig, &geometry[1]);
    for (index, (at, variant)) in consumed.into_iter().enumerate().skip(1) {
        let end = take.pcm[0].len() / 2;
        if at < RATE || at + RATE > end {
            take.failures.push(format!(
                "consumed change #{index} to {variant} at {at}: incomplete event window"
            ));
            continue;
        }
        take.measure(
            &format!("before consumed change #{index} to {variant}"),
            at - RATE,
            at,
        );
        take.measure(
            &format!("across consumed change #{index} to {variant}"),
            at - RATE,
            at + RATE,
        );
        take.measure(
            &format!("after consumed change #{index} to {variant}"),
            at,
            at + RATE,
        );
    }
}

async fn execute_row(
    mut rig: ProductHarness,
    backend: DecoderBackend,
    mut probes: Vec<DeckProbe>,
    ladder_kind: AlignmentLadder,
    pair: [usize; 2],
    scenario: Scenario,
) -> Vec<String> {
    rig.assert_decoder_backend(expected_backend(backend));
    open_capture(&rig).await;
    rig.request_sync(CASE).await;
    rig.settle(CASE, 2).await;
    for probe in &mut probes {
        let _ = probe.drain();
    }
    let onset = await_common_onset(&mut rig, &mut probes).await;
    let mut take = Take::default();
    take.window(&mut rig, &mut probes, "start together", RATE * 2)
        .await;
    assert_consumed(&rig, pair[0], pair[1]).await;
    if matches!(ladder_kind, AlignmentLadder::RealEncoder) && matches!(scenario, Scenario::Start) {
        let truth = ladder::truth_pcm();
        take.measure_against_truth(
            "start together vs truth PCM",
            onset.content_frame,
            0,
            take.pcm[0].len() / 2,
            &truth,
        );
    }
    match scenario {
        Scenario::Start => {}
        Scenario::Seek => run_seek_scenario(&mut rig, &mut probes, &mut take).await,
        Scenario::Switch => {
            run_switch_scenario(&mut rig, &mut probes, &mut take, ladder_kind, pair).await;
        }
        Scenario::Auto => {
            run_auto_scenario(&mut rig, &mut probes, &mut take, pair, onset.session_frame).await;
        }
        Scenario::Tempo => run_tempo_scenario(&mut rig, &mut probes, &mut take).await,
    }
    measure_consumed_transitions(&mut rig, &mut take, onset.session_frame);
    take.measure("whole capture", 0, take.pcm[0].len() / 2);
    take.failures.append(&mut rig.failures);
    let failures = take.failures;
    drop(probes);
    ProductHarness::close(rig).await;
    failures
}

async fn run_row(
    ladder_kind: AlignmentLadder,
    pair: [usize; 2],
    backend: DecoderBackend,
    scenario: Scenario,
) -> Vec<String> {
    let sources = ladder::sources(ladder_kind, matches!(scenario, Scenario::Auto)).await;
    let (sender, receiver) = mpsc::channel();
    let fx = vec![capture_slot(RATE * 4, sender)];
    let rig = ProductHarness::new_with_variant_capture(CASE, &sources, backend, pair, fx).await;
    let probes: Vec<DeckProbe> = receiver.try_iter().collect();
    execute_row(rig, backend, probes, ladder_kind, pair, scenario).await
}

fn unordered_pairs(count: usize) -> Vec<[usize; 2]> {
    let mut pairs = Vec::new();
    for left in 0..count {
        for right in (left + 1)..count {
            pairs.push([left, right]);
        }
    }
    pairs
}

#[kithara::test(
    native,
    tokio,
    multi_thread,
    serial,
    timeout(Heavy),
    flash(false),
    ignore(flash, "real-clock CPU work; runs in real-clock lane")
)]
#[case::packaged_0_1_symphonia(platform = not(android), AlignmentLadder::Packaged, [0, 1], DecoderBackend::Symphonia)]
#[case::packaged_0_1_apple(platform = apple, AlignmentLadder::Packaged, [0, 1], DecoderBackend::Apple)]
#[case::packaged_0_1_android(platform = android, AlignmentLadder::Packaged, [0, 1], DecoderBackend::Android)]
#[case::packaged_0_2_symphonia(platform = not(android), AlignmentLadder::Packaged, [0, 2], DecoderBackend::Symphonia)]
#[case::packaged_0_2_apple(platform = apple, AlignmentLadder::Packaged, [0, 2], DecoderBackend::Apple)]
#[case::packaged_0_2_android(platform = android, AlignmentLadder::Packaged, [0, 2], DecoderBackend::Android)]
#[case::packaged_1_2_symphonia(platform = not(android), AlignmentLadder::Packaged, [1, 2], DecoderBackend::Symphonia)]
#[case::packaged_1_2_apple(platform = apple, AlignmentLadder::Packaged, [1, 2], DecoderBackend::Apple)]
#[case::packaged_1_2_android(platform = android, AlignmentLadder::Packaged, [1, 2], DecoderBackend::Android)]
#[case::real_0_1_symphonia(platform = not(android), AlignmentLadder::RealEncoder, [0, 1], DecoderBackend::Symphonia)]
#[case::real_0_1_apple(platform = apple, AlignmentLadder::RealEncoder, [0, 1], DecoderBackend::Apple)]
#[case::real_0_1_android(platform = android, AlignmentLadder::RealEncoder, [0, 1], DecoderBackend::Android)]
#[case::real_0_2_symphonia(platform = not(android), AlignmentLadder::RealEncoder, [0, 2], DecoderBackend::Symphonia)]
#[case::real_0_2_apple(platform = apple, AlignmentLadder::RealEncoder, [0, 2], DecoderBackend::Apple)]
#[case::real_0_2_android(platform = android, AlignmentLadder::RealEncoder, [0, 2], DecoderBackend::Android)]
#[case::real_0_3_symphonia(platform = not(android), AlignmentLadder::RealEncoder, [0, 3], DecoderBackend::Symphonia)]
#[case::real_0_3_apple(platform = apple, AlignmentLadder::RealEncoder, [0, 3], DecoderBackend::Apple)]
#[case::real_0_3_android(platform = android, AlignmentLadder::RealEncoder, [0, 3], DecoderBackend::Android)]
#[case::real_1_2_symphonia(platform = not(android), AlignmentLadder::RealEncoder, [1, 2], DecoderBackend::Symphonia)]
#[case::real_1_2_apple(platform = apple, AlignmentLadder::RealEncoder, [1, 2], DecoderBackend::Apple)]
#[case::real_1_2_android(platform = android, AlignmentLadder::RealEncoder, [1, 2], DecoderBackend::Android)]
#[case::real_1_3_symphonia(platform = not(android), AlignmentLadder::RealEncoder, [1, 3], DecoderBackend::Symphonia)]
#[case::real_1_3_apple(platform = apple, AlignmentLadder::RealEncoder, [1, 3], DecoderBackend::Apple)]
#[case::real_1_3_android(platform = android, AlignmentLadder::RealEncoder, [1, 3], DecoderBackend::Android)]
#[case::real_2_3_symphonia(platform = not(android), AlignmentLadder::RealEncoder, [2, 3], DecoderBackend::Symphonia)]
#[case::real_2_3_apple(platform = apple, AlignmentLadder::RealEncoder, [2, 3], DecoderBackend::Apple)]
#[case::real_2_3_android(platform = android, AlignmentLadder::RealEncoder, [2, 3], DecoderBackend::Android)]
async fn two_decks_hold_one_content_timeline(
    #[case] ladder_kind: AlignmentLadder,
    #[case] pair: [usize; 2],
    #[case] backend: DecoderBackend,
) {
    let mut failures = Vec::new();
    for scenario in [
        Scenario::Start,
        Scenario::Seek,
        Scenario::Switch,
        Scenario::Auto,
        Scenario::Tempo,
    ] {
        let result = AssertUnwindSafe(run_row(ladder_kind, pair, backend, scenario))
            .catch_unwind()
            .await;
        let row = format!(
            "ladder={ladder_kind:?}, pair={pair:?}, backend={backend:?}, scenario={scenario:?}"
        );
        match result {
            Ok(errors) => {
                failures.extend(errors.into_iter().map(|error| format!("{row}: {error}")));
            }
            Err(panic) => {
                let error = panic
                    .downcast_ref::<String>()
                    .cloned()
                    .or_else(|| {
                        panic
                            .downcast_ref::<&str>()
                            .map(|error| (*error).to_owned())
                    })
                    .unwrap_or_else(|| "non-string panic".to_owned());
                failures.push(format!(
                    "{row}: {error}; inspect fixture/capture evidence before assigning a production owner"
                ));
            }
        }
    }
    assert!(
        failures.is_empty(),
        "two-deck alignment rows failed:\n{}",
        failures.join("\n")
    );
}

#[kithara::test(native)]
fn stored_truth_pcm_matches_the_click_track_and_both_ladders_load() {
    let truth = ladder::truth_pcm();
    assert_eq!(truth.len(), TWO_DECK_ALIGNMENT_FRAMES * 2);
    assert!(
        truth.iter().any(|sample| *sample != 0.0),
        "truth PCM is silent"
    );
    let frames = truth.len() / 2;
    assert!(frames > CLICK_PERIOD_FRAMES + CLICK_BURST_FRAMES);
    assert_eq!(truth[0], 0.0, "click burst starts on a sine zero crossing");
    assert_ne!(
        truth[CLICK_PEAK_FRAME * 2],
        0.0,
        "click burst carries energy after the zero crossing"
    );
    assert_eq!(truth[CLICK_BURST_FRAMES * 2], 0.0, "click burst ends");
    assert_eq!(
        truth[CLICK_PERIOD_FRAMES * 2],
        0.0,
        "next click burst starts on the authored period"
    );
    assert_ne!(
        truth[(CLICK_PERIOD_FRAMES + CLICK_PEAK_FRAME) * 2],
        0.0,
        "next click burst carries energy on the authored period"
    );
    for frame in [CLICK_PEAK_FRAME, CLICK_PERIOD_FRAMES + CLICK_PEAK_FRAME] {
        assert_eq!(
            truth[frame * 2],
            truth[frame * 2 + 1],
            "click track is dual-mono"
        );
    }
    for ladder_kind in [AlignmentLadder::Packaged, AlignmentLadder::RealEncoder] {
        for input in two_deck_alignment_inputs(ladder_kind) {
            let package = load_variant(&input).expect("registered alignment click-track package");
            assert!(!package.init_segment.is_empty(), "init segment");
            assert!(!package.media_segments.is_empty(), "media segments");
            assert_eq!(
                package.media_segments.len(),
                package.segment_durations_secs.len()
            );
            assert!(
                package
                    .media_segments
                    .iter()
                    .all(|segment| !segment.is_empty()),
                "every media segment carries bytes"
            );
        }
    }
}

#[kithara::test(native)]
fn alignment_matrix_covers_every_unordered_pair_of_both_ladders() {
    let packaged = unordered_pairs(two_deck_alignment_inputs(AlignmentLadder::Packaged).len());
    let real = unordered_pairs(two_deck_alignment_inputs(AlignmentLadder::RealEncoder).len());
    assert_eq!(packaged, vec![[0, 1], [0, 2], [1, 2]]);
    assert_eq!(real, vec![[0, 1], [0, 2], [0, 3], [1, 2], [1, 3], [2, 3]]);
}
