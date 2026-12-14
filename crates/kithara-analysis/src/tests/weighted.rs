use std::{
    f64::consts::PI,
    num::{NonZeroU32, NonZeroU64},
    ops::Range,
    slice,
};

use kithara_platform::time::Duration;
use kithara_resampler::NoResamplerBackend;
use kithara_signal::{AudioChunk, AudioChunkInfo, AudioSpec, ChannelLayout};
use kithara_test_utils::{
    bufpool::{Pools, TestPools, pools, sample_buffer},
    kithara,
};
use num_traits::ToPrimitive;
use serde::Deserialize;

use crate::{
    AnalysisDemand, AnalyzerBuilder, TrackAnalysis, WeightedPower, WeightedPreparation,
    analyzer::{Extent, TrackAnalyzers},
};

const POWER_DB: f64 = 0.01;
const LUFS_TOL: f64 = 0.01;
const INTEGRATED_LU: f64 = 0.1;
const TRUE_PEAK_DB: f64 = 0.1;

type Built = AnalyzerBuilder<NoResamplerBackend, TestPools>;
type Pass = TrackAnalyzers<NoResamplerBackend, TestPools>;

#[derive(Deserialize)]
struct Fixture {
    ties: Tie,
    island: Island,
    consumer: Consumer,
    traces: Vec<Trace>,
}

#[derive(Deserialize)]
struct Tie {
    trace: String,
    end: u64,
    half_up_end: u64,
}

#[derive(Deserialize)]
struct Island {
    trace: String,
    start: u64,
    end: u64,
    reset_power: f64,
}

#[derive(Deserialize)]
struct Consumer {
    trace: String,
    active_count: usize,
    quiet_windows: usize,
    p75_lufs: f64,
    reference_power: f64,
    channels: u32,
}

#[derive(Deserialize)]
struct Trace {
    name: String,
    kind: String,
    rate: u32,
    frames: u64,
    revision: u64,
    hz: f64,
    peak: f64,
    polarity: Vec<f64>,
    tone_frames: Option<u64>,
    #[serde(skip)]
    bars: Vec<Span>,
    #[serde(skip)]
    windows: Vec<Span>,
    integrated_lufs: Option<f64>,
    true_peak_dbtp: Option<f64>,
    #[serde(default)]
    unweighted_rms: f64,
    #[serde(default)]
    sum_powers: Vec<f64>,
}

#[derive(Deserialize)]
struct Span {
    start: u64,
    end: u64,
    power: f64,
    lufs: Option<f64>,
}

fn fixture() -> Fixture {
    let mut fixture: Fixture =
        serde_json::from_str(include_str!("../../tests/fixtures/weighted-reference.json"))
            .expect("weighted reference metadata");
    for row in include_str!("../../tests/fixtures/weighted-powers.csv")
        .lines()
        .skip(1)
    {
        let fields: Vec<_> = row.split(',').collect();
        let [name, kind, start, end, power, lufs] = fields.as_slice() else {
            panic!("reference row");
        };
        let trace = fixture
            .traces
            .iter_mut()
            .find(|trace| trace.name == *name)
            .expect("reference trace");
        let span = Span {
            start: start.parse().expect("start frame"),
            end: end.parse().expect("end frame"),
            power: power.parse().expect("power"),
            lufs: (!lufs.is_empty()).then(|| lufs.parse().expect("LUFS")),
        };
        match *kind {
            "bar" => trace.bars.push(span),
            "window" => trace.windows.push(span),
            _ => panic!("reference kind"),
        }
    }
    fixture
}

fn trace<'a>(fixture: &'a Fixture, name: &str) -> &'a Trace {
    fixture
        .traces
        .iter()
        .find(|trace| trace.name == name)
        .expect("trace")
}

fn axis(trace: &Trace) -> NonZeroU32 {
    NonZeroU32::new(trace.rate).expect("rate")
}

fn layout(trace: &Trace) -> ChannelLayout {
    match trace.polarity.len() {
        1 => ChannelLayout::MONO,
        _ => ChannelLayout::STEREO,
    }
}

fn pcm(trace: &Trace) -> Vec<f32> {
    let channels = trace.polarity.len();
    let frames = trace.frames.to_usize().expect("frames");
    let tone = trace
        .tone_frames
        .unwrap_or(trace.frames)
        .to_usize()
        .expect("tone");
    let mut samples = Vec::with_capacity(frames * channels);
    for frame in 0..frames {
        let sample = if trace.kind == "silence" || frame >= tone {
            0.0
        } else {
            (2.0 * PI * trace.hz * frame.to_f64().expect("frame") / f64::from(trace.rate)).sin()
                * trace.peak
        };
        for polarity in &trace.polarity {
            samples.push((sample * polarity).to_f32().expect("sample"));
        }
    }
    samples
}

