//! Ordinary FFI queue qualification: consumed source geometry, audible marker
//! cadence, pitch holding, and musical overlap against an independent Warp.
//! Quiet markers use the established two-block Warp budget, not impulse peaks.

use std::{
    collections::HashMap,
    fs,
    num::{NonZeroU32, NonZeroU128},
    ops::{ControlFlow, Range},
    path::{Path, PathBuf},
    thread::ThreadId,
};

use ::kithara::{
    host::HostSettingsControl,
    platform::{CancelScope, sync::Arc, time::Duration},
    sync::SpeedCurve,
    warp::{Pitch, StretchKind, Warp, WarpCapabilities, WarpConfig, WarpControls, WarpRenderError},
};
use kithara_signal::{AudioChunk, AudioChunkInfo, AudioSpec, SourceSpan};
use kithara_test_fixtures::signal::{Wave, goertzel_magnitude, wav_from_fn};
use kithara_test_utils::{
    bufpool::{pools, sample_buffer},
    kithara,
    test::usdt::{self, ProbeEvent},
};
use num_traits::ToPrimitive;

use crate::{
    config::FfiPlayerConfig,
    item::AudioPlayerItem,
    native::session,
    player::AudioPlayer,
    types::{
        FfiBeatGridSource, FfiCrossfadeCurve, FfiCrossfadeLength, FfiCrossfadeSettings,
        FfiItemConfig, FfiSyncStatus, FfiTransition,
    },
};

const HOST_BPM: f64 = 120.0;
const OUTGOING_BPM: f64 = 150.0;
const INCOMING_BPM: f64 = 100.0;
const OUTGOING_HZ: f64 = 440.0;
const INCOMING_HZ: f64 = 880.0;
const SHIFTED_OUTGOING_HZ: f64 = 352.0;
const SHIFTED_INCOMING_HZ: f64 = 1_056.0;
const BEATS: u16 = 12;
const BEATS_PER_BAR: u16 = 4;
const BARS: u16 = 1;
const CHANNELS: usize = 2;
const BLOCK: u64 = 512;
const ANALYSIS_BLOCK: usize = 4_096;
const TONE_DOMINANCE_RATIO: f64 = 8.0;
const TONE_GATE: f64 = 0.25;
const TONE_PEAK: i16 = 3_000;
const NANOS_PER_SECOND: f64 = 1_000_000_000.0;
/// Warp's audible marker length, window, join, and interval budget.
const MARKER_FRAMES: usize = 2_205;
const MARKER_WINDOW: usize = 256;
const MARKER_JOIN: usize = MARKER_WINDOW * 2;
/// Two 512-frame blocks. Same budget as the warp suite's `RATE_TIMING_TOLERANCE_FRAMES`.
const MARKER_TOLERANCE: usize = 1_024;
const REFERENCE_BEATS: usize = 6;
const MIN_GRID_STEPS: usize = 2;

#[derive(Clone, Copy)]
enum Advance {
    Automatic,
    Next,
}

struct Prepared {
    path: PathBuf,
    grid: String,
    beat_frames: Vec<usize>,
    markers: Vec<usize>,
}

struct Capture {
    label: &'static str,
    sync: bool,
    advance: Advance,
    pcm: Vec<f32>,
    rate: u32,
    handover: Option<u64>,
    next_at: Option<u64>,
    loud_at: Option<u64>,
    outgoing_on: Option<u64>,
    incoming_on: Option<u64>,
    key_lock: Option<bool>,
    requested: bool,
    bars: bool,
    error: Option<String>,
    snapshot: String,
    outgoing_grid: String,
    incoming_grid: String,
    outgoing_track: u64,
    incoming_track: u64,
    spans: Vec<Consumption>,
    span_error: Option<String>,
}

#[derive(Clone, Copy)]
struct Consumption {
    track: u64,
    output_start: u64,
    output_end: u64,
    span: SourceSpan,
}

struct Verdict {
    failures: Vec<String>,
    detail: String,
}

struct ToneRegions {
    outgoing: Range<usize>,
    overlap: Range<usize>,
    incoming: Range<usize>,
    overlap_blocks: usize,
}

struct Pending {
    track: u64,
    output_start: u64,
    output_end: u64,
    words: [u64; 24],
    seen: u8,
}

fn wire_seconds(offset: u16, step: f64) -> f64 {
    let nanos = (f64::from(offset) * step * NANOS_PER_SECOND).round();
    if nanos == 0.0 {
        0.0
    } else {
        nanos / NANOS_PER_SECOND
    }
}

fn whole_frames(seconds: f64, rate: u32) -> usize {
    let frames = (seconds * f64::from(rate)).round();
    assert!(
        frames.is_finite() && frames >= 0.0 && frames < f64::from(u32::MAX),
        "beat frame {frames}"
    );
    format!("{frames:.0}").parse().expect("rounded beat frame")
}

fn beat_frame(offset: u16, step: f64, rate: u32) -> usize {
    whole_frames(wire_seconds(offset, step), rate)
}

fn beat_frames(bpm: f64, rate: u32) -> Vec<usize> {
    let step = 60.0 / bpm;
    (0..=BEATS)
        .map(|offset| beat_frame(offset, step, rate))
        .collect()
}

fn json_number(value: f64) -> String {
    let text = format!("{value}");
    let parsed: f64 = text.parse().expect("formatted number parses");
    assert_eq!(
        parsed.to_bits(),
        value.to_bits(),
        "{text} did not round-trip {value:?}"
    );
    text
}

fn grid_json(model: &str, bpm: f64, step: f64, count: u16, duration: f64) -> String {
    format!(
        r#"{{"v":1,"state":"final","model":"{model}","rev":1,"bpm":{bpm},"dur":{duration},"meter":[4,0],"beats":[[0,0.0,{step},{count}]]}}"#,
        bpm = json_number(bpm),
        duration = json_number(duration),
        step = json_number(step),
    )
}

fn in_marker(frame: usize, markers: &[usize]) -> bool {
    let half = MARKER_FRAMES / 2;
    markers.iter().any(|beat| {
        let start = beat.saturating_sub(half);
        frame >= start && frame < start + MARKER_FRAMES
    })
}

fn authored_sample(frame: usize, markers: &[usize], hz: f64, rate: u32) -> i16 {
    if in_marker(frame, markers) {
        0
    } else {
        Wave::Sine {
            hz,
            peak: TONE_PEAK,
        }
        .sample(frame, rate)
    }
}

fn prepare(dir: &Path, model: &str, bpm: f64, hz: f64, rate: u32) -> Prepared {
    let step = 60.0 / bpm;
    let beat_frames = beat_frames(bpm, rate);
    let markers = beat_frames[1..beat_frames.len() - 1].to_vec();
    let end = *beat_frames
        .last()
        .expect("a prepared track has a final beat");
    let duration = wire_seconds(BEATS, step);
    let grid = grid_json(model, bpm, step, BEATS + 1, duration);
    let bytes = wav_from_fn(
        rate,
        u16::try_from(CHANNELS).expect("stereo"),
        end + 1,
        |frame| authored_sample(frame, &markers, hz, rate),
    );
    let path = dir.join(format!("{model}.wav"));
    fs::write(&path, bytes).expect("write prepared wav");
    Prepared {
        path,
        grid,
        beat_frames,
        markers,
    }
}

fn item(prepared: &Prepared) -> Arc<AudioPlayerItem> {
    let url = prepared
        .path
        .to_str()
        .expect("prepared path is utf-8")
        .to_owned();
    AudioPlayerItem::new(FfiItemConfig {
        url,
        beat_grid: Some(FfiBeatGridSource::Json {
            value: prepared.grid.clone(),
        }),
        ..FfiItemConfig::for_test("https://example.test/unused")
    })
}

fn host_beat_frames(rate: u32) -> usize {
    whole_frames(60.0 / HOST_BPM, rate)
}

fn host_bar_frames(rate: u32) -> u64 {
    u64::try_from(host_beat_frames(rate))
        .expect("beat")
        .saturating_mul(u64::from(BEATS_PER_BAR))
}

fn source_period(bpm: f64, rate: u32) -> usize {
    beat_frame(1, 60.0 / bpm, rate)
}

/// Host beats per second times the source seconds per beat, as the f32 speed
/// the sync owner publishes.
fn held_speed(source_bpm: f64) -> f32 {
    let beats_per_second = HOST_BPM / 60.0;
    let slope = 60.0 / source_bpm;
    (beats_per_second * slope)
        .to_f32()
        .expect("held speed is finite")
}

fn scaled_interval(source_period: usize, speed: f32) -> usize {
    let frames = f64::from(u32::try_from(source_period).expect("period")) / f64::from(speed);
    whole_frames(frames, 1)
}

fn left_channel(pcm: &[f32]) -> Vec<f32> {
    pcm.as_chunks::<CHANNELS>()
        .0
        .iter()
        .map(|frame| frame[0])
        .collect()
}

fn block_energy(samples: &[f32], rate: u32, hz: f64) -> Vec<f64> {
    samples
        .chunks(ANALYSIS_BLOCK)
        .map(|block| goertzel_magnitude(block, hz, rate))
        .collect()
}

fn tone_regions(samples: &[f32], rate: u32) -> ToneRegions {
    let low = block_energy(samples, rate, OUTGOING_HZ);
    let high = block_energy(samples, rate, INCOMING_HZ);
    let max_low = low.iter().copied().fold(0.0, f64::max);
    let max_high = high.iter().copied().fold(0.0, f64::max);
    let both: Vec<_> = low
        .iter()
        .zip(&high)
        .enumerate()
        .filter_map(|(index, (low, high))| {
            (max_low > 0.0
                && max_high > 0.0
                && *low > max_low * TONE_GATE
                && *high > max_high * TONE_GATE)
                .then_some(index)
        })
        .collect();
    let overlap = match (both.first(), both.last()) {
        (Some(&first), Some(&last)) => {
            first * ANALYSIS_BLOCK..((last + 1) * ANALYSIS_BLOCK).min(samples.len())
        }
        _ => 0..0,
    };
    ToneRegions {
        outgoing: 0..overlap.start,
        overlap: overlap.clone(),
        incoming: overlap.end..samples.len(),
        overlap_blocks: both.len(),
    }
}

