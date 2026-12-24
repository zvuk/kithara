use std::num::{NonZeroU16, NonZeroU32};

use kithara_beat::{BeatGridModel, GridBeat};
use kithara_platform::time::Duration;
use kithara_signal::SessionFrame;
use kithara_sync::{
    PhaseError, SessionBeat, SourceGrid, SpeedCurve, Tempo, TempoStep, TempoTrajectory,
    phase_error, speed_curve,
};
use kithara_test_utils::kithara;
use num_traits::ToPrimitive;

use crate::{
    AnalysisFingerprint, BeatArtifact, BeatGridState, BeatSnapshot, BeatState, GRID_SCHEMA_VERSION,
    RawBeatGrid, TrackAnalysis,
};

const RATE: u32 = 48_000;
const DETECTOR_FPS: f64 = 50.0;
const STEADY_BPM: f64 = 127.14;
const HOST_BPM: f64 = 120.0;
const BEAT_COUNT: u32 = 80;
const ONSET_LIMIT_SECONDS: f64 = 0.015;
const LATTICE_STEP_SECONDS: f64 = 2e-9;
const LOCAL_BPM_LIMIT: f64 = 0.2;
const PHASE_LIMIT_BEATS: f64 = 1e-3;
const DETECTOR_GAP_SHORT: f64 = 0.46;
const DETECTOR_GAP_LONG: f64 = 0.48;

/// Source rate of the analytical fixtures for the public steady-lattice
/// contract. No detector, audio, or model runs. Provenance: token
/// `steady-lattice-v1`, revision 11, fingerprint `steady-lattice-fixture:v1`,
/// media zero at frame 0, first onset at 2 s. Coverage spans the extent.
/// Observed markers are 50 fps quantized unless a test names another source.
/// Held-out true onsets stay off the detector. Thresholds: 15 ms onset, lattice
/// step 2 ns, 10 ms drift over 32 beats, constant host 120 BPM.
fn rate() -> NonZeroU32 {
    NonZeroU32::new(RATE).expect("invariant: fixture rate is nonzero")
}

fn true_onset_seconds(ordinal: u32) -> f64 {
    2.0 + f64::from(ordinal) * 60.0 / STEADY_BPM
}

fn quantized_frame(ordinal: u32) -> u64 {
    let quantized = (true_onset_seconds(ordinal) * DETECTOR_FPS).round() / DETECTOR_FPS;
    (quantized * f64::from(RATE))
        .round()
        .to_u64()
        .expect("invariant: quantized marker is a source frame")
}

fn quantized_marks(count: u32, confidence: Option<f32>) -> Vec<(u64, Option<f32>)> {
    (0..count)
        .map(|ordinal| (quantized_frame(ordinal), confidence))
        .collect()
}

fn publication(
    token: &str,
    bpm: f64,
    marks: Vec<(u64, Option<f32>)>,
    extent: u64,
) -> TrackAnalysis {
    publication_on_grid(token, bpm, marks, extent, None)
}

fn publication_on_grid(
    token: &str,
    bpm: f64,
    marks: Vec<(u64, Option<f32>)>,
    extent: u64,
    grid: Option<BeatGridModel>,
) -> TrackAnalysis {
    TrackAnalysis::builder()
        .token(token.into())
        .revision(11)
        .source_sample_rate(rate())
        .media_origin(Duration::ZERO)
        .extent(extent)
        .coverage(std::iter::once(0..extent).collect())
        .settled(true)
        .maybe_grid(grid)
        .fingerprint(
            AnalysisFingerprint::builder()
                .beat("steady-lattice-fixture:v1")
                .build(),
        )
        .beat(BeatSnapshot::new(
            BeatArtifact::new(bpm, marks, Vec::new()),
            BeatState::Final,
            Vec::new(),
        ))
        .build()
}

fn quantized_extent(count: u32) -> u64 {
    quantized_frame(count - 1) + u64::from(RATE)
}

fn published_grid(analysis: &TrackAnalysis) -> &BeatGridModel {
    analysis
        .grid()
        .expect("invariant: a measured tempo publishes a grid")
}

fn projected_grid(analysis: &TrackAnalysis) -> BeatGridModel {
    BeatGridModel::try_from(analysis).expect("invariant: public projection states a grid")
}

