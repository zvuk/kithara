//! Shared `AnalyzerBuilder` contracts use source frames at 48 kHz and half-open coverage.
//! Frozen `bass_48` and `treble_48` use `scipy` 1.18.1 and `numpy` 2.5.5 `DeMan` oracles.
//! Raw `RMS` is 0.1414213565492422; `K` powers are 0.015392387810146513 and 0.05072451340016809.
//! Low-band edge is 155.2404142063467 Hz; the caller sets -24 `dBFS` for occupancy.
//! Publication counters and the preparation revision are independent.

use std::{f64::consts::PI, num::NonZeroU32, ops::Range};

use kithara_platform::time::Duration;
use kithara_resampler::NoResamplerBackend;
use kithara_signal::{AudioChunk, AudioChunkInfo, AudioSpec, ChannelLayout};
use kithara_test_utils::{
    bufpool::{Pools, TestPools, pools, sample_buffer},
    kithara,
};
use num_traits::ToPrimitive;

use super::weighted_reference::{POWER_DB, TRACES, Trace};
use crate::{
    AnalysisDemand, AnalyzerBuilder, TrackAnalysis, WeightedPreparation,
    analyzer::{Extent, TrackAnalyzers},
};

const RATE: u32 = 48_000;
const KICK_HZ: f64 = 60.0;
const KICK_PEAK: f64 = 0.5;
const KICK_TAU_S: f64 = 0.04;
const KICK_FRAMES: u64 = 3_840;
const LEAD_FRAMES: u64 = 3_072;
const KICK_TOTAL: u64 = 24_576;
const PHASE_DB: f32 = 0.1;
const OCCUPANCY_DB: f32 = -24.0;
const PREP_REVISION: u64 = 7;
const RMS_REL: f64 = 1.0e-4;
const BAND_GAP_DB: f64 = 12.0;

type Built = AnalyzerBuilder<NoResamplerBackend, TestPools>;

fn rate() -> NonZeroU32 {
    NonZeroU32::new(RATE).expect("rate")
}

fn demand() -> AnalysisDemand {
    AnalysisDemand::ENERGY.union(AnalysisDemand::LOUDNESS)
}

fn trace(name: &str) -> &'static Trace {
    TRACES
        .iter()
        .find(|trace| trace.name == name)
        .expect("trace")
}

fn rms(samples: &[f32]) -> f64 {
    let energy = samples
        .iter()
        .map(|sample| f64::from(*sample).powi(2))
        .sum::<f64>();
    (energy / samples.len().to_f64().expect("samples")).sqrt()
}

fn sine_pcm(trace: &Trace) -> Vec<f32> {
    (0..trace.frames.to_usize().expect("frames"))
        .map(|frame| {
            let n = frame.to_f64().expect("frame");
            let phase = 2.0 * PI * trace.hz * n / f64::from(trace.rate);
            (phase.sin() * trace.peak).to_f32().expect("sample")
        })
        .collect()
}

/// A silent window has 3072 frames. A 60 `Hz` kick follows in stereo `f32` `PCM`.
/// Peak is 0.5. Decay is 40 milliseconds.
/// The kick has 3840 frames. The full signal has 24576 frames.
///
/// The right channel uses polarity `+1` or `-1`.
/// The comparison bound is 0.1 `dB`.
fn kick_pcm(polarity: f64) -> Vec<f32> {
    let total = KICK_TOTAL.to_usize().expect("frames");
    let lead = LEAD_FRAMES.to_usize().expect("lead");
    let end = lead + KICK_FRAMES.to_usize().expect("kick");
    (0..total)
        .flat_map(|frame| {
            let sample = if frame < lead || frame >= end {
                0.0
            } else {
                let into = (frame - lead).to_f64().expect("kick");
                let time = into / f64::from(RATE);
                let phase = 2.0 * PI * KICK_HZ * into / f64::from(RATE);
                (phase.sin() * KICK_PEAK * (-time / KICK_TAU_S).exp())
                    .to_f32()
                    .expect("sample")
            };
            [
                sample,
                (f64::from(sample) * polarity).to_f32().expect("right"),
            ]
        })
        .collect()
}

fn chunk(pools: &Pools, layout: ChannelLayout, samples: &[f32]) -> AudioChunk {
    let frames = samples.len() / usize::from(layout.channels());
    AudioChunk::new(
        AudioChunkInfo {
            spec: AudioSpec::new(layout, rate()),
            frame_offset: 0,
            frames: u32::try_from(frames).expect("chunk frames"),
            media_origin: Some(Duration::ZERO),
            visible_origin: Some(Duration::ZERO),
            ..Default::default()
        },
        sample_buffer(pools, samples),
    )
}

fn measure(
    built: &Built,
    pools: &Pools,
    token: &str,
    open_revision: u64,
    layout: ChannelLayout,
    samples: &[f32],
    frames: u64,
) -> TrackAnalysis {
    let mut pass: TrackAnalyzers<_, _> = built
        .build(rate(), token.into(), open_revision, demand())
        .expect("pass");
    pass.push(&chunk(pools, layout, samples), &mut Extent::default(), None)
        .expect("PCM");
    pass.snapshot(None, false, Some(frames)).expect("snapshot")
}