fn tone_dominates(samples: &[f32], tone: f64, competing: f64, rate: u32) -> bool {
    let primary = goertzel_magnitude(samples, tone, rate);
    let other = goertzel_magnitude(samples, competing, rate);
    primary > other * TONE_DOMINANCE_RATIO
}

fn quiet_centers(samples: &[f32]) -> Result<Vec<usize>, String> {
    quiet_centers_with_join(samples, MARKER_JOIN)
}

fn quiet_centers_with_join(samples: &[f32], join: usize) -> Result<Vec<usize>, String> {
    if samples.len() < MARKER_WINDOW {
        return Err("marker window does not fit".to_owned());
    }
    let windows: Vec<(usize, f32)> = samples
        .as_chunks::<MARKER_WINDOW>()
        .0
        .iter()
        .enumerate()
        .map(|(window, block)| {
            let energy = block.iter().map(|sample| sample * sample).sum::<f32>();
            let rms = (energy / f32::from(u16::try_from(MARKER_WINDOW).expect("window"))).sqrt();
            (window * MARKER_WINDOW + MARKER_WINDOW / 2, rms)
        })
        .collect();
    if windows.is_empty() {
        return Err("marker capture has no RMS windows".to_owned());
    }
    let mut rms_values: Vec<f32> = windows.iter().map(|(_, rms)| *rms).collect();
    rms_values.sort_by(f32::total_cmp);
    let background = rms_values[rms_values.len() / 2];
    let threshold = background / 4.0;
    let mut groups: Vec<Vec<(usize, f32)>> = Vec::new();
    for window in windows.iter().copied().filter(|(_, rms)| *rms < threshold) {
        let contiguous = groups
            .last()
            .and_then(|group| group.last())
            .is_some_and(|(frame, _)| frame.saturating_add(join) >= window.0);
        if contiguous {
            groups
                .last_mut()
                .expect("a contiguous marker group exists")
                .push(window);
        } else {
            groups.push(vec![window]);
        }
    }
    Ok(groups
        .into_iter()
        .map(|group| {
            let first = group.first().expect("marker group is non-empty").0;
            let last = group.last().expect("marker group is non-empty").0;
            first + last.saturating_sub(first) / 2
        })
        .collect())
}

fn interval_failure(label: &str, centers: &[usize], expected: usize) -> Option<String> {
    let deltas: Vec<_> = centers.windows(2).map(|pair| pair[1] - pair[0]).collect();
    let misses: Vec<_> = deltas
        .iter()
        .copied()
        .filter(|delta| delta.abs_diff(expected) > MARKER_TOLERANCE)
        .collect();
    if misses.is_empty() {
        return None;
    }
    Some(format!(
        "{label}: marker interval misses {expected} by more than {MARKER_TOLERANCE} frames: deltas {deltas:?}"
    ))
}

fn rejected_spacing(label: &str, centers: &[usize], rejected: usize) -> Option<String> {
    let deltas: Vec<_> = centers.windows(2).map(|pair| pair[1] - pair[0]).collect();
    let hits: Vec<_> = deltas
        .iter()
        .copied()
        .filter(|delta| delta.abs_diff(rejected) <= MARKER_TOLERANCE)
        .collect();
    if hits.is_empty() {
        return None;
    }
    Some(format!(
        "{label}: marker interval matched rejected spacing {rejected} within {MARKER_TOLERANCE}: {hits:?}"
    ))
}

fn measure_intervals(
    label: &str,
    samples: &[f32],
    expected: usize,
    rejected: Option<usize>,
) -> (Vec<usize>, Vec<String>) {
    let mut failures = Vec::new();
    let centers = match quiet_centers(samples) {
        Ok(centers) if centers.len() >= 2 => centers,
        Ok(centers) => {
            failures.push(format!(
                "{label}: expected at least two quiet markers, found {}",
                centers.len()
            ));
            return (centers, failures);
        }
        Err(error) => {
            failures.push(format!("{label}: {error}"));
            return (Vec::new(), failures);
        }
    };
    if let Some(failure) = interval_failure(label, &centers, expected) {
        failures.push(failure);
    }
    if let Some(rejected) = rejected
        && let Some(failure) = rejected_spacing(label, &centers, rejected)
    {
        failures.push(failure);
    }
    (centers, failures)
}

fn center_failure(detected: &[usize], expected: &[usize]) -> Option<String> {
    if detected.len() != expected.len() {
        return Some(format!(
            "detected {} quiet markers, expected {}",
            detected.len(),
            expected.len()
        ));
    }
    let misses: Vec<_> = detected
        .iter()
        .zip(expected)
        .filter(|(detected, expected)| detected.abs_diff(**expected) > MARKER_TOLERANCE)
        .map(|(detected, expected)| format!("{detected} vs {expected}"))
        .collect();
    if misses.is_empty() {
        None
    } else {
        Some(format!(
            "quiet markers miss the expected centers by more than {MARKER_TOLERANCE}: {misses:?}"
        ))
    }
}

fn marker_failures(
    samples: &[f32],
    expected_interval: usize,
    expected_centers: Option<&[usize]>,
) -> Vec<String> {
    let (centers, mut failures) =
        measure_intervals("marker oracle", samples, expected_interval, None);
    if let Some(expected) = expected_centers
        && let Some(failure) = center_failure(&centers, expected)
    {
        failures.push(failure);
    }
    failures
}

fn source_at(spans: &[Consumption], track: u64, frame: u64) -> Option<(u128, NonZeroU128)> {
    spans
        .iter()
        .rev()
        .find(|span| span.track == track && span.output_start <= frame && frame < span.output_end)
        .and_then(|span| span.span.source_ratio_at(frame - span.output_start))
}

fn ratio_sub(end: (u128, NonZeroU128), start: (u128, NonZeroU128)) -> Option<(u128, NonZeroU128)> {
    let left = end.0.checked_mul(start.1.get())?;
    let right = start.0.checked_mul(end.1.get())?;
    let numerator = left.checked_sub(right)?;
    let denominator = NonZeroU128::new(start.1.get().checked_mul(end.1.get())?)?;
    Some((numerator, denominator))
}

fn within_half_frame(actual: (u128, NonZeroU128), frames: u128) -> bool {
    let denominator = actual.1.get();
    let Some(scaled) = frames.checked_mul(denominator) else {
        return false;
    };
    actual.0.abs_diff(scaled).saturating_mul(2) <= denominator
}

fn frame_gap(actual: (u128, NonZeroU128), frames: u128) -> String {
    let denominator = actual.1.get();
    let Some(scaled) = frames.checked_mul(denominator) else {
        return "overflow".to_owned();
    };
    format!("{}/{}", actual.0.abs_diff(scaled), denominator)
}

fn near_prepared_beat(position: (u128, NonZeroU128), beat: u128) -> bool {
    let Some((distance, denominator)) = lattice_offset(position, beat) else {
        return false;
    };
    distance.saturating_mul(2) <= denominator
}

fn lattice_offset(position: (u128, NonZeroU128), beat: u128) -> Option<(u128, u128)> {
    let denominator = position.1.get();
    let modulus = beat.checked_mul(denominator)?;
    if modulus == 0 {
        return None;
    }
    let remainder = position.0 % modulus;
    Some((remainder.min(modulus - remainder), denominator))
}

fn lattice_frames(range: Range<u64>, period: u64) -> Vec<u64> {
    if period == 0 || range.start >= range.end {
        return Vec::new();
    }
    let mut frame = range.start.div_ceil(period).saturating_mul(period);
    let mut frames = Vec::new();
    while frame.saturating_add(period) < range.end && frames.len() < 64 {
        frames.push(frame);
        let Some(next) = frame.checked_add(period) else {
            break;
        };
        frame = next;
    }
    frames
}

fn stepped_frames(range: Range<u64>, period: u64) -> Vec<u64> {
    if period == 0 {
        return Vec::new();
    }
    let mut frame = range.start;
    let mut frames = Vec::new();
    while frame.saturating_add(period) < range.end && frames.len() < 64 {
        frames.push(frame);
        frame += period;
    }
    frames
}

fn require_coverage(spans: &[Consumption], track: u64, range: Range<u64>) -> Result<(), String> {
    if range.start >= range.end {
        return Err("native phase interval is empty".to_owned());
    }
    let mut records: Vec<_> = spans
        .iter()
        .filter(|span| {
            span.track == track && span.output_start < range.end && span.output_end > range.start
        })
        .collect();
    records.sort_by_key(|span| span.output_start);
    let mut cursor = range.start;
    for span in records {
        let start = span.output_start.max(range.start);
        if start != cursor {
            return Err(format!(
                "track {track}: missing or ambiguous consumed coverage at {cursor}, next {start}"
            ));
        }
        cursor = span.output_end.min(range.end);
    }
    if cursor != range.end {
        return Err(format!(
            "track {track}: consumed coverage ends at {cursor}, expected {}",
            range.end
        ));
    }
    Ok(())
}

fn require_synced(
    label: &str,
    spans: &[Consumption],
    track: u64,
    range: Range<u64>,
    host_period: u64,
    source_period: u64,
) -> Result<usize, String> {
    require_coverage(spans, track, range.clone())?;
    let mut hits = 0usize;
    for frame in lattice_frames(range.clone(), host_period) {
        let position = source_at(spans, track, frame)
            .ok_or_else(|| format!("{label}: missing source at {frame}"))?;
        let next = source_at(spans, track, frame + host_period)
            .ok_or_else(|| format!("{label}: missing next source at {frame}"))?;
        let advance = ratio_sub(next, position)
            .ok_or_else(|| format!("{label}: source advance at output {frame} overflowed"))?;
        if !near_prepared_beat(position, u128::from(source_period)) {
            let offset = lattice_offset(position, u128::from(source_period)).map_or_else(
                || "unrepresentable".to_owned(),
                |(distance, denominator)| format!("{distance}/{denominator}"),
            );
            return Err(format!(
                "{label}: source at host frame {frame} is {offset} frames from a prepared beat"
            ));
        }
        if !within_half_frame(advance, u128::from(source_period)) {
            return Err(format!(
                "{label}: source advance over {host_period} output frames at {frame} is {} from one prepared beat of {source_period}",
                frame_gap(advance, u128::from(source_period))
            ));
        }
        hits += 1;
    }
    if hits < MIN_GRID_STEPS {
        return Err(format!(
            "{label}: consumed SourceSpan covered {hits} host-grid steps in {range:?}, need {MIN_GRID_STEPS} ({})",
            span_summary(spans, track)
        ));
    }
    Ok(hits)
}