fn local_bpms(beats: &[GridBeat]) -> Vec<f64> {
    beats
        .windows(2)
        .map(|pair| {
            let ordinals = (pair[1].ordinal - pair[0].ordinal)
                .to_f64()
                .expect("invariant: ordinal span fits f64");
            60.0 * ordinals / (pair[1].at - pair[0].at)
        })
        .collect()
}

fn source_grid(model: &BeatGridModel) -> SourceGrid {
    SourceGrid::new(model.geometry(), rate(), None, false).expect("served source geometry")
}

fn host() -> TempoTrajectory {
    TempoTrajectory::new(
        TempoStep {
            frame: SessionFrame::new(0),
            beat: SessionBeat::default(),
            tempo: Tempo::new(HOST_BPM).expect("invariant: host tempo is valid"),
        },
        NonZeroU16::new(4).expect("invariant: fixture meter is nonzero"),
        rate(),
    )
}

fn media_duration(seconds: f64) -> Duration {
    Duration::try_from_secs_f64(seconds).expect("invariant: media seconds are a duration")
}

fn wrapped_phase(error: PhaseError) -> f64 {
    let phase = error.beats.rem_euclid(error.period);
    if phase > error.period / 2.0 {
        phase - error.period
    } else {
        phase
    }
}

/// The measured beats at ordinal 0 and at the last measured ordinal.
fn measured_span(model: &BeatGridModel) -> (GridBeat, GridBeat) {
    let beat = |ordinal: i64| {
        *model
            .as_raw()
            .beats
            .iter()
            .find(|beat| beat.ordinal == ordinal)
            .expect("invariant: a measured beat is published")
    };
    (beat(0), beat(i64::from(BEAT_COUNT - 1)))
}

/// Asserts one constant source advance law from `first` to `last`, and returns
/// its speed.
fn constant_law(model: &BeatGridModel, first: GridBeat, last: GridBeat) -> f64 {
    let source = source_grid(model);
    let host = host();
    let cue = media_duration(first.at);
    let cue_bpm = source
        .bpm_at_frame(first.at * f64::from(RATE))
        .expect("source tempo at the cue");
    let span_beats = (last.ordinal - first.ordinal)
        .to_f64()
        .expect("invariant: ordinal span fits f64");
    let output_seconds = span_beats / (HOST_BPM / 60.0);
    let horizon = (output_seconds * f64::from(RATE))
        .round()
        .to_u64()
        .expect("invariant: full-span horizon is a frame count");
    let (curve, _) = speed_curve(&host, &source, cue, SessionFrame::new(0), None, horizon)
        .expect("full-span speed curve");
    let speed = match curve {
        SpeedCurve::Constant(speed) => f64::from(speed),
        SpeedCurve::Approach(law) => {
            assert_eq!(law.time_constant(), 0.0, "one constant analytic law");
            assert_eq!(law.initial(), law.target());
            law.target()
        }
        other => panic!("steady lattice must use one constant source advance, got {other:?}"),
    };
    let expected = (HOST_BPM / 60.0) * (60.0 / cue_bpm);
    assert!(
        (speed - expected).abs() < 1e-12,
        "constant speed {speed} missed host/source ratio {expected}"
    );
    speed
}

fn assert_preconditions(analysis: &TrackAnalysis) {
    assert_eq!(analysis.token().as_str(), "steady-lattice-v1");
    assert_eq!(analysis.revision(), 11);
    assert_eq!(
        analysis.fingerprint().beat(),
        Some("steady-lattice-fixture:v1")
    );
    assert_eq!(analysis.source_sample_rate(), rate());
    assert_eq!(analysis.media_origin(), Some(Duration::ZERO));
    assert!(analysis.is_complete());
    assert!(analysis.is_settled());
    assert_eq!(
        analysis.beat().expect("beat snapshot").state(),
        BeatState::Final
    );
}

#[kithara::test]
fn quantized_127_14_markers_keep_detector_gaps_before_the_fit() {
    let frames: Vec<u64> = (0..BEAT_COUNT).map(quantized_frame).collect();
    let gaps: Vec<f64> = frames
        .windows(2)
        .map(|pair| {
            (pair[1] - pair[0])
                .to_f64()
                .expect("invariant: frame gap fits f64")
                / f64::from(RATE)
        })
        .collect();
    assert!(
        gaps.iter()
            .any(|gap| (*gap - DETECTOR_GAP_LONG).abs() < 1e-9),
        "fixture must keep the 0.48 s detector gap"
    );
    assert!(
        gaps.iter()
            .any(|gap| (*gap - DETECTOR_GAP_SHORT).abs() < 1e-9),
        "fixture must keep the 0.46 s detector gap"
    );
    let max_onset_ms = (0..BEAT_COUNT)
        .map(|ordinal| {
            (quantized_frame(ordinal)
                .to_f64()
                .expect("invariant: marker frame fits f64")
                / f64::from(RATE)
                - true_onset_seconds(ordinal))
            .abs()
                * 1_000.0
        })
        .fold(0.0, f64::max);
    assert!(
        max_onset_ms > 5.0,
        "quantization must move markers, got {max_onset_ms} ms"
    );
}