fn energy_builder(pools: &Pools, windows: NonZeroU32) -> Built {
    AnalyzerBuilder::<NoResamplerBackend, _>::new(pools.clone()).with_energy_windows(windows)
}

fn weighted_builder(pools: &Pools, revision: u64, frames: u64) -> Built {
    let preparation =
        WeightedPreparation::new(revision, std::iter::once(0..frames).collect()).expect("prep");
    energy_builder(pools, NonZeroU32::MIN.saturating_add(3))
        .with_loudness()
        .with_weighted_loudness(preparation)
}

fn windows(analysis: &TrackAnalysis, range: Range<u64>) -> Vec<(Range<u64>, f32)> {
    analysis.bass_windows(range).collect()
}

fn mean_low_db(analysis: &TrackAnalysis, range: Range<u64>) -> f64 {
    let mut power = 0.0;
    let mut frames = 0_u64;
    for (span, db) in analysis.bass_windows(range) {
        let width = span.end - span.start;
        frames += width;
        power += width.to_f64().expect("width") * 10.0_f64.powf(f64::from(db) / 10.0);
    }
    10.0 * (power / frames.to_f64().expect("frames")).log10()
}

fn assert_power(actual: f64, expected: f64, what: &str) {
    let db = 10.0 * (actual / expected).log10();
    assert!(expected > 0.0 && db.abs() <= POWER_DB, "{what}: {db} dB");
}

fn assert_phase(left: &[(Range<u64>, f32)], right: &[(Range<u64>, f32)]) {
    assert_eq!(left.len(), right.len());
    assert!(!left.is_empty(), "windows stay measured");
    for ((left_span, left_db), (right_span, right_db)) in left.iter().zip(right) {
        assert_eq!(left_span, right_span);
        assert!(
            (left_db - right_db).abs() <= PHASE_DB,
            "{left_db} vs {right_db}"
        );
    }
}

#[kithara::test]
fn inphase_and_antiphase_low_kicks_keep_window_bass_evidence() {
    let pools = pools();
    let built = energy_builder(&pools, NonZeroU32::MIN);
    let run = |token, polarity| {
        measure(
            &built,
            &pools,
            token,
            0,
            ChannelLayout::STEREO,
            &kick_pcm(polarity),
            KICK_TOTAL,
        )
    };
    let inphase = run("kick-inphase", 1.0);
    let antiphase = run("kick-antiphase", -1.0);
    let range = 0..KICK_TOTAL;
    let left = windows(&inphase, range.clone());
    let right = windows(&antiphase, range.clone());
    assert!(left.iter().any(|(_, db)| *db > -40.0), "{left:?}");
    assert_phase(&left, &right);
    assert_eq!(
        inphase
            .energy()
            .expect("energy")
            .bass_windows(range.clone())
            .collect::<Vec<_>>(),
        left
    );
    assert_phase(
        &windows(&inphase, LEAD_FRAMES..LEAD_FRAMES + KICK_FRAMES),
        &windows(&antiphase, LEAD_FRAMES..LEAD_FRAMES + KICK_FRAMES),
    );
    let occ = |analysis: &TrackAnalysis| {
        analysis
            .bass_occupancy(range.clone(), OCCUPANCY_DB)
            .expect("occ")
    };
    assert!((occ(&inphase) - occ(&antiphase)).abs() <= f64::EPSILON);
    assert!(inphase.bass_per_bar(OCCUPANCY_DB).is_none());
}

#[kithara::test]
fn native_window_bass_join_does_not_require_a_matching_bar() {
    let bass = trace("bass_48");
    let pools = pools();
    let bars = vec![0..u64::from(RATE), u64::from(RATE)..bass.frames];
    let preparation = WeightedPreparation::new(PREP_REVISION, bars).expect("prep");
    let built = energy_builder(&pools, NonZeroU32::MIN.saturating_add(3))
        .with_loudness()
        .with_weighted_loudness(preparation);
    let analysis = measure(
        &built,
        &pools,
        "bass-native-window",
        0,
        ChannelLayout::MONO,
        &sine_pcm(bass),
        bass.frames,
    );
    let weighted = analysis.weighted_loudness().expect("K");
    let window = &weighted.windows()[0];
    let range = window.range();
    assert_eq!(range, 0..bass.frames);
    assert_eq!(weighted.bars().len(), 2);
    assert!(weighted.bars().iter().all(|bar| bar.range() != range));
    assert!(weighted.bar(range.clone(), PREP_REVISION).is_none());
    let (occupancy, power) = analysis
        .bass_weighted(range.clone(), PREP_REVISION, OCCUPANCY_DB)
        .expect("native window join");
    assert_eq!(power, window);
    assert_power(
        power.power().expect("power"),
        bass.windows[0].power,
        "window",
    );
    assert_eq!(occupancy, analysis.bass_occupancy(range, OCCUPANCY_DB));
    assert!(occupancy.expect("occupancy") > 0.5);
}