fn require_unity(
    label: &str,
    spans: &[Consumption],
    track: u64,
    range: Range<u64>,
    source_period: u64,
) -> Result<usize, String> {
    require_coverage(spans, track, range.clone())?;
    let mut hits = 0usize;
    for frame in stepped_frames(range.clone(), source_period) {
        let position = source_at(spans, track, frame)
            .ok_or_else(|| format!("{label}: missing source at {frame}"))?;
        let next = source_at(spans, track, frame + source_period)
            .ok_or_else(|| format!("{label}: missing next source at {frame}"))?;
        let advance = ratio_sub(next, position)
            .ok_or_else(|| format!("{label}: unity advance at output {frame} overflowed"))?;
        if !within_half_frame(advance, u128::from(source_period)) {
            return Err(format!(
                "{label}: unity advance over {source_period} output frames at {frame} is {} from the source step",
                frame_gap(advance, u128::from(source_period))
            ));
        }
        hits += 1;
    }
    if hits < MIN_GRID_STEPS {
        return Err(format!(
            "{label}: consumed SourceSpan covered {hits} unity steps in {range:?}, need {MIN_GRID_STEPS} ({})",
            span_summary(spans, track)
        ));
    }
    Ok(hits)
}

fn reject_synced(
    label: &str,
    spans: &[Consumption],
    track: u64,
    range: Range<u64>,
    host_period: u64,
    source_period: u64,
) -> Result<(), String> {
    let mut evaluated = 0usize;
    for frame in lattice_frames(range, host_period) {
        let Some(position) = source_at(spans, track, frame) else {
            continue;
        };
        let Some(next) = source_at(spans, track, frame + host_period) else {
            continue;
        };
        let Some(advance) = ratio_sub(next, position) else {
            continue;
        };
        evaluated += 1;
        if within_half_frame(advance, u128::from(source_period)) {
            return Err(format!(
                "{label}: sync-off source advance at {frame} matched one prepared beat per host beat"
            ));
        }
    }
    if evaluated == 0 {
        return Err(format!(
            "{label}: sync-off never observed a host-lattice source step ({})",
            span_summary(spans, track)
        ));
    }
    Ok(())
}

fn span_summary(spans: &[Consumption], track: u64) -> String {
    let matched: Vec<_> = spans.iter().filter(|span| span.track == track).collect();
    match (matched.first(), matched.last()) {
        (Some(first), Some(last)) => format!(
            "{} spans {}..{}",
            matched.len(),
            first.output_start,
            last.output_end
        ),
        _ => "no spans".to_owned(),
    }
}

fn locked_start(on: Option<u64>, loud: Option<u64>) -> u64 {
    match (on, loud) {
        (Some(on), Some(loud)) => on.max(loud),
        (Some(on), None) => on,
        (None, Some(loud)) => loud,
        (None, None) => 0,
    }
}

fn slice_from<'a>(samples: &'a [f32], region: &Range<usize>, start: u64) -> &'a [f32] {
    let start = usize::try_from(start).unwrap_or(region.end);
    let from = region.start.max(start);
    let to = region.end.min(samples.len());
    if from >= to || from > samples.len() {
        &[]
    } else {
        &samples[from.min(samples.len())..to]
    }
}

fn finish_consumption(pending: &Pending, rate: u32) -> Result<Consumption, String> {
    if pending.seen != 0b0011_1111 {
        return Err(format!(
            "consumed geometry for track {} at {} is incomplete",
            pending.track, pending.output_start
        ));
    }
    let span = SourceSpan::try_from(pending.words).map_err(|()| {
        format!(
            "consumed geometry at {} is not a SourceSpan",
            pending.output_start
        )
    })?;
    let count = pending
        .output_end
        .checked_sub(pending.output_start)
        .ok_or_else(|| format!("consumed range at {} reverses", pending.output_start))?;
    if span.output_frames() != count {
        return Err(format!(
            "consumed SourceSpan covers {} frames at output {}, the render consumed {count}",
            span.output_frames(),
            pending.output_start
        ));
    }
    if span.sample_rate().get() != rate {
        return Err(format!(
            "consumed SourceSpan rate {} is not the host rate {rate}",
            span.sample_rate().get()
        ));
    }
    Ok(Consumption {
        track: pending.track,
        output_start: pending.output_start,
        output_end: pending.output_end,
        span,
    })
}

fn field(event: &ProbeEvent, name: &str) -> Result<u64, String> {
    event
        .field(name)
        .ok_or_else(|| format!("probe {} is missing {name}", event.probe))
}

fn read_consumptions(
    events: &[ProbeEvent],
    rate: u32,
    tracks: &[u64],
) -> Result<Vec<Consumption>, String> {
    for probe in ["pcm_consumed", "pcm_consumed_geometry"] {
        if usdt::count(probe) > usdt::MAX_EVENTS {
            return Err(format!("usdt history overflowed {probe}"));
        }
    }
    let mut open: HashMap<ThreadId, Option<u64>> = HashMap::new();
    let mut pending: HashMap<ThreadId, Pending> = HashMap::new();
    let mut spans = Vec::new();
    let flush = |pending: &mut HashMap<ThreadId, Pending>,
                 thread: ThreadId,
                 spans: &mut Vec<Consumption>|
     -> Result<(), String> {
        if let Some(ready) = pending.remove(&thread) {
            spans.push(finish_consumption(&ready, rate)?);
        }
        Ok(())
    };
    for event in events {
        if event.probe == "render" {
            flush(&mut pending, event.thread, &mut spans)?;
            let track = event
                .field("track_id")
                .filter(|track| tracks.contains(track));
            open.insert(event.thread, track);
            continue;
        }
        if event.probe == "pcm_consumed" {
            flush(&mut pending, event.thread, &mut spans)?;
            let Some(track) = open.get(&event.thread).copied().flatten() else {
                continue;
            };
            let output_start = field(event, "output_start")?;
            let output_end = field(event, "output_end")?;
            if output_end <= output_start {
                return Err(format!(
                    "consumed output {output_start}..{output_end} is empty"
                ));
            }
            pending.insert(
                event.thread,
                Pending {
                    track,
                    output_start,
                    output_end,
                    words: [0; 24],
                    seen: 0,
                },
            );
            continue;
        }
        if event.probe != "pcm_consumed_geometry" {
            continue;
        }
        let Some(current) = pending.get_mut(&event.thread) else {
            continue;
        };
        let part = usize::try_from(field(event, "part")?)
            .map_err(|_| format!("geometry part at {} does not fit", current.output_start))?;
        if part >= 6 {
            return Err(format!(
                "geometry part {part} at {} is outside the SourceSpan words",
                current.output_start
            ));
        }
        let base = part * 4;
        current.words[base] = field(event, "first")?;
        current.words[base + 1] = field(event, "second")?;
        current.words[base + 2] = field(event, "third")?;
        current.words[base + 3] = field(event, "fourth")?;
        current.seen |= 1_u8 << u32::try_from(part).expect("geometry part");
    }
    for (_, ready) in pending {
        spans.push(finish_consumption(&ready, rate)?);
    }
    Ok(spans)
}

fn source_timestamp(frame: u64, rate: u32) -> Result<Duration, String> {
    let frame = u32::try_from(frame).map_err(|_| format!("source frame {frame} exceeds u32"))?;
    Duration::try_from_secs_f64(f64::from(frame) / f64::from(rate))
        .map_err(|_| format!("source frame {frame} has no timestamp"))
}

fn authored_f32(frame: u64, markers: &[usize], hz: f64, rate: u32) -> f32 {
    let frame = usize::try_from(frame).expect("reference frame fits usize");
    f32::from(authored_sample(frame, markers, hz, rate)) / 32_768.0
}

fn reference_pcm(hz: f64, period: usize, rate: u32, speed: f32) -> Result<Vec<f32>, String> {
    let backend = StretchKind::default();
    if !backend.capabilities().contains(WarpCapabilities::KEYLOCK) {
        return Err(format!("stretch backend {backend} has no key lock"));
    }
    let length = period.saturating_mul(REFERENCE_BEATS);
    let markers: Vec<_> = (1..REFERENCE_BEATS)
        .map(|index| period.saturating_mul(index))
        .filter(|frame| frame.saturating_add(MARKER_FRAMES / 2) < length)
        .collect();
    let spec = AudioSpec::stereo(
        NonZeroU32::new(rate).ok_or_else(|| "reference rate is zero".to_owned())?,
    );
    let config = WarpConfig::builder()
        .speed(speed)
        .controls(WarpControls::builder().pitch(Pitch::HELD).build())
        .backend(backend)
        .build();
    let pcm_pools = pools();
    let mut renderer = Warp::new((), &config).renderer(spec, pcm_pools.clone());
    renderer
        .set_speed(SpeedCurve::Constant(speed), 1)
        .map_err(|error| error.to_string())?;
    let source_len = u64::try_from(length).map_err(|_| "reference length overflowed".to_owned())?;
    let mut source = 0u64;
    let mut output = Vec::new();
    let mut spins = 0u32;
    while source < source_len {
        spins += 1;
        if spins > 8_192 {
            return Err("warp reference did not finish the source".to_owned());
        }
        renderer.prepare(spec);
        let remaining = usize::try_from(source_len - source).map_err(|error| error.to_string())?;
        let meta = AudioChunkInfo {
            spec,
            frame_offset: source,
            visible_origin: Some(Duration::ZERO),
            source_revision: 1,
            timestamp: source_timestamp(source, rate)?,
            ..AudioChunkInfo::default()
        };
        let frames = match renderer.prepare_source_window(meta, remaining + 4_096, 2_048) {
            Ok(frames) => frames.get(),
            Err(WarpRenderError::NeedsService) => {
                renderer
                    .prepare_engine_latency(spec)
                    .map_err(|error| error.to_string())?;
                continue;
            }
            Err(error) => return Err(error.to_string()),
        };
        if frames == 0 {
            return Err("warp reference planned an empty quantum".to_owned());
        }
        let samples: Vec<f32> = (0..frames)
            .flat_map(|offset| {
                let frame = source + u64::try_from(offset).expect("reference offset");
                let sample = authored_f32(frame, &markers, hz, rate);
                [sample, sample]
            })
            .collect();
        let input = AudioChunk::new(
            AudioChunkInfo {
                frames: u32::try_from(frames).map_err(|error| error.to_string())?,
                ..meta
            },
            sample_buffer(&pcm_pools, &samples),
        );
        source += u64::try_from(frames).map_err(|error| error.to_string())?;
        match renderer.render_quantum(input) {
            ControlFlow::Continue(Some(chunk)) => {
                if !chunk.samples.len().is_multiple_of(CHANNELS) {
                    return Err("warp reference returned a partial frame".to_owned());
                }
                output.extend(
                    chunk
                        .samples
                        .as_chunks::<CHANNELS>()
                        .0
                        .iter()
                        .map(|frame| frame[0]),
                );
            }
            ControlFlow::Continue(None) => {}
            ControlFlow::Break(_) => return Err("warp reference terminated".to_owned()),
        }
    }
    if output.is_empty() {
        return Err("warp reference produced no PCM".to_owned());
    }
    Ok(output)
}

