use std::num::{NonZeroU16, NonZeroU32, NonZeroU64};

use kithara_beat::{BeatGridModel, GridBeat};
use kithara_platform::time::Duration;
use kithara_signal::{ChannelLayout, SessionFrame};
use kithara_sync::{
    PhaseError, SessionBeat, SourceGrid, SpeedCurve, Tempo, TempoStep, TempoTrajectory,
    phase_error, speed_curve,
};
use kithara_test_utils::kithara;
use num_traits::ToPrimitive;

use crate::{
    AnalysisFile, AnalysisFileSpec, AnalysisFingerprint, AnalysisProgress, BeatArtifact,
    BeatGridState, BeatGridUnavailable, BeatSnapshot, BeatState, BlobError, EnergyMap,
    GRID_SCHEMA_VERSION, RawBeatGrid, TrackAnalysis,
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
/// contract.
///
/// No detector, audio, or model runs. Provenance: token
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

fn quantized_at(seconds: f64) -> u64 {
    let quantized = (seconds * DETECTOR_FPS).round() / DETECTOR_FPS;
    (quantized * f64::from(RATE))
        .round()
        .to_u64()
        .expect("invariant: quantized marker is a source frame")
}

fn complete_grid(analysis: &TrackAnalysis, model: &BeatGridModel) -> SourceGrid {
    SourceGrid::new(model.geometry(), rate(), analysis.extent(), true)
        .expect("complete source grid")
}

fn publication_at(
    bpm: f64,
    marks: Vec<(u64, Option<f32>)>,
    extent: u64,
    origin: Duration,
) -> TrackAnalysis {
    TrackAnalysis::builder()
        .token("steady-lattice-v1".into())
        .revision(11)
        .source_sample_rate(rate())
        .media_origin(origin)
        .extent(extent)
        .coverage(std::iter::once(0..extent).collect())
        .settled(true)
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

fn flat_speed(curve: &SpeedCurve) -> f64 {
    match curve {
        SpeedCurve::Constant(speed) => f64::from(*speed),
        SpeedCurve::Approach(law) => {
            assert_eq!(law.time_constant(), 0.0, "one constant analytic law");
            assert_eq!(law.initial(), law.target());
            law.target()
        }
        other => panic!("steady lattice must use one constant source advance, got {other:?}"),
    }
}

fn remaining_horizon(source: &SourceGrid, cue: Duration, extent: u64) -> (u64, f64, f64) {
    let cue_seconds = cue.as_secs_f64();
    let cue_bpm = source
        .bpm_at_frame(cue_seconds * f64::from(RATE))
        .expect("source tempo at the cue");
    let speed = (HOST_BPM / 60.0) * (60.0 / cue_bpm);
    let end_seconds = extent.to_f64().expect("invariant: extent fits f64") / f64::from(RATE);
    let output_seconds = ((end_seconds - cue_seconds) / speed).max(0.0);
    let horizon = (output_seconds * f64::from(RATE))
        .floor()
        .to_u64()
        .expect("invariant: remaining horizon is a frame count")
        .max(1);
    (horizon, speed, cue_bpm)
}

fn assert_phase_limit(
    host: &TempoTrajectory,
    source: &SourceGrid,
    position: Duration,
    frame: SessionFrame,
) {
    let error = phase_error(host, source, position, frame).expect("phase oracle");
    assert!(
        wrapped_phase(error).abs() <= PHASE_LIMIT_BEATS,
        "phase drifted by {} beats",
        wrapped_phase(error)
    );
}

fn session_at(frames: u64) -> SessionFrame {
    SessionFrame::new(i64::try_from(frames).expect("invariant: session frame fits i64"))
}

fn session_after(start_frames: i64, elapsed: u64) -> SessionFrame {
    let offset = i64::try_from(elapsed).expect("invariant: elapsed frames fit i64");
    SessionFrame::new(
        start_frames
            .checked_add(offset)
            .expect("invariant: session frame fits i64"),
    )
}

fn position_after(cue: Duration, speed: f64, frames: u64) -> Duration {
    let advanced = frames.to_f64().expect("invariant: frame count fits f64") / f64::from(RATE);
    media_duration(cue.as_secs_f64() + speed * advanced)
}

fn complete_constant_speed(
    analysis: &TrackAnalysis,
    model: &BeatGridModel,
    first: GridBeat,
    last: GridBeat,
) -> f64 {
    let source = complete_grid(analysis, model);
    let host = host();
    let cue = media_duration(first.at);
    let span_beats = (last.ordinal - first.ordinal)
        .to_f64()
        .expect("invariant: ordinal span fits f64");
    let output_seconds = span_beats / (HOST_BPM / 60.0);
    let horizon = (output_seconds * f64::from(RATE))
        .round()
        .to_u64()
        .expect("invariant: full-span horizon is a frame count");
    let (curve, _) = speed_curve(&host, &source, cue, SessionFrame::new(0), None, horizon)
        .expect("complete constant law");
    flat_speed(&curve)
}

fn assert_complete_cue(
    host: &TempoTrajectory,
    source: &SourceGrid,
    cue: Duration,
    (first, last): (GridBeat, GridBeat),
    extent: u64,
) {
    let listed_first = media_duration(first.at);
    let listed_last = media_duration(last.at);
    let (horizon, speed, cue_bpm) = remaining_horizon(source, cue, extent);
    let lead_frames = if cue < listed_first {
        ((first.at - cue.as_secs_f64()) / speed * f64::from(RATE))
            .round()
            .to_u64()
            .expect("invariant: lead-in frames fit u64")
    } else {
        0
    };
    let anchor_host_frames = i64::from(RATE) * 2;
    let start_frames = anchor_host_frames
        .checked_sub(i64::try_from(lead_frames).expect("invariant: lead-in frames fit i64"))
        .expect("invariant: aligned start frame fits i64");
    assert!(
        start_frames >= 0,
        "aligned lead-in start stays non-negative"
    );
    let start = SessionFrame::new(start_frames);
    let (curve, _) =
        speed_curve(host, source, cue, start, None, horizon).expect("full-span speed curve");
    let got = flat_speed(&curve);
    let expected = (HOST_BPM / 60.0) * (60.0 / cue_bpm);
    assert!(
        (got - expected).abs() < 1e-12,
        "constant speed {got} missed host/source ratio {expected}"
    );
    assert!((got - speed).abs() < 1e-12);
    if cue >= listed_first {
        assert_phase_limit(host, source, cue, start);
    } else {
        assert_phase_limit(
            host,
            source,
            listed_first,
            session_after(start_frames, lead_frames),
        );
    }
    let step_frames = u64::from(RATE) * 8;
    let mut frames = step_frames;
    while frames < horizon {
        let position = position_after(cue, speed, frames);
        if position >= listed_first && position <= listed_last {
            assert_phase_limit(host, source, position, session_after(start_frames, frames));
        }
        frames = frames
            .checked_add(step_frames)
            .expect("invariant: phase step fits u64");
    }
    let end_frames = horizon - 1;
    let end_position = position_after(cue, speed, end_frames);
    if end_position > listed_last {
        let last_frames = ((listed_last.as_secs_f64() - cue.as_secs_f64()) / speed
            * f64::from(RATE))
        .round()
        .to_u64()
        .expect("invariant: last-beat frames fit u64");
        assert_phase_limit(
            host,
            source,
            listed_last,
            session_after(start_frames, last_frames),
        );
    } else {
        let sample = if end_position < listed_first {
            listed_first
        } else {
            end_position
        };
        assert_phase_limit(
            host,
            source,
            sample,
            session_after(start_frames, end_frames),
        );
    }
}

#[kithara::test]
fn complete_source_grid_preserves_constant_law_and_phase_from_lead_in_to_tail() {
    let analysis = publication(
        "steady-lattice-v1",
        STEADY_BPM,
        quantized_marks(BEAT_COUNT, Some(1.0)),
        quantized_extent(BEAT_COUNT),
    );
    assert_preconditions(&analysis);
    assert_eq!(
        analysis.grid_support().classification(),
        crate::GridSupportClass::Steady
    );
    let model = published_grid(&analysis);
    let beats = &model.as_raw().beats;
    let first = beats[0];
    let last = *beats.last().expect("fitted beats");
    assert!(first.ordinal < 0, "the fixture states an intro");
    assert!(
        last.ordinal >= i64::from(BEAT_COUNT),
        "the fixture states an outro"
    );
    let measured_first = *beats
        .iter()
        .find(|beat| beat.ordinal == 0)
        .expect("invariant: published beat 0");
    let confidences = analysis
        .beat()
        .expect("beat snapshot")
        .artifact()
        .beat_confidence();
    assert_eq!(
        confidences.len(),
        usize::try_from(BEAT_COUNT).expect("count fits usize")
    );
    assert!(
        confidences.iter().all(|confidence| {
            confidence.is_some_and(|value| (value - 1.0).abs() <= f32::EPSILON)
        }),
        "confidence stays on the measured observations"
    );
    let source = complete_grid(&analysis, model);
    let host = host();
    let extent = analysis.extent().expect("invariant: fixture extent");
    for cue in [
        Duration::ZERO,
        media_duration(first.at),
        media_duration(measured_first.at),
    ] {
        assert_complete_cue(&host, &source, cue, (first, last), extent);
    }
}

#[kithara::test]
fn long_quantized_127_14_source_avoids_floating_accumulation_drift() {
    const LONG_BEATS: u32 = 1_024;
    let analysis = publication(
        "steady-lattice-v1",
        STEADY_BPM,
        quantized_marks(LONG_BEATS, Some(0.95)),
        quantized_extent(LONG_BEATS),
    );
    assert_preconditions(&analysis);
    let support = analysis.grid_support();
    assert_eq!(support.classification(), crate::GridSupportClass::Steady);
    assert!(support.max_residual_seconds().expect("measured residual") <= ONSET_LIMIT_SECONDS);
    assert!(
        support
            .median_window_drift_seconds()
            .expect("measured median drift")
            <= 0.010
    );
    let model = published_grid(&analysis);
    let period = 60.0 / model.as_raw().bpm;
    let beats = &model.as_raw().beats;
    for pair in beats.windows(2) {
        let ordinals = (pair[1].ordinal - pair[0].ordinal)
            .to_f64()
            .expect("invariant: ordinal span fits f64");
        assert!(
            (pair[1].at - pair[0].at - ordinals * period).abs() <= LATTICE_STEP_SECONDS,
            "adjacent beats left the fitted period"
        );
    }
    let source = complete_grid(&analysis, model);
    let true_period = 60.0 / STEADY_BPM;
    for ordinal in 0..LONG_BEATS {
        let fitted = source
            .frame_at_beat(f64::from(ordinal))
            .expect("fitted lattice predicts the true onset")
            / f64::from(RATE);
        let error = (fitted - true_onset_seconds(ordinal)).abs();
        assert!(
            error <= ONSET_LIMIT_SECONDS,
            "true onset {ordinal} missed by {error} s"
        );
        if ordinal + 1 < LONG_BEATS {
            let midpoint = source
                .frame_at_beat(f64::from(ordinal) + 0.5)
                .expect("fitted lattice predicts the off-beat midpoint")
                / f64::from(RATE);
            let mid_error = (midpoint - (true_onset_seconds(ordinal) + 0.5 * true_period)).abs();
            assert!(
                mid_error <= ONSET_LIMIT_SECONDS,
                "off-beat midpoint after {ordinal} missed by {mid_error} s"
            );
        }
    }
    let first = *beats
        .iter()
        .find(|beat| beat.ordinal == 0)
        .expect("invariant: published beat 0");
    let last = *beats
        .iter()
        .find(|beat| beat.ordinal == i64::from(LONG_BEATS - 1))
        .expect("invariant: published last measured beat");
    let host = host();
    let cue = media_duration(first.at);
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
    let speed = flat_speed(&curve);
    let cue_bpm = source
        .bpm_at_frame(first.at * f64::from(RATE))
        .expect("source tempo at the cue");
    let expected = (HOST_BPM / 60.0) * (60.0 / cue_bpm);
    assert!(
        (speed - expected).abs() < 1e-12,
        "constant speed {speed} missed host/source ratio {expected}"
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
    let end_session = session_at(horizon - 1);
    let consumed = speed * (output_seconds - 1.0 / f64::from(RATE));
    let end_position = media_duration(first.at + consumed);
    assert_phase_limit(&host, &source, end_position, end_session);
}

#[kithara::test]
fn quantized_127_14_tempo_drift_beyond_ten_ms_median_stays_nonsteady_and_piecewise() {
    const HALF: u32 = 48;
    const TOTAL: u32 = 96;
    const SLOW_BPM: f64 = 123.5;
    let marks: Vec<(u64, Option<f32>)> = (0..TOTAL)
        .map(|ordinal| {
            let seconds = if ordinal < HALF {
                true_onset_seconds(ordinal)
            } else {
                true_onset_seconds(HALF - 1) + f64::from(ordinal - (HALF - 1)) * 60.0 / SLOW_BPM
            };
            (quantized_at(seconds), Some(1.0))
        })
        .collect();
    let extent = marks.last().expect("marks").0 + u64::from(RATE);
    let analysis = publication("steady-lattice-v1", STEADY_BPM, marks, extent);
    assert_preconditions(&analysis);
    let support = analysis.grid_support();
    assert_eq!(support.classification(), crate::GridSupportClass::NonSteady);
    assert!(support.median_window_drift_seconds().expect("median drift") > 0.010);
    assert!(support.max_window_drift_seconds().expect("max drift") > 0.010);
    assert!(support.max_residual_seconds().is_some());
    assert!(support.supported_bounds().is_some());
    let model = published_grid(&analysis);
    let source = complete_grid(&analysis, model);
    let host = host();
    let first = model.as_raw().beats[0];
    let last = *model.as_raw().beats.last().expect("fitted beats");
    let span_beats = (last.ordinal - first.ordinal)
        .to_f64()
        .expect("invariant: ordinal span fits f64");
    let output_seconds = span_beats / (HOST_BPM / 60.0);
    let horizon = (output_seconds * f64::from(RATE))
        .round()
        .to_u64()
        .expect("invariant: full-span horizon is a frame count");
    let (curve, _) = speed_curve(
        &host,
        &source,
        media_duration(first.at),
        SessionFrame::new(0),
        None,
        horizon,
    )
    .expect("piecewise speed curve");
    assert!(
        matches!(curve, SpeedCurve::ApproachSteps(_)),
        "a tempo change must keep a piecewise source law, got {curve:?}"
    );
}

#[kithara::test]
fn exact_opening_tempo_departure_at_shared_seam_retains_both_lattices() {
    for (opening_frames, closing_frames, opening_bpm, closing_bpm) in [
        (24_000_u64, 30_000_u64, 120.0_f64, 96.0_f64),
        (19_200, 48_000, 150.0, 60.0),
        (12_000, 48_000, 240.0, 60.0),
        (30_000, 22_500, 96.0, 128.0),
        (30_000, 18_000, 96.0, 160.0),
        (45_000, 19_200, 64.0, 150.0),
        (28_800, 19_200, 100.0, 150.0),
        (48_000, 19_200, 60.0, 150.0),
        (12_000, 24_000, 240.0, 120.0),
    ] {
        for seam_ordinal in [40_u32, 39] {
            for omit_seam in [false, true] {
                let mut frame = 7_200_u64;
                let mut marks = Vec::new();
                let mut expected = Vec::new();
                let mut seam_seconds = 0.0;
                for ordinal in 0..=120_u32 {
                    let at = frame.to_f64().expect("invariant: frame fits f64") / f64::from(RATE);
                    if ordinal == seam_ordinal {
                        seam_seconds = at;
                    }
                    expected.push((i64::from(ordinal), at));
                    if !(omit_seam && ordinal == seam_ordinal) {
                        marks.push((frame, Some(1.0)));
                    }
                    frame += if ordinal < seam_ordinal {
                        opening_frames
                    } else {
                        closing_frames
                    };
                }
                let observed_count = marks.len();
                let extent = marks.last().expect("marks").0 + 1;
                let analysis = publication("steady-lattice-v1", closing_bpm, marks, extent);
                assert_preconditions(&analysis);
                let confidences = analysis
                    .beat()
                    .expect("beat snapshot")
                    .artifact()
                    .beat_confidence();
                assert_eq!(confidences.len(), observed_count);
                assert!(confidences.iter().all(Option::is_some));
                let support = analysis.grid_support();
                assert_eq!(support.observed_beats(), observed_count);
                assert_eq!(support.classification(), crate::GridSupportClass::NonSteady);
                let model = published_grid(&analysis);
                let beats = &model.as_raw().beats;
                assert_eq!(
                    beats.len(),
                    expected.len(),
                    "{opening_bpm}->{closing_bpm} seam {seam_ordinal} omit={omit_seam} count"
                );
                for (got, (want_ordinal, want_at)) in beats.iter().zip(expected.iter()) {
                    assert_eq!(
                        got.ordinal, *want_ordinal,
                        "{opening_bpm}->{closing_bpm} seam {seam_ordinal} omit={omit_seam} ordinal"
                    );
                    assert!(
                        (got.at - want_at).abs() <= LATTICE_STEP_SECONDS,
                        "{opening_bpm}->{closing_bpm} seam {seam_ordinal} omit={omit_seam} time {} vs {}",
                        got.at,
                        want_at
                    );
                }
                let seam_index = usize::try_from(seam_ordinal).expect("seam fits usize");
                let tempos = local_bpms(beats);
                for &bpm in &tempos[..seam_index] {
                    assert!(
                        (bpm - opening_bpm).abs() < 0.1,
                        "{opening_bpm}->{closing_bpm} opening interval got {bpm} BPM"
                    );
                }
                for &bpm in &tempos[seam_index..] {
                    assert!(
                        (bpm - closing_bpm).abs() < 0.1,
                        "{opening_bpm}->{closing_bpm} closing interval got {bpm} BPM"
                    );
                }
                let source = complete_grid(&analysis, model);
                let mapped_seam = source
                    .frame_at_beat(f64::from(seam_ordinal))
                    .expect("source frame at seam ordinal")
                    / f64::from(RATE);
                assert!(
                    (mapped_seam - seam_seconds).abs() <= LATTICE_STEP_SECONDS,
                    "{opening_bpm}->{closing_bpm} seam {seam_ordinal} omit={omit_seam} mapped {mapped_seam} vs {seam_seconds}"
                );
                let before_seam_frame = (seam_seconds - 0.5 * 30.0 / opening_bpm) * f64::from(RATE);
                let after_seam_frame = (seam_seconds + 0.5 * 30.0 / closing_bpm) * f64::from(RATE);
                let before_bpm = source
                    .bpm_at_frame(before_seam_frame)
                    .expect("tempo before seam");
                let after_bpm = source
                    .bpm_at_frame(after_seam_frame)
                    .expect("tempo after seam");
                assert!(
                    (before_bpm - opening_bpm).abs() < 0.1,
                    "{opening_bpm}->{closing_bpm} before seam got {before_bpm} BPM"
                );
                assert!(
                    (after_bpm - closing_bpm).abs() < 0.1,
                    "{opening_bpm}->{closing_bpm} after seam got {after_bpm} BPM"
                );
                let first = beats[0];
                let last = *beats.last().expect("fitted beats");
                let span_beats = (last.ordinal - first.ordinal)
                    .to_f64()
                    .expect("invariant: ordinal span fits f64");
                let horizon = (span_beats / (HOST_BPM / 60.0) * f64::from(RATE))
                    .round()
                    .to_u64()
                    .expect("invariant: full-span horizon is a frame count");
                let (curve, _) = speed_curve(
                    &host(),
                    &source,
                    media_duration(first.at),
                    SessionFrame::new(0),
                    None,
                    horizon,
                )
                .expect("piecewise speed curve");
                assert!(
                    matches!(curve, SpeedCurve::ApproachSteps(_)),
                    "{opening_bpm}->{closing_bpm} seam {seam_ordinal} omit={omit_seam} got {curve:?}"
                );
                if omit_seam {
                    let mut encoded = Vec::new();
                    analysis
                        .write_to(&mut encoded)
                        .expect("omitted-seam publication encodes");
                    let decoded = TrackAnalysis::try_from(encoded.as_slice())
                        .expect("omitted-seam publication decodes");
                    assert_eq!(decoded.grid(), analysis.grid());
                    assert_eq!(decoded.grid_support(), support);
                }
            }
        }
    }
}

#[kithara::test]
fn omitted_beat_adjacent_to_measured_seam_preserves_closing_ordinals_and_lattice() {
    for (opening_frames, closing_frames, opening_bpm, closing_bpm) in [
        (30_000_u64, 18_000_u64, 96.0_f64, 160.0_f64),
        (30_240, 14_400, 95.238_095_238_095_24, 200.0),
        (28_800, 19_200, 100.0, 150.0),
        (19_200, 48_000, 150.0, 60.0),
    ] {
        for omitted_ordinal in [39_u32, 41] {
            let mut frame = 7_200_u64;
            let mut marks = Vec::new();
            let mut expected = Vec::new();
            let mut seam_seconds = 0.0;
            let mut omitted_frame = 0_u64;
            for ordinal in 0..=120_u32 {
                let at = frame.to_f64().expect("invariant: frame fits f64") / f64::from(RATE);
                if ordinal == 40 {
                    seam_seconds = at;
                }
                if ordinal == omitted_ordinal {
                    omitted_frame = frame;
                } else {
                    marks.push((frame, Some(1.0)));
                    expected.push((i64::from(ordinal), at));
                }
                frame += if ordinal < 40 {
                    opening_frames
                } else {
                    closing_frames
                };
            }
            let extent = marks.last().expect("marks").0 + 1;
            for unanalysed in [
                Vec::new(),
                std::iter::once(omitted_frame..omitted_frame + 1).collect(),
            ] {
                let analysis = TrackAnalysis::builder()
                    .token("steady-lattice-v1".into())
                    .revision(11)
                    .source_sample_rate(rate())
                    .media_origin(Duration::ZERO)
                    .extent(extent)
                    .coverage(std::iter::once(0..extent).collect())
                    .settled(true)
                    .fingerprint(
                        AnalysisFingerprint::builder()
                            .beat("steady-lattice-fixture:v1")
                            .build(),
                    )
                    .beat(BeatSnapshot::new(
                        BeatArtifact::new(closing_bpm, marks.clone(), Vec::new()),
                        BeatState::Final,
                        unanalysed,
                    ))
                    .build();
                assert_preconditions(&analysis);
                let snapshot = analysis.beat().expect("beat snapshot");
                assert_eq!(snapshot.artifact().beat_confidence().len(), 120);
                assert!(
                    snapshot
                        .artifact()
                        .beat_confidence()
                        .iter()
                        .all(Option::is_some)
                );
                assert!(
                    snapshot
                        .evidence()
                        .is_none_or(|ev| ev.inferred_seams().is_empty())
                );
                let model = published_grid(&analysis);
                let beats = &model.as_raw().beats;
                assert_eq!(beats.len(), expected.len());
                for (got, (want_ordinal, want_at)) in beats.iter().zip(expected.iter()) {
                    assert_eq!(got.ordinal, *want_ordinal);
                    assert!((got.at - want_at).abs() <= LATTICE_STEP_SECONDS);
                }
                let seam_index = beats.partition_point(|beat| beat.ordinal < 40);
                assert_eq!(beats[seam_index].ordinal, 40);
                let tempos = local_bpms(beats);
                for &bpm in &tempos[..seam_index] {
                    assert!((bpm - opening_bpm).abs() < 0.1);
                }
                for &bpm in &tempos[seam_index..] {
                    assert!((bpm - closing_bpm).abs() < 0.1);
                }
                let source = complete_grid(&analysis, model);
                let mapped_seam = source
                    .frame_at_beat(40.0)
                    .expect("source frame at measured seam")
                    / f64::from(RATE);
                assert!((mapped_seam - seam_seconds).abs() <= LATTICE_STEP_SECONDS);
                let omitted_seconds =
                    omitted_frame.to_f64().expect("invariant: frame fits f64") / f64::from(RATE);
                let mapped_omitted = source
                    .frame_at_beat(f64::from(omitted_ordinal))
                    .expect("source frame at omitted ordinal")
                    / f64::from(RATE);
                assert!((mapped_omitted - omitted_seconds).abs() <= LATTICE_STEP_SECONDS);
            }
        }
    }
}

#[kithara::test]
fn inferred_seam_stops_at_unanalysed_hole_missing_coverage_and_unknown_extent() {
    let mut frame = 7_200_u64;
    let mut marks = Vec::new();
    let mut seam_frame = 0_u64;
    for ordinal in 0..=120_u32 {
        if ordinal == 39 {
            seam_frame = frame;
        } else {
            marks.push((frame, Some(1.0)));
        }
        frame += if ordinal < 39 { 19_200 } else { 48_000 };
    }
    let extent = marks.last().expect("marks").0 + 1;
    let full_coverage: crate::RangeSet<u64> = std::iter::once(0..extent).collect();
    let split_coverage: crate::RangeSet<u64> = [0..seam_frame, seam_frame + 1..extent]
        .into_iter()
        .collect();
    for (label, maybe_extent, coverage, unanalysed, settled) in [
        (
            "unanalysed hole",
            Some(extent),
            full_coverage.clone(),
            std::iter::once(seam_frame..seam_frame + 1).collect(),
            true,
        ),
        (
            "missing coverage",
            Some(extent),
            split_coverage,
            Vec::new(),
            false,
        ),
        ("unknown extent", None, full_coverage, Vec::new(), false),
    ] {
        let state = if settled {
            BeatState::Final
        } else {
            BeatState::Provisional
        };
        let analysis = TrackAnalysis::builder()
            .token("steady-lattice-v1".into())
            .revision(11)
            .source_sample_rate(rate())
            .media_origin(Duration::ZERO)
            .maybe_extent(maybe_extent)
            .coverage(coverage)
            .settled(settled)
            .fingerprint(
                AnalysisFingerprint::builder()
                    .beat("steady-lattice-fixture:v1")
                    .build(),
            )
            .beat(BeatSnapshot::new(
                BeatArtifact::new(60.0, marks.clone(), Vec::new()),
                state,
                unanalysed,
            ))
            .build();
        let model = published_grid(&analysis);
        let beats = &model.as_raw().beats;
        assert_eq!(beats.len(), 120, "{label} must omit synthetic ordinal 39");
        assert!(
            beats.iter().all(|beat| beat.ordinal != 39),
            "{label} published synthetic ordinal 39"
        );
        let tempos = local_bpms(beats);
        assert!(
            (tempos[0] - 150.0).abs() < 0.1,
            "{label} opening got {}",
            tempos[0]
        );
        let closing = *tempos.last().expect("closing tempo");
        assert!(
            (closing - 60.0).abs() < 0.1,
            "{label} closing got {closing}"
        );
    }
}

#[kithara::test]
fn steady_127_14_publication_round_trips_through_analysis_file_with_constant_law() {
    let analysis = publication(
        "steady-lattice-v1",
        STEADY_BPM,
        quantized_marks(BEAT_COUNT, Some(1.0)),
        quantized_extent(BEAT_COUNT),
    );
    assert_preconditions(&analysis);
    let mut bytes = Vec::new();
    analysis
        .write_to(&mut bytes)
        .expect("the publication encodes");
    let decoded = TrackAnalysis::try_from(bytes.as_slice()).expect("the publication decodes");
    let progress = AnalysisProgress::try_from(analysis.clone()).expect("a settled publication");
    let spec = AnalysisFileSpec::for_analysis(
        &analysis,
        NonZeroU64::new(u64::from(RATE)).expect("invariant: chunk frames are nonzero"),
    )
    .expect("analysis file spec");
    let update = AnalysisFile::create(&spec, &progress).expect("analysis file encodes");
    let mut archived = Vec::new();
    crate::archive::tests::apply(&mut archived, &update);
    let stored =
        AnalysisFile::parse(&archived, analysis.fingerprint()).expect("analysis file decodes");
    for restored in [&decoded, stored.latest().analysis()] {
        assert_eq!(
            restored.grid_support().classification(),
            crate::GridSupportClass::Steady
        );
        let want = analysis.grid_support();
        let got = restored.grid_support();
        assert_eq!(got.period_seconds(), want.period_seconds());
        assert_eq!(got.phase_seconds(), want.phase_seconds());
        assert_eq!(got.max_residual_seconds(), want.max_residual_seconds());
        assert_eq!(got.rms_residual_seconds(), want.rms_residual_seconds());
        assert_eq!(got.supported_bounds(), want.supported_bounds());
        assert_eq!(
            got.median_window_drift_seconds(),
            want.median_window_drift_seconds()
        );
        assert_eq!(
            got.max_window_drift_seconds(),
            want.max_window_drift_seconds()
        );
        assert_eq!(
            restored
                .beat()
                .expect("beat snapshot")
                .artifact()
                .beat_confidence(),
            analysis
                .beat()
                .expect("beat snapshot")
                .artifact()
                .beat_confidence()
        );
        assert_eq!(restored.grid(), analysis.grid());
        let model = published_grid(&analysis);
        let restored_model = published_grid(restored);
        let (first, last) = measured_span(model);
        let want_speed = complete_constant_speed(&analysis, model, first, last);
        let got_speed = complete_constant_speed(restored, restored_model, first, last);
        assert!((got_speed - want_speed).abs() < 1e-12);
    }
}

#[kithara::test]
fn invalid_tempo_and_extent_reject_projection_and_short_runs_stay_insufficient() {
    let marks = quantized_marks(BEAT_COUNT, Some(1.0));
    let extent = quantized_extent(BEAT_COUNT);
    for bpm in [0.0, -127.14] {
        let analysis = publication("steady-lattice-v1", bpm, marks.clone(), extent);
        assert!(analysis.grid().is_none());
        assert_eq!(
            BeatGridModel::try_from(&analysis),
            Err(BeatGridUnavailable::Tempo { bpm })
        );
    }
    let nan = publication("steady-lattice-v1", f64::NAN, marks.clone(), extent);
    assert!(nan.grid().is_none());
    assert!(matches!(
        BeatGridModel::try_from(&nan),
        Err(BeatGridUnavailable::Tempo { bpm }) if bpm.is_nan()
    ));
    let short_extent = publication_at(STEADY_BPM, marks, 48_000, Duration::from_secs(2));
    assert!(short_extent.grid().is_none());
    assert_eq!(
        BeatGridModel::try_from(&short_extent),
        Err(BeatGridUnavailable::MediaExtent {
            origin: 96_000,
            end: 48_000,
        })
    );
    let short = publication(
        "steady-lattice-v1",
        STEADY_BPM,
        quantized_marks(24, Some(1.0)),
        quantized_extent(24),
    );
    assert!(short.grid().is_some());
    assert_eq!(
        short.grid_support().classification(),
        crate::GridSupportClass::Insufficient
    );
    assert!(short.grid_support().median_window_drift_seconds().is_none());
}

#[kithara::test]
fn inferred_seam_preserves_synthetic_provenance_across_meter_support_and_archive() {
    let mut frame = 7_200_u64;
    let mut marks = Vec::new();
    let mut downbeats = Vec::new();
    let mut seam_frame = 0_u64;
    for ordinal in 0..=120_u32 {
        if ordinal == 40 {
            seam_frame = frame;
        } else {
            marks.push((frame, Some(1.0)));
            if ordinal % 4 == 0 {
                downbeats.push((frame, Some(1.0)));
            }
        }
        frame += if ordinal < 40 { 24_000 } else { 30_000 };
    }
    let extent = marks.last().expect("marks").0 + 1;
    let coverage: crate::RangeSet<u64> = std::iter::once(0..extent).collect();
    let step = NonZeroU32::new(1_200).expect("invariant: step is nonzero");
    let bin_count = usize::try_from(extent.div_ceil(u64::from(step.get()))).expect("bins fit");
    let energy = EnergyMap::new(
        rate(),
        Some(ChannelLayout::STEREO),
        4,
        step,
        -72.0..0.0,
        vec![[255, 255, 0, 0, 0, 0]; bin_count],
        coverage.clone(),
    )
    .expect("energy map");
    let fingerprint = AnalysisFingerprint::builder()
        .beat("steady-lattice-fixture:v1")
        .energy("steady-lattice-energy:v1")
        .build();
    let analysis = TrackAnalysis::builder()
        .token("steady-lattice-v1".into())
        .revision(11)
        .source_sample_rate(rate())
        .media_origin(Duration::ZERO)
        .extent(extent)
        .coverage(coverage.clone())
        .settled(true)
        .fingerprint(fingerprint)
        .energy(energy)
        .beat(BeatSnapshot::new(
            BeatArtifact::new(96.0, marks, downbeats),
            BeatState::Final,
            Vec::new(),
        ))
        .build();

    let model = published_grid(&analysis);
    let meter = model.as_raw().meter.expect("confirmed 4/4 meter");
    assert_eq!(meter.beats_per_bar.get(), 4);
    assert_eq!(meter.origin_beat_ordinal.rem_euclid(4), 0);
    assert!(
        model
            .geometry()
            .downbeats()
            .iter()
            .any(|beat| beat.ordinal == 40)
    );

    let evidence = analysis
        .beat()
        .and_then(BeatSnapshot::evidence)
        .expect("inferred seam evidence");
    assert_eq!(
        evidence.inferred_seams(),
        &[crate::artifact::InferredSeam::new(40)]
    );
    assert!(evidence.is_extrapolated(40));
    assert!(!evidence.is_extrapolated(36));
    assert!(!evidence.is_extrapolated(44));

    let (rev, bars) = analysis.bass_per_bar(-36.0).expect("confirmed bass bars");
    assert_eq!(rev, analysis.revision());
    assert_eq!(bars.len(), 28);
    assert!(
        bars.iter()
            .any(|(range, occ)| *range == (775_200..871_200) && *occ == Some(1.0))
    );
    assert!(
        bars.iter()
            .any(|(range, occ)| *range == (1_087_200..1_207_200) && *occ == Some(1.0))
    );
    assert!(
        bars.iter()
            .all(|(range, _)| range.end <= 871_200 || range.start >= 1_087_200)
    );

    let build_seam_probe = |probe_evidence: Option<crate::artifact::BeatEvidence>| {
        let mut snapshot = BeatSnapshot::new(
            BeatArtifact::new(96.0, vec![(seam_frame, Some(1.0))], Vec::new()),
            BeatState::Final,
            Vec::new(),
        );
        snapshot.set_evidence(probe_evidence);
        TrackAnalysis::builder()
            .token("steady-lattice-v1".into())
            .revision(11)
            .source_sample_rate(rate())
            .media_origin(Duration::ZERO)
            .extent(extent)
            .coverage(coverage.clone())
            .settled(true)
            .fingerprint(
                AnalysisFingerprint::builder()
                    .beat("steady-lattice-fixture:v1")
                    .build(),
            )
            .grid(model.clone())
            .beat(snapshot)
            .build_snapshot()
    };
    assert_eq!(
        build_seam_probe(None).grid_support().inlier_beats(),
        Some(1)
    );
    let synthetic_probe = build_seam_probe(Some(evidence.clone()));
    assert_eq!(synthetic_probe.grid_support().inlier_beats(), Some(0));
    assert_eq!(synthetic_probe.grid_support().coherence(), Some(0.0));

    let mut bytes = Vec::new();
    analysis.write_to(&mut bytes).expect("publication encodes");
    let decoded = TrackAnalysis::try_from(bytes.as_slice()).expect("publication decodes");
    let progress = AnalysisProgress::try_from(analysis.clone()).expect("settled publication");
    let spec = AnalysisFileSpec::for_analysis(
        &analysis,
        NonZeroU64::new(u64::from(RATE)).expect("invariant: chunk frames are nonzero"),
    )
    .expect("analysis file spec");
    let update = AnalysisFile::create(&spec, &progress).expect("analysis file encodes");
    let mut archived = Vec::new();
    crate::archive::tests::apply(&mut archived, &update);
    let stored =
        AnalysisFile::parse(&archived, analysis.fingerprint()).expect("analysis file decodes");
    for restored in [&decoded, stored.latest().analysis()] {
        assert_eq!(restored.grid(), analysis.grid());
        assert_eq!(
            restored.beat().and_then(BeatSnapshot::evidence),
            Some(evidence)
        );
        assert_eq!(restored.bass_per_bar(-36.0), Some((rev, bars.clone())));
        assert_eq!(restored.grid_support(), analysis.grid_support());
    }

    let seam = crate::artifact::InferredSeam::new;
    for bad_evidence in [
        crate::artifact::BeatEvidence::new(Vec::new(), None, Some(41))
            .with_inferred_seams(vec![seam(0)]),
        crate::artifact::BeatEvidence::new(Vec::new(), None, Some(41))
            .with_inferred_seams(vec![seam(120)]),
        crate::artifact::BeatEvidence::new(Vec::new(), None, Some(41))
            .with_inferred_seams(vec![seam(500)]),
        crate::artifact::BeatEvidence::new(Vec::new(), None, Some(42))
            .with_inferred_seams(vec![seam(40), seam(41)]),
        crate::artifact::BeatEvidence::new(Vec::new(), None, Some(40))
            .with_inferred_seams(vec![seam(40)]),
        crate::artifact::BeatEvidence::new(std::iter::once(0..40).collect(), None, Some(41))
            .with_inferred_seams(vec![seam(40)]),
    ] {
        let mut corrupt_bytes = Vec::new();
        assert!(matches!(
            build_seam_probe(Some(bad_evidence)).write_to(&mut corrupt_bytes),
            Err(BlobError::Corrupt)
        ));
    }
}