#[kithara::test]
fn bass_rich_and_treble_keep_equal_rms_and_separate_weighted_evidence() {
    let bass = trace("bass_48");
    let treble = trace("treble_48");
    let bass_pcm = sine_pcm(bass);
    let treble_pcm = sine_pcm(treble);
    let reference = bass.unweighted_rms.expect("rms");
    assert!((rms(&bass_pcm) - rms(&treble_pcm)).abs() / reference < RMS_REL);
    assert!((rms(&bass_pcm) - reference).abs() / reference < RMS_REL);
    let pools = pools();
    let built = weighted_builder(&pools, PREP_REVISION, bass.frames);
    let run = |token, pcm: &[f32], frames| {
        measure(&built, &pools, token, 0, ChannelLayout::MONO, pcm, frames)
    };
    let bass_a = run("bass-48", &bass_pcm, bass.frames);
    let treble_a = run("treble-48", &treble_pcm, treble.frames);
    assert_ne!(bass_a.revision(), PREP_REVISION);
    assert_eq!(bass_a.token().as_str(), "bass-48");
    assert_eq!(bass_a.source_sample_rate(), rate());
    let step = u64::from(bass_a.energy().expect("energy").step_frames().get());
    let bass_db = mean_low_db(&bass_a, step..bass.frames);
    let treble_db = mean_low_db(&treble_a, step..treble.frames);
    assert!(
        bass_db - treble_db > BAND_GAP_DB,
        "{bass_db} vs {treble_db}"
    );
    let bar = 0..bass.frames;
    let bass_occ = bass_a
        .bass_occupancy(bar.clone(), OCCUPANCY_DB)
        .expect("bass");
    let treble_occ = treble_a
        .bass_occupancy(bar.clone(), OCCUPANCY_DB)
        .expect("treble");
    assert!(
        bass_occ > 0.5 && treble_occ < 0.5,
        "{bass_occ} {treble_occ}"
    );
    let bass_k = bass_a.weighted_loudness().expect("bass K");
    let treble_k = treble_a.weighted_loudness().expect("treble K");
    assert_eq!(bass_k.revision(), PREP_REVISION);
    assert_power(
        bass_k.bars()[0].power().expect("p"),
        bass.bars[0].power,
        "bass",
    );
    assert_power(
        treble_k.bars()[0].power().expect("p"),
        treble.bars[0].power,
        "treble",
    );
    let gap = 10.0
        * (treble_k.bars()[0].power().expect("t") / bass_k.bars()[0].power().expect("b")).log10();
    assert!(gap.abs() > 1.0, "{gap} dB");
    let (occ, power) = bass_a
        .bass_weighted(bar.clone(), PREP_REVISION, OCCUPANCY_DB)
        .expect("join");
    assert_eq!(occ, Some(bass_occ));
    assert_eq!(power.range(), bar);
    assert_power(power.power().expect("joined"), bass.bars[0].power, "join");
    let window = bass_k.windows()[0].range();
    let (window_occ, window_power) = bass_a
        .bass_weighted(window.clone(), PREP_REVISION, OCCUPANCY_DB)
        .expect("win");
    assert_eq!(
        window_occ,
        bass_a.bass_occupancy(window.clone(), OCCUPANCY_DB)
    );
    assert_eq!(window_power.range(), window);
    assert!(bass_a.fingerprint().energy().is_some());
    assert!(bass_a.fingerprint().weighted_loudness().is_some());
    assert!(bass_a.bass_per_bar(OCCUPANCY_DB).is_none());
    assert!(!windows(&bass_a, bar.clone()).is_empty());

    let foreign = measure(
        &weighted_builder(&pools, PREP_REVISION + 1, bass.frames),
        &pools,
        "bass-48",
        PREP_REVISION - 1,
        ChannelLayout::MONO,
        &bass_pcm,
        bass.frames,
    );
    assert_eq!(
        foreign.weighted_loudness().expect("K").revision(),
        PREP_REVISION + 1
    );
    assert!(
        foreign
            .bass_weighted(bar.clone(), PREP_REVISION, OCCUPANCY_DB)
            .is_none()
    );
    assert!(
        foreign
            .weighted_loudness()
            .expect("K")
            .bar(bar.clone(), PREP_REVISION + 1)
            .is_some()
    );
    assert!(!windows(&foreign, bar.clone()).is_empty());
    assert!(
        bass_a
            .bass_weighted(1..bass.frames, PREP_REVISION, OCCUPANCY_DB)
            .is_none()
    );
    let energy_only = measure(
        &energy_builder(&pools, NonZeroU32::MIN.saturating_add(3)),
        &pools,
        "bass-48",
        0,
        ChannelLayout::MONO,
        &bass_pcm,
        bass.frames,
    );
    assert!(
        energy_only
            .bass_weighted(bar, PREP_REVISION, OCCUPANCY_DB)
            .is_none()
    );
    assert!(!windows(&energy_only, 0..bass.frames).is_empty());
}