fn push_reference(
    failures: &mut Vec<String>,
    label: &str,
    hz: f64,
    shifted: f64,
    period: usize,
    rate: u32,
    speed: f32,
) {
    let expected = scaled_interval(period, speed);
    match reference_pcm(hz, period, rate, speed) {
        Err(error) => failures.push(format!("{label} warp reference: {error}")),
        Ok(pcm) => {
            if pcm.iter().all(|sample| sample.abs() <= f32::EPSILON) {
                failures.push(format!("{label} warp reference is silent"));
                return;
            }
            let (_, mut reference_failures) =
                measure_intervals(&format!("{label} warp reference"), &pcm, expected, None);
            failures.append(&mut reference_failures);
            push_pitch(
                failures,
                &format!("{label} warp reference"),
                &pcm,
                hz,
                shifted,
                rate,
            );
        }
    }
}

fn render(label: &'static str, sync: bool, advance: Advance) -> Capture {
    crate::mock::offline();
    let rate =
        session::with_active(|host| Ok(host.sample_rate().get())).expect("offline host rate");
    let media = tempfile::tempdir().expect("prepared media directory");
    let outgoing = prepare(
        media.path(),
        "outgoing-150",
        OUTGOING_BPM,
        OUTGOING_HZ,
        rate,
    );
    let incoming = prepare(
        media.path(),
        "incoming-100",
        INCOMING_BPM,
        INCOMING_HZ,
        rate,
    );
    let player = AudioPlayer::new(FfiPlayerConfig::for_test()).expect("ordinary SDK player");
    let mut error = player
        .set_session_tempo(HOST_BPM)
        .err()
        .map(|setup| format!("set_session_tempo: {setup}"));
    let bars = error.is_none()
        && player
            .set_crossfade_settings(FfiCrossfadeSettings {
                duration: FfiCrossfadeLength::Bars(BARS),
                curve: FfiCrossfadeCurve::EqualPower,
                depth: 1.0,
                position: 0.5,
            })
            .is_ok()
        && matches!(
            player.crossfade_settings().duration,
            FfiCrossfadeLength::Bars(BARS)
        );
    if error.is_none()
        && let Err(setup) = player.set_sync(sync)
    {
        error = Some(format!("set_sync: {setup}"));
    }
    if error.is_none()
        && let Err(setup) = player.set_key_lock(true)
    {
        error = Some(format!("set_key_lock: {setup}"));
    }
    let outgoing_item = item(&outgoing);
    let incoming_item = item(&incoming);
    let outgoing_id = outgoing_item.track_id();
    let incoming_id = incoming_item.track_id();
    if error.is_none()
        && let Err(setup) = player.append(Arc::clone(&outgoing_item))
    {
        error = Some(format!("append outgoing: {setup}"));
    }
    if error.is_none()
        && let Err(setup) = player.append(Arc::clone(&incoming_item))
    {
        error = Some(format!("append incoming: {setup}"));
    }
    if error.is_none()
        && let Err(setup) = player.select(&outgoing_item, FfiTransition::Cut)
    {
        error = Some(format!("select outgoing: {setup}"));
    }

    let mut capture = Capture {
        label,
        sync,
        advance,
        pcm: Vec::new(),
        rate,
        handover: None,
        next_at: None,
        loud_at: None,
        outgoing_on: None,
        incoming_on: None,
        key_lock: None,
        requested: false,
        bars,
        error,
        snapshot: String::new(),
        outgoing_grid: outgoing.grid,
        incoming_grid: incoming.grid,
        outgoing_track: outgoing_id.as_u64(),
        incoming_track: incoming_id.as_u64(),
        spans: Vec::new(),
        span_error: None,
    };
    if capture.error.is_none() {
        player.play();
        pull(&player, &mut capture);
    }
    drop(player);
    capture
}

fn pull(player: &AudioPlayer, capture: &mut Capture) {
    let trace = usdt::scope();
    let scope = CancelScope::new(None);
    let cancel = scope.token();
    let bar = host_bar_frames(capture.rate);
    let limit = bar.saturating_mul(8);
    let mut cursor = 0_u64;
    while cursor < limit {
        let before = capture.pcm.len();
        if let Err(render_error) =
            session::mock::render_pcm(cursor..cursor + BLOCK, &cancel, &mut capture.pcm)
        {
            capture.error = Some(render_error.to_string());
            break;
        }
        let wrote = capture.pcm.len() - before;
        let expect = usize::try_from(BLOCK).expect("block") * CHANNELS;
        if wrote != expect {
            capture.error = Some(format!("render wrote {wrote} samples, expected {expect}"));
            break;
        }
        cursor += BLOCK;
        observe(player, capture, cursor);
        ::kithara::platform::thread::paced_backoff(Duration::from_millis(1));
        if matches!(capture.advance, Advance::Next)
            && capture.next_at.is_none()
            && capture
                .loud_at
                .is_some_and(|start| cursor >= start + bar / 2)
            && player.current_item().map(|item| item.track_id().as_u64())
                == Some(capture.outgoing_track)
        {
            match player.next(FfiTransition::Crossfade) {
                Ok(()) => capture.next_at = Some(cursor),
                Err(next_error) => {
                    capture.error = Some(format!("next: {next_error}"));
                    break;
                }
            }
        }
        if capture
            .handover
            .is_some_and(|frame| cursor >= frame + bar.saturating_mul(2))
        {
            break;
        }
    }
    if matches!(capture.advance, Advance::Next)
        && capture.next_at.is_none()
        && capture.error.is_none()
    {
        capture.error = Some("explicit Next was not reached before the render cap".to_owned());
    }
    let (events, truncated) = usdt::recorded();
    assert!(!truncated, "the prepared queue retains every USDT probe");
    match read_consumptions(
        &events,
        capture.rate,
        &[capture.outgoing_track, capture.incoming_track],
    ) {
        Ok(spans) => capture.spans = spans,
        Err(error) => capture.span_error = Some(error),
    }
    drop(trace);
}

fn observe(player: &AudioPlayer, capture: &mut Capture, cursor: u64) {
    let view = player.sync_snapshot();
    capture.requested = view.requested;
    capture.key_lock = view.key_lock;
    if capture.outgoing_on.is_none()
        && view.tracks.iter().any(|track| {
            track.item.as_u64() == capture.outgoing_track && track.status == FfiSyncStatus::On
        })
    {
        capture.outgoing_on = Some(cursor);
    }
    if capture.incoming_on.is_none()
        && view.tracks.iter().any(|track| {
            track.item.as_u64() == capture.incoming_track && track.status == FfiSyncStatus::On
        })
    {
        capture.incoming_on = Some(cursor);
    }
    capture.snapshot = format!("{view:?}");
    let start = capture
        .pcm
        .len()
        .saturating_sub(usize::try_from(BLOCK).expect("block") * CHANNELS);
    if capture.loud_at.is_none()
        && capture.pcm[start..]
            .iter()
            .any(|sample| sample.abs() > 0.05)
    {
        capture.loud_at = Some(cursor.saturating_sub(BLOCK));
    }
    if capture.handover.is_none()
        && player.current_item().map(|item| item.track_id().as_u64())
            == Some(capture.incoming_track)
    {
        capture.handover = Some(cursor);
    }
}

fn push_geometry(failures: &mut Vec<String>, notes: &mut Vec<String>, capture: &Capture, end: u64) {
    if let Some(error) = &capture.span_error {
        failures.push(format!("consumed SourceSpan: {error}"));
        return;
    }
    let host_period = u64::try_from(host_beat_frames(capture.rate)).expect("host beat");
    let outgoing_period =
        u64::try_from(source_period(OUTGOING_BPM, capture.rate)).expect("outgoing beat");
    let incoming_period =
        u64::try_from(source_period(INCOMING_BPM, capture.rate)).expect("incoming beat");
    let first = |track| {
        capture
            .spans
            .iter()
            .filter(|span| span.track == track)
            .min_by_key(|span| span.output_start)
    };
    let (Some(outgoing), Some(incoming)) =
        (first(capture.outgoing_track), first(capture.incoming_track))
    else {
        failures.push("native phases need both track starts".to_owned());
        return;
    };
    for span in [outgoing, incoming] {
        if span
            .span
            .source_ratio_at(0)
            .is_none_or(|position| !within_half_frame(position, 0))
        {
            failures.push(format!(
                "track {}: the first consumed packet does not start at source zero",
                span.track
            ));
        }
    }
    let overlap_end = incoming.output_start + host_bar_frames(capture.rate) * u64::from(BARS);
    let phases = [
        (
            "outgoing solo",
            capture.outgoing_track,
            outgoing.output_start..incoming.output_start,
            outgoing_period,
        ),
        (
            "outgoing overlap",
            capture.outgoing_track,
            incoming.output_start..overlap_end,
            outgoing_period,
        ),
        (
            "incoming overlap",
            capture.incoming_track,
            incoming.output_start..overlap_end,
            incoming_period,
        ),
        (
            "incoming solo",
            capture.incoming_track,
            overlap_end..end,
            incoming_period,
        ),
    ];
    for (label, track, range, period) in phases {
        let result = if capture.sync {
            require_synced(label, &capture.spans, track, range, host_period, period)
        } else {
            require_unity(label, &capture.spans, track, range, period)
        };
        match result {
            Ok(hits) => notes.push(format!("{label}: {hits} native steps")),
            Err(error) => failures.push(error),
        }
    }
    if !capture.sync
        && let Err(error) = reject_synced(
            "sync-off outgoing",
            &capture.spans,
            capture.outgoing_track,
            outgoing.output_start..overlap_end,
            host_period,
            outgoing_period,
        )
    {
        failures.push(error);
    }
}