fn prepared_bars(trace: &Trace) -> Vec<Range<u64>> {
    trace.bars.iter().map(|span| span.start..span.end).collect()
}

fn builder(pools: &Pools, trace: &Trace, bars: Vec<Range<u64>>) -> Built {
    let preparation = WeightedPreparation::new(trace.revision, bars).expect("preparation");
    AnalyzerBuilder::<NoResamplerBackend, _>::new(pools.clone())
        .with_loudness()
        .with_weighted_loudness(preparation)
}

fn chunk(
    pools: &Pools,
    layout: ChannelLayout,
    rate: NonZeroU32,
    samples: &[f32],
    at: u64,
) -> AudioChunk {
    let frames = samples.len() / usize::from(layout.channels());
    AudioChunk::new(
        AudioChunkInfo {
            spec: AudioSpec::new(layout, rate),
            frame_offset: at,
            frames: u32::try_from(frames).expect("chunk frames"),
            media_origin: Some(Duration::ZERO),
            visible_origin: Some(Duration::ZERO),
            ..Default::default()
        },
        sample_buffer(pools, samples),
    )
}

fn push(pass: &mut Pass, pools: &Pools, trace: &Trace, samples: &[f32], span: Range<u64>) {
    let channels = usize::from(layout(trace).channels());
    let start = span.start.to_usize().expect("start");
    let end = span.end.to_usize().expect("end");
    pass.push(
        &chunk(
            pools,
            layout(trace),
            axis(trace),
            &samples[start * channels..end * channels],
            span.start,
        ),
        &mut Extent::default(),
        None,
    )
    .expect("PCM");
}

fn finish(pass: &mut Pass, frames: u64) -> TrackAnalysis {
    pass.snapshot(None, false, Some(frames)).expect("snapshot")
}

fn measure(trace: &Trace, spans: &[Range<u64>]) -> TrackAnalysis {
    let pools = pools();
    let samples = pcm(trace);
    let mut pass = builder(&pools, trace, prepared_bars(trace))
        .build(axis(trace), "weighted".into(), 0, AnalysisDemand::LOUDNESS)
        .expect("pass");
    for span in spans {
        push(&mut pass, &pools, trace, &samples, span.clone());
    }
    finish(&mut pass, trace.frames)
}

fn uneven(frames: u64) -> Vec<Range<u64>> {
    let mut spans = Vec::new();
    let mut start = 0;
    for step in [64_u64, 1_024, 7, 4_096].into_iter().cycle() {
        if start >= frames {
            break;
        }
        let end = (start + step).min(frames);
        spans.push(start..end);
        start = end;
    }
    spans
}

fn assert_power(actual: f64, expected: f64, what: &str) {
    let db = 10.0 * (actual / expected).log10();
    assert!(
        expected > 0.0 && db.abs() <= POWER_DB,
        "{what}: {actual} vs {expected} ({db} dB)"
    );
}

fn assert_span(actual: &WeightedPower, expected: &Span, what: &str) {
    assert_eq!(actual.range(), expected.start..expected.end, "{what}");
    match actual.power() {
        Some(0.0) => assert_eq!(expected.power, 0.0, "{what} zero"),
        Some(power) => assert_power(power, expected.power, what),
        None => panic!("{what}: missing power"),
    }
    match (actual.lufs(), expected.lufs) {
        (None, None) => {}
        (Some(actual), Some(expected)) => assert!(
            (actual - expected).abs() <= LUFS_TOL,
            "{what}: {actual} vs {expected}"
        ),
        _ => panic!("{what}: loudness availability mismatch"),
    }
}

fn bar_power(analysis: &TrackAnalysis) -> f64 {
    analysis.weighted_loudness().expect("weighted").bars()[0]
        .power()
        .expect("power")
}