/// The final 32 source observations never enter the artifact or fitter.
#[kithara::test]
fn quantized_127_14_fit_stays_on_one_lattice_with_held_out_onsets() {
    let training_count = BEAT_COUNT - 32;
    let marks = quantized_marks(training_count, Some(1.0));
    let analysis = publication(
        "steady-lattice-v1",
        STEADY_BPM,
        marks,
        quantized_extent(BEAT_COUNT),
    );
    assert_preconditions(&analysis);
    let support = analysis.grid_support();
    assert_eq!(support.classification(), crate::GridSupportClass::Steady);
    assert!(support.max_residual_seconds().expect("measured residual") <= ONSET_LIMIT_SECONDS);
    assert!(
        support
            .max_window_drift_seconds()
            .expect("measured windows")
            <= 0.010
    );
    let published = published_grid(&analysis);
    let projected = projected_grid(&analysis);
    assert_eq!(published.as_raw().beats, projected.as_raw().beats);
    let beats = &published.as_raw().beats;
    assert!(
        beats.len() >= usize::try_from(training_count).expect("training count"),
        "the published grid keeps the observed span"
    );

    let first = beats[0];
    let last = *beats.last().expect("fitted beats");
    let span = (last.ordinal - first.ordinal)
        .to_f64()
        .expect("invariant: ordinal span fits f64");
    let period = (last.at - first.at) / span;
    for beat in beats {
        let ordinal = (beat.ordinal - first.ordinal)
            .to_f64()
            .expect("invariant: ordinal fits f64");
        let expected = first.at + ordinal * period;
        assert!(
            (beat.at - expected).abs() <= LATTICE_STEP_SECONDS,
            "beat {beat:?} left the source-frame lattice"
        );
        let frame = beat.at * f64::from(RATE);
        let expected_frame = (first.at + ordinal * period) * f64::from(RATE);
        assert!(
            (frame - expected_frame).abs() <= LATTICE_STEP_SECONDS * f64::from(RATE),
            "beat {beat:?} left the source-frame lattice"
        );
    }

    for tempo in local_bpms(beats) {
        assert!(
            (tempo - STEADY_BPM).abs() <= LOCAL_BPM_LIMIT,
            "local rate {tempo} inherited detector-frame modulation"
        );
        assert!(
            (tempo - 60.0 / DETECTOR_GAP_LONG).abs() > 1.0,
            "local rate {tempo} latched to the 0.48 s detector gap"
        );
        assert!(
            (tempo - 60.0 / DETECTOR_GAP_SHORT).abs() > 1.0,
            "local rate {tempo} latched to the 0.46 s detector gap"
        );
    }

    let mut held_out = 0_u32;
    let source = source_grid(published);
    for ordinal in training_count..BEAT_COUNT {
        assert!(
            !analysis
                .beat()
                .expect("training artifact")
                .artifact()
                .beats()
                .contains(&quantized_frame(ordinal)),
            "held-out marker entered training"
        );
        let fitted = source
            .frame_at_beat(f64::from(ordinal))
            .expect("fitted lattice predicts the withheld beat")
            / f64::from(RATE);
        let error = (fitted - true_onset_seconds(ordinal)).abs();
        assert!(
            error <= ONSET_LIMIT_SECONDS,
            "held-out onset {ordinal} missed by {error} s"
        );
        held_out += 1;
    }
    assert!(held_out >= 32, "held-out coverage needs a 32-beat window");

    let confidences = analysis
        .beat()
        .expect("beat snapshot")
        .artifact()
        .beat_confidence();
    assert!(
        confidences.iter().all(Option::is_some),
        "detector confidence stays on observations"
    );
}