fn check_marker_phase(
    capture: &Capture,
    region: &Range<usize>,
    start: u64,
    track: u64,
    bpm: f64,
    samples: &[f32],
) -> Vec<String> {
    let from = region
        .start
        .max(usize::try_from(start).expect("capture start"));
    let margin = MARKER_FRAMES * 2;
    let expected: Vec<_> = (1..BEATS)
        .filter_map(|beat| {
            let source =
                u64::from(beat) * u64::try_from(source_period(bpm, capture.rate)).expect("period");
            let target = SourceSpan::new(
                source,
                source + 1,
                NonZeroU32::new(capture.rate).expect("rate"),
                1,
            )?
            .elapsed_at(0, Duration::ZERO)?;
            let at = capture
                .spans
                .iter()
                .filter(|span| span.track == track)
                .find_map(|span| {
                    let offset = span
                        .span
                        .output_nearest_since(0, Duration::ZERO, target)??;
                    (offset < span.span.output_frames()).then_some(span.output_start + offset)
                })?;
            let at = usize::try_from(at).ok()?;
            (at >= from + margin && at + margin < region.end).then(|| at - from)
        })
        .collect();
    let detected: Vec<_> = quiet_centers(samples)
        .unwrap_or_default()
        .into_iter()
        .filter(|at| *at >= margin && at + from + margin < region.end)
        .collect();
    if expected.is_empty() {
        return vec!["marker phase has no interior prepared beat".to_owned()];
    }
    center_failure(&detected, &expected).into_iter().collect()
}

fn push_markers(
    failures: &mut Vec<String>,
    left: &[f32],
    regions: &ToneRegions,
    capture: &Capture,
) -> (Vec<usize>, Vec<usize>) {
    let outgoing_expected = if capture.sync {
        scaled_interval(
            source_period(OUTGOING_BPM, capture.rate),
            held_speed(OUTGOING_BPM),
        )
    } else {
        source_period(OUTGOING_BPM, capture.rate)
    };
    let incoming_expected = if capture.sync {
        scaled_interval(
            source_period(INCOMING_BPM, capture.rate),
            held_speed(INCOMING_BPM),
        )
    } else {
        source_period(INCOMING_BPM, capture.rate)
    };
    let host_period = host_beat_frames(capture.rate);
    let rejected = (!capture.sync).then_some(host_period);
    let outgoing = slice_from(
        left,
        &regions.outgoing,
        locked_start(capture.outgoing_on, capture.loud_at),
    );
    let incoming = slice_from(
        left,
        &regions.incoming,
        locked_start(capture.incoming_on, capture.loud_at),
    );
    let (outgoing_marks, mut outgoing_failures) =
        measure_intervals("outgoing solo", outgoing, outgoing_expected, rejected);
    let (incoming_marks, mut incoming_failures) =
        measure_intervals("incoming solo", incoming, incoming_expected, rejected);
    failures.append(&mut outgoing_failures);
    failures.append(&mut incoming_failures);
    failures.extend(check_marker_phase(
        capture,
        &regions.outgoing,
        locked_start(capture.outgoing_on, capture.loud_at),
        capture.outgoing_track,
        OUTGOING_BPM,
        outgoing,
    ));
    failures.extend(check_marker_phase(
        capture,
        &regions.incoming,
        locked_start(capture.incoming_on, capture.loud_at),
        capture.incoming_track,
        INCOMING_BPM,
        incoming,
    ));
    if capture.sync {
        let overlap = &left[regions.overlap.clone()];
        failures.extend(check_marker_phase(
            capture,
            &regions.overlap,
            0,
            capture.outgoing_track,
            OUTGOING_BPM,
            overlap,
        ));
    }
    (outgoing_marks, incoming_marks)
}

fn check_request(capture: &Capture, failures: &mut Vec<String>) {
    if let Some(error) = &capture.error {
        failures.push(format!("render stopped: {error}"));
    }
    if !capture.bars {
        failures.push("crossfade profile is not one bar".to_owned());
    }
    if capture.requested != capture.sync {
        failures.push(format!(
            "sync request read back {}, scene asked for {}",
            capture.requested, capture.sync
        ));
    }
    if capture.key_lock != Some(true) {
        failures.push(format!("key lock read back {:?}", capture.key_lock));
    }
    if capture.handover.is_none() {
        failures.push("the incoming item never became current".to_owned());
    }
    if matches!(capture.advance, Advance::Next) {
        if let (Some(start), Some(handover)) = (capture.loud_at, capture.handover)
            && handover >= start + host_bar_frames(capture.rate) * 2
        {
            failures.push("Next did not precede the natural two-bar handover".to_owned());
        }
        match (capture.next_at, capture.handover) {
            (Some(next_at), Some(handover)) if next_at >= handover => {
                failures.push(format!(
                    "Next at frame {next_at} was not before handover at {handover}"
                ));
            }
            (None, _) => failures.push("explicit Next was not sent".to_owned()),
            _ => {}
        }
    }
}

fn judge(capture: &Capture) -> Verdict {
    let mut failures = Vec::new();
    let mut notes = Vec::new();
    check_request(capture, &mut failures);

    let left = left_channel(&capture.pcm);
    let regions = tone_regions(&left, capture.rate);
    let consumed = |track| {
        capture
            .spans
            .iter()
            .filter(|span| span.track == track)
            .map(|span| span.output_start..span.output_end)
            .reduce(|a, b| a.start.min(b.start)..a.end.max(b.end))
    };
    if let (Some(outgoing), Some(incoming)) = (
        consumed(capture.outgoing_track),
        consumed(capture.incoming_track),
    ) {
        let overlap = outgoing.end.saturating_sub(incoming.start);
        let expected = host_bar_frames(capture.rate) * u64::from(BARS);
        if overlap != expected {
            failures.push(format!(
                "consumed overlap is {overlap} frames, expected {expected}"
            ));
        }
    }
    if regions.overlap_blocks < 2 {
        failures.push(format!(
            "bars overlap is not audible as simultaneous carriers: {} analysis blocks",
            regions.overlap_blocks
        ));
    }
    let end = u64::try_from(left.len()).expect("capture length");
    push_geometry(&mut failures, &mut notes, capture, end);
    let (outgoing, incoming) = push_markers(&mut failures, &left, &regions, capture);

    if capture.sync {
        if capture.outgoing_on.is_none() || capture.incoming_on.is_none() {
            failures.push(format!(
                "prepared tracks did not both reach SyncStatus::On (outgoing {:?}, incoming {:?})",
                capture.outgoing_on, capture.incoming_on
            ));
        }
        push_reference(
            &mut failures,
            "outgoing",
            OUTGOING_HZ,
            SHIFTED_OUTGOING_HZ,
            source_period(OUTGOING_BPM, capture.rate),
            capture.rate,
            held_speed(OUTGOING_BPM),
        );
        push_reference(
            &mut failures,
            "incoming",
            INCOMING_HZ,
            SHIFTED_INCOMING_HZ,
            source_period(INCOMING_BPM, capture.rate),
            capture.rate,
            held_speed(INCOMING_BPM),
        );
        push_pitch(
            &mut failures,
            "outgoing",
            &left[regions.outgoing.clone()],
            OUTGOING_HZ,
            SHIFTED_OUTGOING_HZ,
            capture.rate,
        );
        push_pitch(
            &mut failures,
            "incoming",
            &left[regions.incoming.clone()],
            INCOMING_HZ,
            SHIFTED_INCOMING_HZ,
            capture.rate,
        );
    } else {
        if capture.outgoing_on.is_some() || capture.incoming_on.is_some() {
            failures.push(format!(
                "sync-off published SyncStatus::On (outgoing {:?}, incoming {:?})",
                capture.outgoing_on, capture.incoming_on
            ));
        }
        push_reference(
            &mut failures,
            "outgoing",
            OUTGOING_HZ,
            SHIFTED_OUTGOING_HZ,
            source_period(OUTGOING_BPM, capture.rate),
            capture.rate,
            1.0,
        );
        push_reference(
            &mut failures,
            "incoming",
            INCOMING_HZ,
            SHIFTED_INCOMING_HZ,
            source_period(INCOMING_BPM, capture.rate),
            capture.rate,
            1.0,
        );
    }

    let host_period = host_beat_frames(capture.rate);
    let detail = format!(
        "rate={} frames={} loud={:?} next={:?} handover={:?} outgoing_on={:?} incoming_on={:?}\nmarkers outgoing={} incoming={} overlap_blocks={} overlap_frames={}\nhost_period={} outgoing_source_period={} incoming_source_period={}\nspans outgoing={} incoming={} notes={:?}\noutgoing_deltas={:?}\nincoming_deltas={:?}\nsnapshot={}",
        capture.rate,
        left.len(),
        capture.loud_at,
        capture.next_at,
        capture.handover,
        capture.outgoing_on,
        capture.incoming_on,
        outgoing.len(),
        incoming.len(),
        regions.overlap_blocks,
        regions.overlap.len(),
        host_period,
        source_period(OUTGOING_BPM, capture.rate),
        source_period(INCOMING_BPM, capture.rate),
        span_summary(&capture.spans, capture.outgoing_track),
        span_summary(&capture.spans, capture.incoming_track),
        notes,
        outgoing
            .windows(2)
            .map(|pair| pair[1] - pair[0])
            .take(8)
            .collect::<Vec<_>>(),
        incoming
            .windows(2)
            .map(|pair| pair[1] - pair[0])
            .take(8)
            .collect::<Vec<_>>(),
        capture.snapshot,
    );
    Verdict { failures, detail }
}