fn assert_trace(analysis: &TrackAnalysis, trace: &Trace) {
    assert!(analysis.energy().is_none(), "LOUDNESS runs no energy");
    assert!(analysis.is_complete(), "{}", trace.name);
    let weighted = analysis.weighted_loudness().expect("weighted");
    assert_eq!(weighted.sample_rate(), axis(trace));
    assert_eq!(weighted.layout(), layout(trace));
    assert_eq!(weighted.revision(), trace.revision);
    assert_eq!(weighted.covered_frames(), trace.frames);
    assert_eq!(weighted.bars().len(), trace.bars.len());
    assert_eq!(weighted.windows().len(), trace.windows.len());
    for (actual, expected) in weighted.bars().iter().zip(&trace.bars) {
        assert_span(actual, expected, &trace.name);
    }
    for (actual, expected) in weighted.windows().iter().zip(&trace.windows) {
        assert_span(actual, expected, &trace.name);
    }
    match (
        analysis.loudness(),
        trace.integrated_lufs,
        trace.true_peak_dbtp,
    ) {
        (None, None, _) => {}
        (Some(summary), Some(expected), peak) => {
            let integrated = f64::from(summary.integrated_lufs());
            assert!(
                (integrated - expected).abs() <= INTEGRATED_LU,
                "{}",
                trace.name
            );
            if let Some(peak) = peak {
                let actual = f64::from(summary.true_peak_dbtp());
                assert!(
                    (actual - peak).abs() <= TRUE_PEAK_DB,
                    "{} true peak {actual} vs {peak}",
                    trace.name
                );
            }
        }
        _ => panic!("{}: integrated availability mismatch", trace.name),
    }
}

fn whole(trace: &Trace) -> TrackAnalysis {
    measure(trace, slice::from_ref(&(0..trace.frames)))
}

#[kithara::test]

fn reference_traces_match_the_independent_weighted_fixture() {
    let fixture = fixture();
    let run = |name: &str| {
        let trace = trace(&fixture, name);
        let analysis = whole(trace);
        assert_trace(&analysis, trace);
        analysis
    };
    run("mono_48");
    run("mono_44_1");
    let partial = trace(&fixture, "mono_44_1");
    assert!(partial.windows[0].end < partial.frames);
    assert_eq!(partial.bars.last().expect("tail").end, partial.frames);
    let widths: Vec<u64> = trace(&fixture, "mono_48")
        .bars
        .iter()
        .map(|span| span.end - span.start)
        .collect();
    assert!(widths[0] != widths[1] && widths[1] != widths[2]);
    let stereo = trace(&fixture, "stereo_48");
    let power = bar_power(&run("stereo_48"));
    let toward_sum = 10.0 * (power / stereo.sum_powers[0]).log10();
    assert!(
        (toward_sum + 10.0 * 2.0_f64.log10()).abs() <= POWER_DB,
        "channel sum ({toward_sum} dB)"
    );
    assert_power(bar_power(&run("antiphase_48")), power, "antiphase");
    let bass = trace(&fixture, "bass_48");
    let treble = trace(&fixture, "treble_48");
    let bass_rms = rms(&pcm(bass));
    assert!((bass_rms - rms(&pcm(treble))).abs() / bass.unweighted_rms < 1.0e-4);
    assert!((bass_rms - bass.unweighted_rms).abs() / bass.unweighted_rms < 1.0e-4);
    let difference = 10.0 * (bar_power(&run("treble_48")) / bar_power(&run("bass_48"))).log10();
    assert!(
        difference.abs() > 1.0,
        "weighted difference was {difference} dB"
    );
    let at = run("at_70");
    assert!(
        (at.weighted_loudness().expect("weighted").windows()[0]
            .lufs()
            .expect("gate-level S3")
            + 70.0)
            .abs()
            <= LUFS_TOL
    );
    run("above_70");
    run("below_70");
    let above = trace(&fixture, "above_70").windows[0].lufs.expect("above");
    let below = trace(&fixture, "below_70").windows[0].lufs.expect("below");
    assert!(above > -70.0 && below < -70.0);
    let silent = run("silence_48");
    let window = &silent.weighted_loudness().expect("weighted").windows()[0];
    assert_eq!(window.power(), Some(0.0));
    assert_eq!(window.lufs(), None);
    let ties = run("ties_44105");
    assert_eq!(fixture.ties.trace, "ties_44105");
    let ends: Vec<u64> = ties
        .weighted_loudness()
        .expect("weighted")
        .windows()
        .iter()
        .map(|window| window.range().end)
        .collect();
    assert!(
        ends.contains(&fixture.ties.end) && !ends.contains(&fixture.ties.half_up_end),
        "ties-to-even {} missing or half-up {} present in {ends:?}",
        fixture.ties.end,
        fixture.ties.half_up_end
    );
}

fn rms(samples: &[f32]) -> f64 {
    let energy = samples
        .iter()
        .map(|sample| f64::from(*sample).powi(2))
        .sum::<f64>();
    (energy / samples.len().to_f64().expect("samples")).sqrt()
}