#[kithara::test]
fn steady_lattice_uses_a_constant_source_law_over_the_full_span() {
    let analysis = publication(
        "steady-lattice-v1",
        STEADY_BPM,
        quantized_marks(BEAT_COUNT, Some(1.0)),
        quantized_extent(BEAT_COUNT),
    );
    assert_preconditions(&analysis);
    let model = published_grid(&analysis);
    let (first, last) = measured_span(model);
    let beats = &model.as_raw().beats;
    let source = source_grid(model);
    let host = host();
    let cue = media_duration(first.at);
    let cue_phase = phase_error(&host, &source, cue, SessionFrame::new(0)).expect("cue phase");
    assert!(
        wrapped_phase(cue_phase).abs() <= PHASE_LIMIT_BEATS,
        "cue phase drifted by {} beats",
        wrapped_phase(cue_phase)
    );

    let cue_bpm = source
        .bpm_at_frame(first.at * f64::from(RATE))
        .expect("source tempo at the cue");
    for beat in beats
        .iter()
        .filter(|beat| beat.ordinal >= first.ordinal && beat.ordinal <= last.ordinal)
    {
        let bpm = source
            .bpm_at_frame(beat.at * f64::from(RATE))
            .expect("source tempo on a listed beat");
        assert!(
            (bpm - cue_bpm).abs() <= LOCAL_BPM_LIMIT,
            "source advance changed at beat {}",
            beat.ordinal
        );
    }

    let span_beats = (last.ordinal - first.ordinal)
        .to_f64()
        .expect("invariant: ordinal span fits f64");
    let output_seconds = span_beats / (HOST_BPM / 60.0);
    let horizon = (output_seconds * f64::from(RATE))
        .round()
        .to_u64()
        .expect("invariant: full-span horizon is a frame count");
    let speed = constant_law(model, first, last);

    let end_session = SessionFrame::new(i64::try_from(horizon - 1).expect("horizon fits i64"));
    let consumed = speed * (output_seconds - 1.0 / f64::from(RATE));
    let end_position = media_duration(first.at + consumed);
    let end_phase = phase_error(&host, &source, end_position, end_session).expect("end phase");
    assert!(
        wrapped_phase(end_phase).abs() <= PHASE_LIMIT_BEATS,
        "full-span phase drifted by {} beats",
        wrapped_phase(end_phase)
    );
    let landed = source
        .frame_at_beat(
            last.ordinal
                .to_f64()
                .expect("invariant: last ordinal fits f64"),
        )
        .expect("source frame at the last beat")
        / f64::from(RATE);
    assert!(
        (landed - last.at).abs() <= LATTICE_STEP_SECONDS,
        "full-span landing {landed} missed last beat {}",
        last.at
    );
}

#[kithara::test]
fn a_real_tempo_change_keeps_piecewise_geometry_and_source_law() {
    const HALF: u32 = 48;
    const SLOW_PERIOD: u64 = 24_000;
    const FAST_PERIOD: u64 = 32_000;
    let slow: Vec<(u64, Option<f32>)> = (0..HALF)
        .map(|ordinal| (u64::from(ordinal) * SLOW_PERIOD, Some(1.0)))
        .collect();
    let change_at = u64::from(HALF - 1) * SLOW_PERIOD;
    let fast: Vec<(u64, Option<f32>)> = (1..HALF)
        .map(|ordinal| (change_at + u64::from(ordinal) * FAST_PERIOD, Some(1.0)))
        .collect();
    let marks: Vec<_> = slow.into_iter().chain(fast).collect();
    let extent = marks.last().expect("marks").0 + 1;
    let analysis = publication("steady-lattice-v1", 120.0, marks, extent);
    assert_preconditions(&analysis);

    let model = published_grid(&analysis);
    let beats = &model.as_raw().beats;
    let tempos = local_bpms(beats);
    let opening = tempos[0];
    let closing = *tempos.last().expect("closing tempo");
    assert!((opening - 120.0).abs() < 0.5, "opens at {opening} BPM");
    assert!((closing - 90.0).abs() < 0.5, "ends at {closing} BPM");
    assert!(
        (opening - closing).abs() > 10.0,
        "a real tempo change must keep both rates"
    );

    let first = beats[0];
    let last = *beats.last().expect("fitted beats");
    let span = (last.ordinal - first.ordinal)
        .to_f64()
        .expect("invariant: ordinal span fits f64");
    let period = (last.at - first.at) / span;
    let off_lattice = beats.iter().any(|beat| {
        let ordinal = (beat.ordinal - first.ordinal)
            .to_f64()
            .expect("invariant: ordinal fits f64");
        (beat.at - (first.at + ordinal * period)).abs() > 0.010
    });
    assert!(
        off_lattice,
        "separated windows that exceed 10 ms over 32 beats cannot share one lattice"
    );

    let source = source_grid(model);
    let host = host();
    let cue = media_duration(first.at);
    let span_beats = span;
    let output_seconds = span_beats / (HOST_BPM / 60.0);
    let horizon = (output_seconds * f64::from(RATE))
        .round()
        .to_u64()
        .expect("invariant: full-span horizon is a frame count");
    let (curve, _) = speed_curve(&host, &source, cue, SessionFrame::new(0), None, horizon)
        .expect("piecewise speed curve");
    assert!(
        matches!(curve, SpeedCurve::ApproachSteps(_)),
        "variable tempo must keep a piecewise source law, got {curve:?}"
    );
}