fn push_pitch(
    failures: &mut Vec<String>,
    label: &str,
    samples: &[f32],
    tone: f64,
    shifted: f64,
    rate: u32,
) {
    if samples.is_empty() {
        failures.push(format!("{label}: no samples for the pitch oracle"));
        return;
    }
    let kept = goertzel_magnitude(samples, tone, rate);
    let moved = goertzel_magnitude(samples, shifted, rate);
    if !tone_dominates(samples, tone, shifted, rate) {
        failures.push(format!(
            "{label}: {tone} Hz energy {kept:.3} did not dominate shifted {shifted} Hz energy {moved:.3} by {TONE_DOMINANCE_RATIO}×"
        ));
    }
}

fn write_artifacts(capture: &Capture, verdict: &Verdict) {
    let Some(root) = std::env::var_os("KITHARA_AUDIO_ARTIFACT_DIR") else {
        return;
    };
    let dir = PathBuf::from(root);
    fs::create_dir_all(&dir).expect("artifact directory");
    let spec = AudioSpec::stereo(NonZeroU32::new(capture.rate).expect("artifact rate"));
    ::kithara::play::mock::write_pcm_wav(
        &dir.join(format!("{}.wav", capture.label)),
        &capture.pcm,
        spec,
    )
    .expect("pcm artifact");
    let advance = match capture.advance {
        Advance::Automatic => "automatic",
        Advance::Next => "next",
    };
    let body = format!(
        "scene={} sync={} advance={advance}\nbars={} key_lock={:?} requested={}\nerror={:?}\nspan_error={:?}\n{}\nfailures:\n{}\noutgoing grid: {}\nincoming grid: {}\n",
        capture.label,
        capture.sync,
        capture.bars,
        capture.key_lock,
        capture.requested,
        capture.error,
        capture.span_error,
        verdict.detail,
        if verdict.failures.is_empty() {
            "(none)".to_owned()
        } else {
            verdict.failures.join("\n")
        },
        capture.outgoing_grid,
        capture.incoming_grid,
    );
    fs::write(dir.join(format!("{}.txt", capture.label)), body).expect("receipt");
}

fn accept(label: &'static str, sync: bool, advance: Advance) {
    let capture = render(label, sync, advance);
    let verdict = judge(&capture);
    write_artifacts(&capture, &verdict);
    assert!(
        verdict.failures.is_empty(),
        "{label} failed\n{}\n{}",
        verdict.failures.join("\n"),
        verdict.detail
    );
}

fn dip_train(centers: &[usize], len: usize) -> Vec<f32> {
    let mut samples = vec![0.25; len];
    for center in centers {
        let start = center.saturating_sub(MARKER_FRAMES / 2);
        let end = start.saturating_add(MARKER_FRAMES).min(len);
        for sample in &mut samples[start..end] {
            *sample = 0.0;
        }
    }
    samples
}

fn synthetic_span(start: u64, source_frames: u64, output_frames: u64) -> Consumption {
    let rate = NonZeroU32::new(44_100).expect("rate");
    let span = SourceSpan::new(start, start + source_frames, rate, output_frames).expect("span");
    Consumption {
        track: 1,
        output_start: 0,
        output_end: output_frames,
        span,
    }
}

#[kithara::test]
fn pitch_and_phase_oracles_reject_the_shifted_tone_and_the_source_lattice() {
    let rate = 44_100;
    let period = host_beat_frames(rate);
    let source = source_period(OUTGOING_BPM, rate);
    let incoming = source_period(INCOMING_BPM, rate);
    assert_eq!(period, 22_050);
    assert_eq!(source, 17_640);
    assert_eq!(incoming, 26_460);
    assert_eq!(
        scaled_interval(source, held_speed(OUTGOING_BPM)),
        period,
        "the held 150 BPM speed must land on the host beat"
    );
    assert_eq!(
        scaled_interval(incoming, held_speed(INCOMING_BPM)),
        period,
        "the held 100 BPM speed must land on the host beat"
    );
    let step = 60.0 / OUTGOING_BPM;
    for offset in 0..=BEATS {
        assert_eq!(
            beat_frame(offset, step, rate),
            usize::from(offset) * source,
            "wire beat {offset} left the integer source lattice"
        );
    }
    assert_ne!(
        period, source,
        "the 150 BPM source lattice must differ from the host"
    );
    let tone: Vec<_> = (0..usize::try_from(rate).expect("second"))
        .map(|frame| {
            f32::from(
                Wave::Sine {
                    hz: OUTGOING_HZ,
                    peak: i16::MAX,
                }
                .sample(frame, rate),
            ) / f32::from(i16::MAX)
        })
        .collect();
    let shifted: Vec<_> = (0..usize::try_from(rate).expect("second"))
        .map(|frame| {
            f32::from(
                Wave::Sine {
                    hz: SHIFTED_OUTGOING_HZ,
                    peak: i16::MAX,
                }
                .sample(frame, rate),
            ) / f32::from(i16::MAX)
        })
        .collect();
    assert!(tone_dominates(
        &tone,
        OUTGOING_HZ,
        SHIFTED_OUTGOING_HZ,
        rate
    ));
    assert!(tone_dominates(
        &shifted,
        SHIFTED_OUTGOING_HZ,
        OUTGOING_HZ,
        rate
    ));
    assert!(
        !tone_dominates(&shifted, OUTGOING_HZ, SHIFTED_OUTGOING_HZ, rate),
        "the pitch oracle accepted 352 Hz as 440 Hz"
    );

    let media = tempfile::tempdir().expect("oracle media");
    let prepared = prepare(media.path(), "oracle-150", OUTGOING_BPM, OUTGOING_HZ, rate);
    let bytes = fs::read(&prepared.path).expect("read authored wav");
    assert_eq!(
        bytes.len(),
        44 + (prepared.beat_frames.last().copied().expect("end") + 1) * CHANNELS * 2
    );
    let marked = prepared.markers[0];
    let center = 44 + marked * CHANNELS * 2;
    let sample = i16::from_le_bytes([bytes[center], bytes[center + 1]]);
    assert_eq!(sample, 0, "quiet marker at frame {marked} is silent");
    let beside = marked + MARKER_FRAMES;
    let offset = 44 + beside * CHANNELS * 2;
    let tone = i16::from_le_bytes([bytes[offset], bytes[offset + 1]]);
    assert_eq!(
        tone,
        Wave::Sine {
            hz: OUTGOING_HZ,
            peak: TONE_PEAK,
        }
        .sample(beside, rate),
        "audio beside the quiet marker stays the source tone"
    );
}

#[kithara::test]
fn prepared_span_law_rejects_silence_shift_and_wrong_rate() {
    let host = 22_050u64;
    let source = 17_640u64;
    let output = host * 3;
    let good = synthetic_span(0, source * 3, output);
    assert!(
        require_synced("good", &[good], 1, 0..output, host, source).is_ok(),
        "the grid law rejected an exact host-to-source beat map"
    );

    let silent = require_synced("silent", &[], 1, 0..output, host, source);
    assert!(
        silent.is_err(),
        "the grid law accepted a capture with no consumed SourceSpan"
    );

    let shifted = synthetic_span(1, source * 3, output);
    let shifted = require_synced("shifted", &[shifted], 1, 0..output, host, source);
    assert!(
        shifted.is_err(),
        "the grid law accepted a one-frame source shift: {shifted:?}"
    );

    let wrong = synthetic_span(0, output, output);
    let wrong = require_synced("wrong-rate", &[wrong], 1, 0..output, host, source);
    assert!(
        wrong.is_err(),
        "the grid law accepted unity playback as the 150-to-120 beat map: {wrong:?}"
    );
}

#[kithara::test]
fn prepared_marker_oracle_rejects_silence_shift_and_wrong_rate() {
    let host = 22_050usize;
    let source = 17_640usize;
    let len = host * 4;
    let expected = [host, host * 2];
    let aligned = dip_train(&expected, len);
    assert!(
        marker_failures(&aligned, host, Some(&expected)).is_empty(),
        "the marker oracle rejected quiet markers on the host lattice"
    );

    let silent = marker_failures(&vec![0.0; len], host, None);
    assert!(
        silent
            .iter()
            .any(|failure| failure.contains("quiet markers") || failure.contains("marker")),
        "the marker oracle accepted silence: {silent:?}"
    );

    let shifted_centers = [host * 2, host * 3];
    let shifted = dip_train(&shifted_centers, len);
    let shifted = marker_failures(&shifted, host, Some(&expected));
    assert!(
        shifted
            .iter()
            .any(|failure| failure.contains("expected centers")),
        "the marker oracle accepted a one-beat shift: {shifted:?}"
    );

    let wrong_centers = [source, source * 2];
    let wrong = dip_train(&wrong_centers, len);
    let wrong = marker_failures(&wrong, host, None);
    assert!(
        wrong
            .iter()
            .any(|failure| failure.contains("marker interval")),
        "the marker oracle accepted a 150 BPM interval as the host beat: {wrong:?}"
    );
}

#[kithara::test]
fn native_phase_oracle_rejects_missing_interior_overlap_records() {
    let host = 22_050u64;
    let source = 17_640u64;
    let complete: Vec<_> = (0..8)
        .map(|beat| {
            let mut record = synthetic_span(beat * source, source, host);
            record.output_start = beat * host;
            record.output_end = (beat + 1) * host;
            record
        })
        .collect();
    assert!(require_synced("complete", &complete, 1, 0..8 * host, host, source).is_ok());
    let missing: Vec<_> = complete
        .iter()
        .copied()
        .enumerate()
        .filter_map(|(index, span)| (!matches!(index, 1 | 2)).then_some(span))
        .collect();
    assert!(
        require_synced("missing overlap", &missing, 1, 0..8 * host, host, source).is_err(),
        "removing the incoming overlap interior must fail even when solo steps survive"
    );
}

#[kithara::test(timeout(Heavy))]
fn synced_auto_advance_holds_source_pitch_on_the_host_lattice() {
    accept("synced-auto", true, Advance::Automatic);
}

#[kithara::test(timeout(Heavy))]
fn synced_next_crossfade_holds_source_pitch_on_the_host_lattice() {
    accept("synced-next", true, Advance::Next);
}

#[kithara::test(timeout(Heavy))]
fn sync_off_crossfade_keeps_each_source_beat_spacing() {
    accept("sync-off", false, Advance::Automatic);
}

