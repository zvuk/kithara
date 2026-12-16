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

use super::weighted_reference::{
    CONSUMER, Consumer, INTEGRATED_LU, ISLAND, LUFS_TOL, POWER_DB, Span, TIES, TRACES,
    TRUE_PEAK_DB, Trace,
};
use crate::{
    AnalysisDemand, AnalyzerBuilder, TrackAnalysis, WeightedPower, WeightedPreparation,
    analyzer::{Extent, TrackAnalyzers},
};

type Built = AnalyzerBuilder<NoResamplerBackend, TestPools>;
type Pass = TrackAnalyzers<NoResamplerBackend, TestPools>;

fn trace(name: &str) -> &'static Trace {
    TRACES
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
        for polarity in trace.polarity {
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
    for (actual, expected) in weighted.bars().iter().zip(trace.bars) {
        assert_span(actual, expected, &trace.name);
    }
    for (actual, expected) in weighted.windows().iter().zip(trace.windows) {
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
    let run = |name: &str| {
        let trace = trace(name);
        let analysis = whole(trace);
        assert_trace(&analysis, trace);
        analysis
    };
    run("mono_48");
    run("mono_44_1");
    let partial = trace("mono_44_1");
    assert!(partial.windows[0].end < partial.frames);
    assert_eq!(partial.bars.last().expect("tail").end, partial.frames);
    let widths: Vec<u64> = trace("mono_48")
        .bars
        .iter()
        .map(|span| span.end - span.start)
        .collect();
    assert!(widths[0] != widths[1] && widths[1] != widths[2]);
    let stereo = trace("stereo_48");
    let power = bar_power(&run("stereo_48"));
    let toward_sum = 10.0 * (power / stereo.sum_powers[0]).log10();
    assert!(
        (toward_sum + 10.0 * 2.0_f64.log10()).abs() <= POWER_DB,
        "channel sum ({toward_sum} dB)"
    );
    assert_power(bar_power(&run("antiphase_48")), power, "antiphase");
    let bass = trace("bass_48");
    let treble = trace("treble_48");
    let bass_rms = rms(&pcm(bass));
    let reference_rms = bass.unweighted_rms.expect("independent bass RMS");
    assert!((bass_rms - rms(&pcm(treble))).abs() / reference_rms < 1.0e-4);
    assert!((bass_rms - reference_rms).abs() / reference_rms < 1.0e-4);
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
    let above = trace("above_70").windows[0].lufs.expect("above");
    let below = trace("below_70").windows[0].lufs.expect("below");
    assert!(above > -70.0 && below < -70.0);
    let silent = run("silence_48");
    let window = &silent.weighted_loudness().expect("weighted").windows()[0];
    assert_eq!(window.power(), Some(0.0));
    assert_eq!(window.lufs(), None);
    let ties = run("ties_44105");
    assert_eq!(TIES.trace, "ties_44105");
    let ends: Vec<u64> = ties
        .weighted_loudness()
        .expect("weighted")
        .windows()
        .iter()
        .map(|window| window.range().end)
        .collect();
    assert!(
        ends[usize::try_from(TIES.k - 30).expect("cadence index")] == TIES.end
            && !ends.contains(&TIES.half_up_end),
        "ties-to-even {} missing or half-up {} present in {ends:?}",
        TIES.end,
        TIES.half_up_end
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
        .filter(|window| {
            window
                .lufs()
                .is_none_or(|level| level <= consumer.threshold_lufs)
        })
        .count();
    assert_eq!(quiet, consumer.quiet_windows);
    let mut active: Vec<f64> = windows
        .iter()
        .filter_map(WeightedPower::lufs)
        .filter(|level| *level > consumer.threshold_lufs)
        .collect();
    assert_eq!(active.len(), consumer.active_count);
    active.sort_by(f64::total_cmp);
    let h = consumer.percentile * (active.len() - 1).to_f64().expect("active");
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
    let phrase = trace(CONSUMER.trace);
    let full = whole(phrase);
    assert_trace(&full, phrase);
    assert_consumer(&full, &CONSUMER);
    assert_trace(&measure(phrase, &uneven(phrase.frames)), phrase);
}

#[kithara::test]
fn a_trailing_partial_frame_preserves_prepared_measurements() {
    let source = trace("stereo_48");
    let pools = pools();
    let mut samples = pcm(source);
    let mut pass = builder(&pools, source, prepared_bars(source))
        .build(axis(source), "weighted".into(), 0, AnalysisDemand::LOUDNESS)
        .expect("pass");
    push(&mut pass, &pools, source, &samples, 0..1);
    samples.push(0.75);
    pass.push(
        &chunk(&pools, layout(source), axis(source), &samples, 0),
        &mut Extent::default(),
        None,
    )
    .expect("only whole stereo frames are admitted");
    assert_trace(&finish(&mut pass, source.frames), source);
}

#[kithara::test]
fn checkpoint_restore_keeps_the_filter_tail() {
    let phrase = trace("phrase_48");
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
    let mono = trace("mono_48");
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
    let source = trace(ISLAND.trace);
    let range = ISLAND.start..ISLAND.end;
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
        let db = 10.0 * (power / ISLAND.reset_power).log10();
        panic!("island power {power} is {db} dB from a zero-state reset");
    }
}

#[kithara::test]
fn a_fractional_rate_closes_the_first_gating_block_at_400_ms() {
    let source = trace("ties_44105");
    let frames = 17_642;
    let pools = pools();
    let samples = pcm(source);
    for prepared in [false, true] {
        let built = if prepared {
            builder(&pools, source, prepared_bars(source))
        } else {
            AnalyzerBuilder::<NoResamplerBackend, _>::new(pools.clone()).with_loudness()
        };
        let mut pass = built
            .build(
                axis(source),
                "fractional".into(),
                0,
                AnalysisDemand::LOUDNESS,
            )
            .expect("pass");
        push(&mut pass, &pools, source, &samples, 0..8_821);
        let progress = pass
            .progress(None, false, NonZeroU64::MIN, Some(frames))
            .expect("checkpoint");
        let mut resumed = built.restore(&progress, NonZeroU64::MIN).expect("restore");
        for meter in [&mut pass, &mut resumed] {
            push(meter, &pools, source, &samples, 8_821..frames);
            let analysis = finish(meter, frames);
            let integrated = analysis
                .loudness()
                .expect("complete 400 ms block")
                .integrated_lufs();
            let expected = source.integrated_lufs.expect("reference tone loudness");
            assert!((f64::from(integrated) - expected).abs() <= INTEGRATED_LU);
        }
    }
}

#[kithara::test]
fn terminal_true_peak_flushes_without_padding_checkpoint_state() {
    let source = trace("mono_48");
    let frames = u64::from(source.rate);
    let end = usize::try_from(frames).expect("frames");
    let mut samples = vec![0.0; end];
    samples[end - 2..].fill(0.5);
    // Ideal sinc interpolation halfway between two unit-spaced half-amplitude samples.
    let expected = 20.0 * (2.0 / PI).log10();
    for prepared in [false, true] {
        let pools = pools();
        let built = if prepared {
            builder(&pools, source, std::iter::once(0..frames).collect())
        } else {
            AnalyzerBuilder::<NoResamplerBackend, _>::new(pools.clone()).with_loudness()
        };
        let mut pass = built
            .build(axis(source), "terminal".into(), 0, AnalysisDemand::LOUDNESS)
            .expect("pass");
        push(&mut pass, &pools, source, &samples, 0..frames);
        let provisional = finish(&mut pass, frames);
        let unflushed = provisional
            .loudness()
            .expect("pulse summary")
            .true_peak_dbtp();
        assert!((unflushed - 20.0 * 0.5_f32.log10()).abs() < 0.001);
        let progress = pass
            .progress(None, false, NonZeroU64::MIN, Some(frames))
            .expect("checkpoint");
        let mut resumed = built.restore(&progress, NonZeroU64::MIN).expect("restore");
        for meter in [&mut pass, &mut resumed] {
            meter.settle();
            let analysis = finish(meter, frames);
            let actual = f64::from(analysis.loudness().expect("terminal peak").true_peak_dbtp());
            assert!(
                (actual - expected).abs() <= TRUE_PEAK_DB,
                "{actual} vs {expected}"
            );
        }
    }
}