#[kithara::test]
fn none_confidence_markers_do_not_confirm_or_shift_the_fitted_lattice() {
    let observed = quantized_marks(BEAT_COUNT, Some(0.9));
    let mut mixed = observed.clone();
    mixed.extend((0..BEAT_COUNT).filter_map(|ordinal| {
        let frame = quantized_frame(ordinal).saturating_add(1_440);
        observed
            .iter()
            .all(|(observed_frame, _)| *observed_frame != frame)
            .then_some((frame, None))
    }));
    mixed.sort_by_key(|(frame, _)| *frame);

    let extent = quantized_extent(BEAT_COUNT) + 1_440;
    let baseline = publication("steady-lattice-v1", STEADY_BPM, observed, extent);
    let polluted = publication("steady-lattice-v1", STEADY_BPM, mixed, extent);
    assert_preconditions(&baseline);

    let baseline_beats = &published_grid(&baseline).as_raw().beats;
    let polluted_beats = &published_grid(&polluted).as_raw().beats;
    assert_eq!(
        baseline_beats.len(),
        polluted_beats.len(),
        "None-confidence marks must not add measured beats"
    );
    for (want, got) in baseline_beats.iter().zip(polluted_beats.iter()) {
        assert_eq!(want.ordinal, got.ordinal);
        assert!(
            (want.at - got.at).abs() <= LATTICE_STEP_SECONDS,
            "None-confidence mark shifted ordinal {} from {} to {}",
            want.ordinal,
            want.at,
            got.at
        );
    }
    assert!(
        (published_grid(&baseline).as_raw().bpm - published_grid(&polluted).as_raw().bpm).abs()
            < 0.01,
        "None-confidence marks must not confirm a second tempo"
    );

    let none_only = publication(
        "steady-lattice-v1",
        STEADY_BPM,
        quantized_marks(BEAT_COUNT, None),
        quantized_extent(BEAT_COUNT),
    );
    assert!(
        none_only
            .grid()
            .is_none_or(|grid| grid.as_raw().beats.is_empty()),
        "synthetic None-confidence marks cannot state a measured lattice"
    );
}

/// A repeated marker of one beat adds no window evidence, so the source keeps
/// one constant law. The repeated marker sits after beat 0 or after beat 40.
/// The law is constant to within 1e-6 BPM, the nanosecond rounding of the
/// listed beats.
#[kithara::test]
fn a_repeated_marker_keeps_one_constant_source_law() {
    for after in [0_usize, 40] {
        let mut marks = quantized_marks(BEAT_COUNT, Some(1.0));
        let repeated = (marks[after].0 + 1, Some(1.0));
        marks.insert(after + 1, repeated);
        let analysis = publication(
            "steady-lattice-v1",
            STEADY_BPM,
            marks,
            quantized_extent(BEAT_COUNT),
        );
        let model = published_grid(&analysis);
        let source = source_grid(model);
        let last = i64::from(BEAT_COUNT - 1);
        let mut tempos: Vec<f64> = Vec::new();
        for beat in &model.as_raw().beats {
            if (0..=last).contains(&beat.ordinal) {
                tempos.push(
                    source
                        .bpm_at_frame(beat.at * f64::from(RATE))
                        .expect("source tempo on a listed beat"),
                );
            }
        }
        assert_eq!(
            tempos.len(),
            usize::try_from(BEAT_COUNT).expect("count fits usize"),
            "repeated after beat {after}"
        );
        let opening = tempos[0];
        assert!(
            tempos.iter().all(|bpm| (*bpm - opening).abs() < 1e-6),
            "repeated after beat {after}: the source law must stay constant: {tempos:?}"
        );
        let (first, last) = measured_span(model);
        constant_law(model, first, last);
    }
}