const MID_OVERLAP_TARGET_BPM: f64 = 60.0;
const SHIFTED_INCOMING_60_HZ: f64 = INCOMING_HZ * (MID_OVERLAP_TARGET_BPM / INCOMING_BPM);

struct MidOverlapCapture {
    rate: u32,
    pcm: Vec<f32>,
    spans: Vec<Consumption>,
    outgoing_track: u64,
    incoming_track: u64,
    next_at: Option<u64>,
    tempo_changed_at: Option<u64>,
    handover: Option<u64>,
    outgoing_on: Option<u64>,
    incoming_on: Option<u64>,
    key_lock: Option<bool>,
    requested: bool,
    final_tempo: f64,
    final_duration: FfiCrossfadeLength,
}

fn require_beat_slope(
    label: &str,
    spans: &[Consumption],
    track: u64,
    range: Range<u64>,
    host_period: u64,
    source_period: u64,
    min_steps: usize,
) -> Result<usize, String> {
    require_coverage(spans, track, range.clone())?;
    let mut hits = 0usize;
    for frame in stepped_frames(range.clone(), host_period) {
        let position = source_at(spans, track, frame)
            .ok_or_else(|| format!("{label}: missing source at {frame}"))?;
        let next = source_at(spans, track, frame + host_period)
            .ok_or_else(|| format!("{label}: missing next source at {frame}"))?;
        let advance = ratio_sub(next, position)
            .ok_or_else(|| format!("{label}: source advance at output {frame} overflowed"))?;
        if !within_half_frame(advance, u128::from(source_period)) {
            return Err(format!(
                "{label}: source advance over {host_period} output frames at {frame} is {} from one prepared beat of {source_period}",
                frame_gap(advance, u128::from(source_period))
            ));
        }
        hits += 1;
    }
    if hits < min_steps {
        return Err(format!(
            "{label}: consumed SourceSpan covered {hits} shifted host-grid steps in {range:?}, need {min_steps} ({})",
            span_summary(spans, track)
        ));
    }
    Ok(hits)
}

fn setup_mid_overlap_player(rate: u32) -> (tempfile::TempDir, Arc<AudioPlayer>, u64, u64) {
    let media = tempfile::tempdir().expect("prepared media directory");
    let outgoing = prepare(
        media.path(),
        "outgoing-150",
        OUTGOING_BPM,
        OUTGOING_HZ,
        rate,
    );
    let incoming = prepare(
        media.path(),
        "incoming-100",
        INCOMING_BPM,
        INCOMING_HZ,
        rate,
    );

    let player = AudioPlayer::new(FfiPlayerConfig::for_test()).expect("ordinary SDK player");
    player.set_session_tempo(HOST_BPM).expect("set Host BPM");
    assert_eq!(player.session_tempo().expect("read Host BPM"), HOST_BPM);
    player
        .set_crossfade_settings(FfiCrossfadeSettings {
            duration: FfiCrossfadeLength::Bars(BARS),
            curve: FfiCrossfadeCurve::EqualPower,
            depth: 1.0,
            position: 0.5,
        })
        .expect("set bars crossfade");
    assert!(matches!(
        player.crossfade_settings().duration,
        FfiCrossfadeLength::Bars(BARS)
    ));
    player.set_sync(true).expect("enable sync");
    player.set_key_lock(true).expect("enable key lock");

    let outgoing_item = item(&outgoing);
    let incoming_item = item(&incoming);
    let outgoing_track = outgoing_item.track_id().as_u64();
    let incoming_track = incoming_item.track_id().as_u64();
    player
        .append(Arc::clone(&outgoing_item))
        .expect("append outgoing");
    player
        .append(Arc::clone(&incoming_item))
        .expect("append incoming");
    player
        .select(&outgoing_item, FfiTransition::Cut)
        .expect("select outgoing");
    player.play();

    (media, player, outgoing_track, incoming_track)
}

fn render_mid_overlap_tempo_drop() -> MidOverlapCapture {
    crate::mock::offline();
    let rate =
        session::with_active(|host| Ok(host.sample_rate().get())).expect("offline host rate");
    let (_media, player, outgoing_track, incoming_track) = setup_mid_overlap_player(rate);

    let bar = host_bar_frames(rate);
    let into_fade = bar / 4;
    let after_drop = bar.saturating_mul(4);
    // Tempo waits until the fade receipt publishes. Sending it on a rendered
    // quarter-bar alone races that receipt, and the lane aborts the change.
    let mut limit = bar.saturating_mul(12);
    let mut pcm = Vec::new();
    let mut cursor = 0_u64;
    let mut loud_at = None;
    let mut next_at = None;
    let mut tempo_requested_at = None;
    let mut tempo_changed_at = None;
    let mut handover = None;
    let mut outgoing_on = None;
    let mut incoming_on = None;
    let mut key_lock = None;
    let mut requested = false;
    let mut error = None;

    let trace = usdt::scope();
    let scope = CancelScope::new(None);
    let cancel = scope.token();
    while cursor < limit {
        let before = pcm.len();
        if let Err(render_error) =
            session::mock::render_pcm(cursor..cursor + BLOCK, &cancel, &mut pcm)
        {
            error = Some(render_error.to_string());
            break;
        }
        let wrote = pcm.len() - before;
        let expect = usize::try_from(BLOCK).expect("block") * CHANNELS;
        if wrote != expect {
            error = Some(format!("render wrote {wrote} samples, expected {expect}"));
            break;
        }
        cursor += BLOCK;

        let view = player.sync_snapshot();
        requested = view.requested;
        key_lock = view.key_lock;
        if outgoing_on.is_none()
            && view.tracks.iter().any(|track| {
                track.item.as_u64() == outgoing_track && track.status == FfiSyncStatus::On
            })
        {
            outgoing_on = Some(cursor);
        }
        if incoming_on.is_none()
            && view.tracks.iter().any(|track| {
                track.item.as_u64() == incoming_track && track.status == FfiSyncStatus::On
            })
        {
            incoming_on = Some(cursor);
        }
        let start = pcm
            .len()
            .saturating_sub(usize::try_from(BLOCK).expect("block") * CHANNELS);
        if loud_at.is_none() && pcm[start..].iter().any(|sample| sample.abs() > 0.05) {
            loud_at = Some(cursor.saturating_sub(BLOCK));
        }
        if handover.is_none()
            && player.current_item().map(|item| item.track_id().as_u64()) == Some(incoming_track)
        {
            handover = Some(cursor);
        }

        if next_at.is_none()
            && outgoing_on.is_some()
            && loud_at.is_some()
            && player.current_item().map(|item| item.track_id().as_u64()) == Some(outgoing_track)
        {
            match player.next(FfiTransition::Crossfade) {
                Ok(()) => next_at = Some(cursor),
                Err(next_error) => {
                    error = Some(format!("next: {next_error}"));
                    break;
                }
            }
        }
        if let Some(started) = handover {
            let need = started
                .saturating_add(into_fade)
                .saturating_add(after_drop)
                .saturating_add(bar);
            if need > limit {
                limit = need;
            }
        }
        if tempo_requested_at.is_some()
            && tempo_changed_at.is_none()
            && player.session_tempo().ok() == Some(MID_OVERLAP_TARGET_BPM)
        {
            tempo_changed_at = Some(cursor);
        }
        if tempo_requested_at.is_none()
            && next_at.is_some()
            && handover.is_some_and(|started| cursor >= started + into_fade)
        {
            match player.set_session_tempo(MID_OVERLAP_TARGET_BPM) {
                Ok(()) => {
                    tempo_requested_at = Some(cursor);
                    if player.session_tempo().ok() == Some(MID_OVERLAP_TARGET_BPM) {
                        tempo_changed_at = Some(cursor);
                    }
                }
                Err(tempo_error) => {
                    error = Some(format!("set_session_tempo: {tempo_error}"));
                    break;
                }
            }
        }

        ::kithara::platform::thread::paced_backoff(Duration::from_millis(1));
        if handover.is_some()
            && tempo_changed_at.is_some_and(|at| cursor >= at.saturating_add(after_drop))
        {
            break;
        }
    }
    assert!(error.is_none(), "render stopped: {error:?}");

    let (events, truncated) = usdt::recorded();
    assert!(!truncated, "the prepared queue retains every USDT probe");
    let spans = read_consumptions(&events, rate, &[outgoing_track, incoming_track])
        .expect("consumed SourceSpan geometry");
    drop(trace);

    let final_tempo = player.session_tempo().expect("final Host BPM");
    let final_duration = player.crossfade_settings().duration;
    let _ = player.set_session_tempo(HOST_BPM);
    drop(player);

    MidOverlapCapture {
        rate,
        pcm,
        spans,
        outgoing_track,
        incoming_track,
        next_at,
        tempo_changed_at,
        handover,
        outgoing_on,
        incoming_on,
        key_lock,
        requested,
        final_tempo,
        final_duration,
    }
}