fn assert_consumer(analysis: &TrackAnalysis, consumer: &Consumer) {
    let windows = analysis.weighted_loudness().expect("weighted").windows();
    let quiet = windows
        .iter()
        .filter(|window| window.lufs().is_none_or(|level| level <= -70.0))
        .count();
    assert_eq!(quiet, consumer.quiet_windows);
    let mut active: Vec<f64> = windows
        .iter()
        .filter_map(WeightedPower::lufs)
        .filter(|level| *level > -70.0)
        .collect();
    assert_eq!(active.len(), consumer.active_count);
    active.sort_by(f64::total_cmp);
    let h = 0.75 * (active.len() - 1).to_f64().expect("active");
    let lower = h.floor().to_usize().expect("index");
    let upper = h.ceil().to_usize().expect("index");
    let p75 = if lower == upper {
        active[lower]
    } else {
        let fraction = h - lower.to_f64().expect("index");
        active[lower] + fraction * (active[upper] - active[lower])
    };
    assert!((p75 - consumer.p75_lufs).abs() <= LUFS_TOL, "{p75}");
    let power = 10.0_f64.powf((p75 + 0.691) / 10.0) / f64::from(consumer.channels);
    assert_power(power, consumer.reference_power, "inverse power");
}

#[kithara::test]

fn contiguous_chunks_match_and_consumer_percentile_uses_every_window() {
    let fixture = fixture();
    let phrase = trace(&fixture, &fixture.consumer.trace);
    let full = whole(phrase);
    assert_trace(&full, phrase);
    assert_consumer(&full, &fixture.consumer);
    assert_trace(&measure(phrase, &uneven(phrase.frames)), phrase);
}

#[kithara::test]

fn checkpoint_restore_keeps_the_filter_tail() {
    let fixture = fixture();
    let phrase = trace(&fixture, "phrase_48");
    let pools = pools();
    let built = builder(&pools, phrase, prepared_bars(phrase));
    let samples = pcm(phrase);
    for split in [1, phrase.tone_frames.expect("tone")] {
        let mut first = built
            .build(axis(phrase), "weighted".into(), 0, AnalysisDemand::LOUDNESS)
            .expect("pass");
        push(&mut first, &pools, phrase, &samples, 0..split);
        let progress = first
            .progress(None, false, NonZeroU64::MIN, Some(phrase.frames))
            .expect("checkpoint");
        let mut resumed = built.restore(&progress, NonZeroU64::MIN).expect("restore");
        push(&mut resumed, &pools, phrase, &samples, split..phrase.frames);
        assert_trace(&finish(&mut resumed, phrase.frames), phrase);
    }
}

#[kithara::test]

fn unprepared_revision_and_incomplete_bars_stay_unavailable() {
    let fixture = fixture();
    let mono = trace(&fixture, "mono_48");
    let analysis = whole(mono);
    let weighted = analysis.weighted_loudness().expect("weighted");
    let prepared = mono.bars[0].start..mono.bars[0].end;
    assert!(weighted.bar(0..1, mono.revision).is_none());
    assert!(
        weighted
            .bar(prepared, mono.revision.wrapping_add(1))
            .is_none()
    );
    let pools = pools();
    let mut bars = prepared_bars(mono);
    let extra = mono.frames..mono.frames + 64;
    bars.push(extra.clone());
    let samples = pcm(mono);
    let mut pass = builder(&pools, mono, bars)
        .build(axis(mono), "weighted".into(), 0, AnalysisDemand::LOUDNESS)
        .expect("pass");
    push(&mut pass, &pools, mono, &samples, 0..mono.frames);
    let analysis = finish(&mut pass, mono.frames);
    let weighted = analysis.weighted_loudness().expect("weighted");
    let incomplete = weighted
        .bar(extra, mono.revision)
        .expect("bar past the pushed audio");
    assert!(incomplete.power().is_none());
    assert!(incomplete.lufs().is_none());
    assert_eq!(weighted.covered_frames(), mono.frames);
}

#[kithara::test]

fn later_island_is_not_measured_from_a_reset_filter() {
    let fixture = fixture();
    let source = trace(&fixture, &fixture.island.trace);
    let range = fixture.island.start..fixture.island.end;
    let pools = pools();
    let samples = pcm(source);
    let mut pass = builder(&pools, source, vec![range.clone()])
        .build(axis(source), "weighted".into(), 0, AnalysisDemand::LOUDNESS)
        .expect("pass");
    push(&mut pass, &pools, source, &samples, range.clone());
    let analysis = finish(&mut pass, source.frames);
    assert!(!analysis.is_complete());
    let Some(weighted) = analysis.weighted_loudness() else {
        return;
    };
    assert_eq!(weighted.covered_frames(), 0);
    if let Some(power) = weighted
        .bar(range, source.revision)
        .and_then(WeightedPower::power)
    {
        let db = 10.0 * (power / fixture.island.reset_power).log10();
        panic!("island power {power} is {db} dB from a zero-state reset");
    }
}