/// Exact observations at a period of 24,001 frames keep every published beat
/// within half a nanosecond of one lattice, intro and outro included.
/// The source keeps one constant law from the first intro beat to the last
/// outro beat.
#[kithara::test]
fn extrapolated_edges_keep_the_constant_law_of_exact_observations() {
    const PERIOD: u64 = 24_001;
    let marks: Vec<(u64, Option<f32>)> = (0..33_u32)
        .map(|ordinal| (100_001 + u64::from(ordinal) * PERIOD, Some(1.0)))
        .collect();
    let analysis = publication("steady-lattice-v1", 120.0, marks, 100_001 + 48 * PERIOD);
    let model = published_grid(&analysis);
    let beats = &model.as_raw().beats;
    let first = beats[0];
    let last = *beats.last().expect("last published beat");
    assert!(first.ordinal < 0, "the fixture states an intro");
    assert!(last.ordinal > 32, "the fixture states an outro");
    constant_law(model, first, last);
}

/// Builds the immutable 48 kHz fixture: first onset at 2 s, 24,000-frame
/// intervals, with exactly 24 extra frames per interval in the declared
/// ordinal range. Every observation sways by `sway` frames, even ordinals
/// forward and odd ordinals back.
fn window_shift(
    count: u32,
    changed: std::ops::Range<u32>,
    sway: u64,
    grid: Option<BeatGridModel>,
) -> TrackAnalysis {
    let mut frame = 2 * u64::from(RATE);
    let marks: Vec<_> = (0..count)
        .map(|ordinal| {
            let offset = if ordinal % 2 == 0 {
                i64::try_from(sway).expect("invariant: sway fits i64")
            } else {
                -i64::try_from(sway).expect("invariant: sway fits i64")
            };
            let marker = (
                u64::try_from(i64::try_from(frame).expect("invariant: frame fits i64") + offset)
                    .expect("invariant: a swayed observation is a frame"),
                Some(1.0),
            );
            frame += if changed.contains(&ordinal) {
                24_024
            } else {
                24_000
            };
            marker
        })
        .collect();
    publication_on_grid("steady-lattice-v1", 120.0, marks, frame, grid)
}

fn assert_variable_source_law(analysis: &TrackAnalysis) {
    let model = published_grid(analysis);
    let source = source_grid(model);
    let first = model.as_raw().beats.first().expect("observed grid");
    let (curve, _) = speed_curve(
        &host(),
        &source,
        media_duration(first.at),
        SessionFrame::new(0),
        None,
        u64::MAX,
    )
    .expect("variable source law");
    assert!(
        matches!(curve, SpeedCurve::ApproachSteps(_)),
        "measured tempo changes must retain variable geometry: {curve:?}"
    );
}

/// Both extreme windows are 8 ms from this averaged line, but they disagree
/// with each other by 16 ms over 32 beat intervals.
#[kithara::test]
fn window_to_window_drift_rejects_a_global_average_lattice() {
    let period = 0.50025;
    let grid = BeatGridModel::try_from(RawBeatGrid {
        state: BeatGridState::Final,
        duration: None,
        meter: None,
        model_id: "average-lattice".into(),
        beats: (0..65_i32)
            .map(|ordinal| GridBeat {
                at: 2.0 + f64::from(ordinal) * period,
                ordinal: i64::from(ordinal),
            })
            .collect(),
        bpm: 60.0 / period,
        schema_version: GRID_SCHEMA_VERSION,
        revision: 11,
    })
    .expect("one averaged lattice");
    let analysis = window_shift(65, 32..64, 0, Some(grid));
    let support = analysis.grid_support();
    assert_eq!(support.observed_beats(), 65);
    assert_eq!(support.classification(), crate::GridSupportClass::NonSteady);
    assert!(support.max_window_drift_seconds().expect("extreme windows") >= 0.016 - 1e-9);
}

#[kithara::test]
fn window_to_window_drift_keeps_the_65_marker_step_variable() {
    let analysis = window_shift(65, 32..64, 0, None);
    assert_eq!(
        analysis.grid_support().classification(),
        crate::GridSupportClass::NonSteady
    );
    assert_variable_source_law(&analysis);
}