fn verify_mid_overlap_tempo_drop(capture: &MidOverlapCapture) {
    assert_eq!(capture.final_tempo, MID_OVERLAP_TARGET_BPM);
    assert!(matches!(
        capture.final_duration,
        FfiCrossfadeLength::Bars(BARS)
    ));
    assert!(
        capture.outgoing_on.is_some(),
        "outgoing never reached SyncStatus::On"
    );
    assert!(
        capture.incoming_on.is_some(),
        "incoming never reached SyncStatus::On"
    );
    assert_eq!(capture.key_lock, Some(true));
    assert!(capture.requested);
    assert!(capture.handover.is_some(), "incoming never became current");
    assert!(capture.next_at.is_some(), "explicit Next was not sent");
    let tempo_at = capture
        .tempo_changed_at
        .expect("Host tempo was not shifted mid-overlap");

    let consumed = |track| {
        capture
            .spans
            .iter()
            .filter(|span| span.track == track)
            .map(|span| span.output_start..span.output_end)
            .reduce(|a, b| a.start.min(b.start)..a.end.max(b.end))
    };
    let outgoing_range = consumed(capture.outgoing_track).expect("outgoing consumed range");
    let incoming_range = consumed(capture.incoming_track).expect("incoming consumed range");
    let overlap = outgoing_range.end.saturating_sub(incoming_range.start);
    let fixed_120_overlap = host_bar_frames(capture.rate) * u64::from(BARS);
    let fixed_60_overlap = fixed_120_overlap * 2;
    assert!(
        tempo_at >= incoming_range.start && tempo_at < outgoing_range.end,
        "tempo drop at {tempo_at} was outside overlap {}..{}",
        incoming_range.start,
        outgoing_range.end
    );
    assert!(
        overlap > fixed_120_overlap + host_bar_frames(capture.rate) / 2,
        "overlap {overlap} did not stretch past fixed 120 BPM fade {fixed_120_overlap}"
    );
    assert!(
        overlap < fixed_60_overlap,
        "overlap {overlap} reached a full 60 BPM bar fade {fixed_60_overlap}"
    );

    let fast_seconds = tempo_at
        .saturating_sub(incoming_range.start)
        .to_f64()
        .expect("fast overlap frames")
        / f64::from(capture.rate);
    let slow_seconds = outgoing_range
        .end
        .saturating_sub(tempo_at)
        .to_f64()
        .expect("slow overlap frames")
        / f64::from(capture.rate);
    let rendered_beats = fast_seconds.mul_add(
        HOST_BPM / 60.0,
        slow_seconds * (MID_OVERLAP_TARGET_BPM / 60.0),
    );
    let expected_beats = f64::from(BARS * BEATS_PER_BAR);
    assert!(
        (rendered_beats - expected_beats).abs() <= 0.35,
        "integrated overlap beats {rendered_beats} missed {expected_beats}"
    );

    verify_mid_overlap_alignment_and_pitch(capture, outgoing_range, incoming_range, tempo_at);
}

fn beat_crossings_in_range(
    spans: &[Consumption],
    track: u64,
    range: Range<u64>,
    source_period: u64,
) -> Vec<u64> {
    let mut records: Vec<_> = spans
        .iter()
        .filter(|span| {
            span.track == track && span.output_start < range.end && span.output_end > range.start
        })
        .collect();
    records.sort_by_key(|span| span.output_start);
    let period = u128::from(source_period);
    let mut crossings = Vec::new();
    for beat in 1..BEATS {
        let target = u128::from(beat).saturating_mul(period);
        for span in &records {
            let start_off = range.start.saturating_sub(span.output_start);
            let end_off = span
                .output_end
                .min(range.end)
                .saturating_sub(span.output_start);
            if end_off <= start_off {
                continue;
            }
            let (Some((s_num, s_den)), Some((e_num, e_den))) = (
                span.span.source_ratio_at(start_off),
                span.span.source_ratio_at(end_off),
            ) else {
                continue;
            };
            let s_den = s_den.get();
            let e_den = e_den.get();
            let target_s = target.saturating_mul(s_den);
            let target_e = target.saturating_mul(e_den);
            if s_num <= target_s && target_e < e_num {
                let s_pos = s_num.to_f64().expect("start num") / s_den.to_f64().expect("start den");
                let e_pos = e_num.to_f64().expect("end num") / e_den.to_f64().expect("end den");
                let frac = (target.to_f64().expect("target") - s_pos) / (e_pos - s_pos);
                let delta = ((end_off - start_off).to_f64().expect("span len") * frac)
                    .round()
                    .to_u64()
                    .expect("crossing offset");
                crossings.push(span.output_start + start_off + delta);
                break;
            }
        }
    }
    crossings
}

fn verify_post_drop_markers(
    capture: &MidOverlapCapture,
    left: &[f32],
    post_drop_start: u64,
    outgoing_end: u64,
    incoming_end: u64,
) {
    let shifted_host_beat = whole_frames(60.0 / MID_OVERLAP_TARGET_BPM, capture.rate);
    let outgoing_period =
        u64::try_from(source_period(OUTGOING_BPM, capture.rate)).expect("outgoing beat");
    let incoming_period =
        u64::try_from(source_period(INCOMING_BPM, capture.rate)).expect("incoming beat");
    let crossings = beat_crossings_in_range(
        &capture.spans,
        capture.incoming_track,
        post_drop_start..incoming_end,
        incoming_period,
    );
    let margin = u64::try_from(MARKER_FRAMES).expect("marker margin");
    let overlap_beats: Vec<_> = crossings
        .iter()
        .copied()
        .filter(|&frame| frame >= post_drop_start + margin && frame + margin <= outgoing_end)
        .collect();
    assert!(
        !overlap_beats.is_empty(),
        "no post-drop beat crossing inside overlap {}..{}",
        post_drop_start,
        outgoing_end
    );
    for beat_frame in overlap_beats {
        let outgoing_pos = source_at(&capture.spans, capture.outgoing_track, beat_frame)
            .expect("outgoing source at post-drop overlap beat");
        assert!(
            near_prepared_beat(outgoing_pos, u128::from(outgoing_period)),
            "outgoing drifted off the incoming beat at post-drop overlap frame {beat_frame}"
        );
    }

    let clean_beats: Vec<_> = crossings
        .into_iter()
        .filter(|&frame| frame >= post_drop_start + margin && frame + margin <= incoming_end)
        .collect();
    assert!(
        clean_beats.len() >= 3,
        "expected at least 3 post-drop beat crossings across overlap and solo, got {}",
        clean_beats.len()
    );
    let slice_start = usize::try_from(clean_beats[0] - margin).expect("post-drop slice start");
    let slice_end = usize::try_from(*clean_beats.last().expect("last beat") + margin)
        .expect("post-drop slice end")
        .min(left.len());
    let expected_centers: Vec<_> = clean_beats
        .iter()
        .map(|&frame| usize::try_from(frame).expect("beat frame") - slice_start)
        .collect();
    // At 0.6x speed, each 2205-frame source notch stretches to ~3675 frames;
    // join dips within one stretched notch without merging adjacent 44100-frame beats.
    let centers = quiet_centers_with_join(&left[slice_start..slice_end], MARKER_FRAMES * 2)
        .expect("post-drop quiet markers");
    let mut post_drop_markers = Vec::new();
    if let Some(failure) = interval_failure("marker oracle", &centers, shifted_host_beat) {
        post_drop_markers.push(failure);
    }
    if let Some(failure) = center_failure(&centers, &expected_centers) {
        post_drop_markers.push(failure);
    }
    assert!(
        post_drop_markers.is_empty(),
        "post-drop overlap+solo audible markers missed the shifted 60 BPM centers: {post_drop_markers:?}"
    );
}

fn verify_mid_overlap_alignment_and_pitch(
    capture: &MidOverlapCapture,
    outgoing_range: Range<u64>,
    incoming_range: Range<u64>,
    tempo_at: u64,
) {
    let host_period = u64::try_from(host_beat_frames(capture.rate)).expect("host beat");
    let shifted_host_beat = whole_frames(60.0 / MID_OVERLAP_TARGET_BPM, capture.rate);
    let shifted_host_period = u64::try_from(shifted_host_beat).expect("shifted host beat");
    let outgoing_period =
        u64::try_from(source_period(OUTGOING_BPM, capture.rate)).expect("outgoing beat");
    let incoming_period =
        u64::try_from(source_period(INCOMING_BPM, capture.rate)).expect("incoming beat");

    let post_drop_start = tempo_at.saturating_add(BLOCK.saturating_mul(2));
    require_beat_slope(
        "outgoing post-drop overlap",
        &capture.spans,
        capture.outgoing_track,
        post_drop_start..outgoing_range.end,
        shifted_host_period,
        outgoing_period,
        1,
    )
    .expect("outgoing follows shifted 60 BPM Host trajectory during overlap");
    require_beat_slope(
        "incoming post-drop overlap",
        &capture.spans,
        capture.incoming_track,
        post_drop_start..outgoing_range.end,
        shifted_host_period,
        incoming_period,
        1,
    )
    .expect("incoming follows shifted 60 BPM Host trajectory during overlap");
    require_beat_slope(
        "incoming post-drop solo",
        &capture.spans,
        capture.incoming_track,
        outgoing_range.end..incoming_range.end,
        shifted_host_period,
        incoming_period,
        MIN_GRID_STEPS,
    )
    .expect("incoming solo stays on shifted 60 BPM Host trajectory");
    reject_synced(
        "incoming post-drop rejects old 120 BPM",
        &capture.spans,
        capture.incoming_track,
        outgoing_range.end..incoming_range.end,
        host_period,
        incoming_period,
    )
    .expect("incoming post-drop solo rejects old 120 BPM Host lattice");

    let left = left_channel(&capture.pcm);
    verify_post_drop_markers(
        capture,
        &left,
        post_drop_start,
        outgoing_range.end,
        incoming_range.end,
    );
    let outgoing_solo_start = usize::try_from(outgoing_range.start).expect("outgoing start");
    let outgoing_solo_end = usize::try_from(incoming_range.start).expect("incoming start");
    let incoming_solo_start = usize::try_from(outgoing_range.end).expect("outgoing end");
    let incoming_solo_end = usize::try_from(incoming_range.end)
        .expect("incoming end")
        .min(left.len());
    let incoming_solo = &left[incoming_solo_start.min(incoming_solo_end)..incoming_solo_end];
    assert!(
        tone_dominates(
            &left[outgoing_solo_start..outgoing_solo_end.min(left.len())],
            OUTGOING_HZ,
            SHIFTED_OUTGOING_HZ,
            capture.rate
        ),
        "outgoing solo lost held 440 Hz"
    );
    assert!(
        tone_dominates(
            incoming_solo,
            INCOMING_HZ,
            SHIFTED_INCOMING_60_HZ,
            capture.rate
        ),
        "incoming solo lost held 880 Hz to 60 BPM shift"
    );
    assert!(
        tone_dominates(
            incoming_solo,
            INCOMING_HZ,
            SHIFTED_INCOMING_HZ,
            capture.rate
        ),
        "incoming solo lost held 880 Hz to 120 BPM shift"
    );
}

#[kithara::test(
    flash(false),
    timeout(Heavy),
    ignore(flash, "real-clock CPU work; runs in real-clock lane")
)]
fn synced_bars_crossfade_follows_mid_overlap_tempo_change() {
    let capture = render_mid_overlap_tempo_drop();
    verify_mid_overlap_tempo_drop(&capture);
}