#[kithara::test]
fn short_tempo_island_keeps_the_161_marker_source_variable() {
    let analysis = window_shift(161, 64..96, 0, None);
    assert_eq!(
        analysis.grid_support().classification(),
        crate::GridSupportClass::NonSteady
    );
    assert_variable_source_law(&analysis);
}

/// The observations sway forward on even beats and back on odd beats, by 6 ms
/// at 288 frames or by 5 ms at 240 frames. Each interval then leaves its period
/// by twice that. The period steps by 24 frames after beat 32. The sway keeps
/// the gaps off the detector frame grid, so the windows still disagree by 16 ms
/// and the step keeps its own geometry.
#[kithara::test]
fn a_tempo_step_under_swaying_observations_stays_variable() {
    for sway in [288_u64, 240] {
        let analysis = window_shift(65, 32..64, sway, None);
        assert_eq!(
            analysis.grid_support().classification(),
            crate::GridSupportClass::NonSteady,
            "sway {sway} keeps the tempo step non-steady"
        );
        assert_variable_source_law(&analysis);
    }
}

/// A steady track on the detector frame grid carries one frame correction about
/// every forty beats. One such correction inside a 32-beat window moves its
/// period. The run keeps one lattice and the source keeps one constant law.
#[kithara::test]
fn a_steady_detector_frame_track_stays_on_one_lattice() {
    let marks: Vec<(u64, Option<f32>)> = (0..97_u32)
        .map(|ordinal| {
            let at = 2.0011 + f64::from(ordinal) * 0.5005;
            let quantized = (at * DETECTOR_FPS).round() / DETECTOR_FPS;
            let frame = (quantized * f64::from(RATE))
                .round()
                .to_u64()
                .expect("invariant: quantized marker is a source frame");
            (frame, Some(1.0))
        })
        .collect();
    let gaps: Vec<u64> = marks.windows(2).map(|pair| pair[1].0 - pair[0].0).collect();
    let first_gap = *gaps.first().expect("invariant: the fixture has frame gaps");
    for gap_frames in &gaps {
        let gap_seconds =
            gap_frames.to_f64().expect("invariant: frame gap fits f64") / f64::from(RATE);
        let detector_frames = gap_seconds / 0.02;
        assert!(
            (detector_frames - detector_frames.round()).abs() <= 1e-6,
            "gap of {gap_seconds} s is not a whole number of detector frames"
        );
    }
    assert!(
        gaps.iter().any(|gap| *gap != first_gap),
        "the track carries a sparse detector frame correction"
    );
    let bpm = 60.0 / 0.5005;
    let extent = marks.last().expect("invariant: the fixture has marks").0 + u64::from(RATE);
    let analysis = publication("steady-lattice-v1", bpm, marks, extent);
    assert_preconditions(&analysis);
    let model = published_grid(&analysis);
    for tempo in local_bpms(&model.as_raw().beats) {
        assert!(
            (tempo - 60.0 / 0.5005).abs() <= LOCAL_BPM_LIMIT,
            "local rate {tempo} left the steady detector-frame track"
        );
    }
    let first = *model
        .as_raw()
        .beats
        .iter()
        .find(|beat| beat.ordinal == 0)
        .expect("invariant: published beat 0");
    let last = *model
        .as_raw()
        .beats
        .iter()
        .find(|beat| beat.ordinal == 96)
        .expect("invariant: published beat 96");
    constant_law(model, first, last);
}

/// Each period sits 0.1875 ms from a whole number of detector frames, but the
/// markers leave every detector-frame phase. The windows disagree by 12 ms and
/// the step keeps its own geometry.
#[kithara::test]
fn a_near_frame_tempo_step_stays_variable() {
    let mut frame = 96_000_u64;
    let marks: Vec<(u64, Option<f32>)> = (0..65_u32)
        .map(|ordinal| {
            let marker = (frame, Some(1.0));
            frame += if ordinal < 32 { 23_991 } else { 24_009 };
            marker
        })
        .collect();
    let extent = frame;
    let analysis = publication("steady-lattice-v1", 120.0, marks, extent);
    for period_frames in [23_991_u64, 24_009] {
        let period_seconds = period_frames
            .to_f64()
            .expect("invariant: period frames fit f64")
            / f64::from(RATE);
        let nearest_seconds = (period_seconds / 0.02).round() * 0.02;
        assert!(
            (period_seconds - nearest_seconds).abs() <= 0.0002,
            "period {period_seconds} s sits more than 0.2 ms from a whole detector-frame count"
        );
    }
    assert_eq!(
        analysis.grid_support().classification(),
        crate::GridSupportClass::NonSteady,
        "a near-frame tempo step stays non-steady"
    );
    assert_variable_source_law(&analysis);
}

/// The published tempo is the period of the longest stretch. The support
/// phase comes from that stretch too, so the supported bounds cover it and
/// the beats that share its lattice within 40 ms.
#[kithara::test]
fn support_takes_its_phase_from_the_stretch_that_supplies_the_period() {
    let mut frame = 96_000_u64;
    let marks: Vec<(u64, Option<f32>)> = (0..161_u32)
        .map(|ordinal| {
            let marker = (frame, Some(1.0));
            frame += if ordinal < 80 { 24_000 } else { 24_028 };
            marker
        })
        .collect();
    let analysis = publication("steady-lattice-v1", 120.0, marks, frame);
    let support = analysis.grid_support();
    let period = support.period_seconds().expect("selected period");
    assert!(
        (period - 24_028.0 / f64::from(RATE)).abs() < 1e-12,
        "the closing stretch supplies the period: {period}"
    );
    let phase = support.phase_seconds().expect("selected phase");
    assert!(
        (phase - 1.953_333_333).abs() <= 1e-9,
        "the phase is the closing stretch's, not the first beat's: {phase}"
    );
    assert_eq!(
        support.supported_bounds(),
        Some(&(384_000..3_938_241)),
        "ordinals 12 to 160 support the selected lattice"
    );
    assert_eq!(support.classification(), crate::GridSupportClass::NonSteady);
}

/// 80 intervals of 24,000 frames, 80 of 24,028, then 80 of 24,000, from frame
/// 96,000. The first seam beat sits on the lattice of the opening stretch.
fn seam_beat_publication() -> TrackAnalysis {
    let mut frame = 96_000_u64;
    let marks: Vec<(u64, Option<f32>)> = (0..241_u32)
        .map(|ordinal| {
            let marker = (frame, Some(1.0));
            frame += if (80..160).contains(&ordinal) {
                24_028
            } else {
                24_000
            };
            marker
        })
        .collect();
    publication("steady-lattice-v1", 120.0, marks, frame)
}

/// Three stretches meet at two seams. The first seam beat lies on the lattice
/// of the opening stretch and on its own. The published times alone cannot say
/// which stretch placed it. The support reads its phase from the first beat of
/// the stretch that supplies the period.
#[kithara::test]
fn a_seam_beat_on_two_lattices_does_not_move_the_support_phase() {
    let analysis = seam_beat_publication();
    let support = analysis.grid_support();
    let period = support.period_seconds().expect("selected period");
    assert!(
        (period - 0.5).abs() < 1e-12,
        "the closing stretch supplies the period: {period}"
    );
    let phase = support.phase_seconds().expect("selected phase");
    assert!(
        (phase - 2.046_666_667).abs() <= 1e-9,
        "the phase is the closing stretch's, not the opening stretch's: {phase}"
    );
    assert_eq!(
        support.supported_bounds(),
        Some(&(2_304_336..5_858_241)),
        "ordinals 92 to 240 support the selected lattice"
    );
    assert_eq!(support.classification(), crate::GridSupportClass::NonSteady);
}

/// The anchor is provenance of the publication. An archive keeps it, so a
/// publication read back reports the same support.
#[kithara::test]
fn an_archive_keeps_the_anchor_and_the_support_it_selects() {
    let analysis = seam_beat_publication();
    let anchor = |doc: &TrackAnalysis| {
        doc.beat()
            .and_then(BeatSnapshot::evidence)
            .and_then(crate::artifact::BeatEvidence::anchor)
    };
    assert_eq!(
        anchor(&analysis),
        Some(160),
        "the closing stretch starts at ordinal 160"
    );
    let mut bytes = Vec::new();
    analysis
        .write_to(&mut bytes)
        .expect("the publication encodes");
    let decoded = TrackAnalysis::try_from(bytes.as_slice()).expect("the publication decodes");
    assert_eq!(anchor(&decoded), Some(160));
    assert_eq!(decoded.grid(), analysis.grid());
    assert_eq!(decoded.grid_support(), analysis.grid_support());
}
