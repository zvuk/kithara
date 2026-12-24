//! Immutable analytical fixtures, authored for the support contract (no detector
//! or external audio/model). Source axis: 48 kHz raw frames, media zero at frame
//! 48,000, token fixture-v1, revision 9, fingerprint support-fixture:v1. Markers
//! lie on a 120 BPM lattice unless a test explicitly changes their positions.
//! Coverage is half-open; observed hull/spans include the final marker frame.
//! Inliers use the owner's existing tolerance in seconds, never confidence.

use std::{num::NonZeroU32, ops::Range};

use kithara_platform::time::Duration;
use kithara_test_utils::kithara;

use crate::{
    AnalysisFingerprint, BeatArtifact, BeatGridModel, BeatGridState, BeatSnapshot, BeatState,
    GRID_SCHEMA_VERSION, GridBeat, GridSupportClass, RawBeatGrid, TrackAnalysis,
};

const ORIGIN: u64 = 48_000;
const PERIOD: u64 = 24_000;

fn publication(
    marks: Vec<(u64, Option<f32>)>,
    coverage: Vec<Range<u64>>,
    unanalysed: Vec<Range<u64>>,
    geometry: Vec<GridBeat>,
) -> TrackAnalysis {
    let grid = BeatGridModel::try_from(RawBeatGrid {
        state: BeatGridState::Final,
        duration: None,
        meter: None,
        model_id: "fixture-v1".into(),
        beats: geometry,
        bpm: 120.0,
        schema_version: GRID_SCHEMA_VERSION,
        revision: 9,
    })
    .expect("ordered analytical geometry");
    TrackAnalysis::builder()
        .token("fixture-v1".into())
        .revision(9)
        .source_sample_rate(NonZeroU32::new(48_000).expect("nonzero fixture rate"))
        .media_origin(Duration::new(1, 0))
        .extent(ORIGIN + 80 * PERIOD)
        .coverage(coverage.into_iter().collect())
        .settled(true)
        .fingerprint(
            AnalysisFingerprint::builder()
                .beat("support-fixture:v1")
                .build(),
        )
        .grid(grid)
        .beat(BeatSnapshot::new(
            BeatArtifact::new(120.0, marks, Vec::new()),
            BeatState::Final,
            unanalysed,
        ))
        .build()
}

fn marks(count: u32) -> Vec<(u64, Option<f32>)> {
    (0..count)
        .map(|i| (ORIGIN + u64::from(i) * PERIOD, Some(1.0)))
        .collect()
}

fn geometry(count: u32) -> Vec<GridBeat> {
    (0..count)
        .map(|i| GridBeat {
            at: f64::from(i) * 0.5,
            ordinal: i64::from(i),
        })
        .collect()
}

fn full_coverage() -> Vec<Range<u64>> {
    std::iter::once(0..ORIGIN + 80 * PERIOD).collect()
}

fn round_trip(want: &TrackAnalysis) -> TrackAnalysis {
    let mut bytes = Vec::new();
    want.write_to(&mut bytes)
        .expect("canonical document encodes");
    let got = TrackAnalysis::try_from(bytes.as_slice()).expect("canonical document decodes");
    assert_eq!(got.grid_support(), want.grid_support());
    got
}

#[kithara::test]
fn final_high_confidence_outliers_do_not_become_coherent() {
    let mut observations = marks(64);
    // High confidence, but half the observations are a tenth second off-grid.
    for (index, (frame, _)) in observations.iter_mut().enumerate() {
        if index % 2 == 1 {
            *frame += 4_800;
        }
    }
    let analysis = publication(observations, full_coverage(), Vec::new(), geometry(64));
    let support = analysis.grid_support();
    assert!(analysis.is_complete());
    assert!(analysis.is_settled());
    assert_eq!(analysis.beat().unwrap().state(), BeatState::Final);
    assert_eq!(analysis.beat().unwrap().confidence(), Some(1.0));
    assert_eq!(support.observed_beats(), 64);
    assert_eq!(support.inlier_beats(), Some(32));
    assert_eq!(support.coherence(), Some(0.5));
    assert!(support.inlier_tolerance_seconds() < 0.1);
    assert!(support.clean_spans().is_empty());
    assert_eq!(support.phase_drift_seconds(), None);
    round_trip(&analysis);
}

#[kithara::test]
fn clean_spans_stop_at_coverage_extrapolation_and_unanalysed_gaps() {
    let mut observations = marks(12);
    observations[3].1 = None;
    let gap = ORIGIN + 6 * PERIOD..ORIGIN + 7 * PERIOD;
    let analysis = publication(
        observations,
        vec![0..gap.start, gap.end..ORIGIN + 80 * PERIOD],
        std::iter::once(ORIGIN + 9 * PERIOD..ORIGIN + 10 * PERIOD).collect(),
        geometry(12),
    );
    let support = analysis.grid_support();
    assert!(analysis.grid().is_some(), "geometry projects over all gaps");
    assert!(!analysis.is_complete());
    assert_eq!(support.observed_beats(), 9);
    assert_eq!(support.inlier_beats(), Some(9));
    assert_eq!(
        support.observed_bounds(),
        Some(&(ORIGIN..ORIGIN + 11 * PERIOD + 1))
    );
    assert_eq!(
        support.clean_spans(),
        &[
            ORIGIN..ORIGIN + 2 * PERIOD + 1,
            ORIGIN + 4 * PERIOD..ORIGIN + 5 * PERIOD + 1,
            ORIGIN + 7 * PERIOD..ORIGIN + 8 * PERIOD + 1,
            ORIGIN + 10 * PERIOD..ORIGIN + 11 * PERIOD + 1,
        ][..]
    );
    assert_eq!(support.phase_drift_seconds(), None);
    round_trip(&analysis);
}

#[kithara::test]
fn absent_beats_and_missing_ordinals_cannot_claim_measured_continuity() {
    let observations = vec![marks(5)[0], marks(5)[1], marks(5)[4]];
    let analysis = publication(observations, full_coverage(), Vec::new(), geometry(5));
    assert_eq!(
        analysis.grid_support().clean_spans(),
        std::slice::from_ref(&(ORIGIN..ORIGIN + PERIOD + 1))
    );
    for (observations, coverage) in [
        (Vec::new(), full_coverage()),
        (
            vec![(ORIGIN, None), (ORIGIN + PERIOD, None)],
            full_coverage(),
        ),
        (marks(2), Vec::new()),
    ] {
        let analysis = publication(observations, coverage, Vec::new(), geometry(5));
        let support = analysis.grid_support();
        assert_eq!(support.observed_bounds(), None);
        assert_eq!(support.observed_beats(), 0);
        assert_eq!(support.inlier_beats(), None);
        assert_eq!(support.coherence(), None);
        assert_eq!(support.phase_drift_seconds(), None);
        assert!(support.clean_spans().is_empty());
        assert_eq!(round_trip(&analysis).grid_support().inlier_beats(), None);
    }
}

#[kithara::test]
fn declared_drift_window_measures_fitted_tempo_departure_in_seconds() {
    // First 16 intervals: 0.5s, next 16: 0.51s. Continuing the first half's
    // tempo would arrive 0.16s early at beat 32. Observations match geometry.
    let grid: Vec<_> = (0_i32..=32)
        .map(|i| GridBeat {
            at: f64::from(i.min(16)) * 0.5 + f64::from((i - 16).max(0)) * 0.51,
            ordinal: i64::from(i),
        })
        .collect();
    let observations = (0_u32..=32)
        .map(|i| {
            let frame =
                ORIGIN + u64::from(i.min(16)) * PERIOD + u64::from(i.saturating_sub(16)) * 24_480;
            (frame, Some(0.0))
        })
        .collect();
    let analysis = publication(observations, full_coverage(), Vec::new(), grid);
    let support = analysis.grid_support();
    assert_eq!(
        support.coherence(),
        Some(1.0),
        "zero confidence is still observed"
    );
    assert_eq!(support.drift_window_beats(), 32);
    assert_eq!(support.drift_step_beats(), 16);
    assert!((support.phase_drift_seconds().unwrap() - 0.16).abs() < 1e-9);
    round_trip(&analysis);
}

#[kithara::test]
fn canonical_document_round_trips_support_and_provenance_without_a_verdict_codec() {
    // Too short (32 markers), steady (65), and unsupported (empty)
    // observations. Every comparison uses the exact canonical document codec.
    for count in [0, 32, 65] {
        let want = publication(marks(count), full_coverage(), Vec::new(), geometry(65));
        let got = round_trip(&want);
        assert_eq!(got.source_sample_rate(), want.source_sample_rate());
        assert_eq!(got.media_origin(), want.media_origin());
        assert_eq!(got.coverage(), want.coverage());
        assert_eq!(got.fingerprint(), want.fingerprint());
        assert_eq!(got.revision(), 9);
        if count <= 32 {
            assert_eq!(got.grid_support().phase_drift_seconds(), None);
        } else {
            assert_eq!(got.grid_support().phase_drift_seconds(), Some(0.0));
        }
    }
}

#[kithara::test]
fn clean_bounds_keep_observed_jitter_in_source_frames() {
    let mut observations = marks(3);
    observations[0].0 += 48;
    observations[2].0 += 48;
    let analysis = publication(observations, full_coverage(), Vec::new(), geometry(3));
    let support = analysis.grid_support();
    assert_eq!(support.coherence(), Some(1.0));
    assert_eq!(
        support.clean_spans(),
        std::slice::from_ref(&(ORIGIN + 48..ORIGIN + 2 * PERIOD + 49))
    );
    assert_eq!(support.fingerprint(), analysis.fingerprint());
    assert_eq!(support.token(), analysis.token());
    assert_eq!(support.revision(), analysis.revision());
    assert_eq!(support.source_sample_rate(), analysis.source_sample_rate());
    round_trip(&analysis);
}

#[kithara::test]
fn absent_geometry_keeps_support_but_no_coherence_or_drift() {
    // Zero tempo cannot produce geometry. Observations still have source-frame
    // identity and coverage, so they remain reported without a steady verdict.
    let analysis = TrackAnalysis::builder()
        .token("no-tempo".into())
        .revision(1)
        .source_sample_rate(NonZeroU32::new(48_000).unwrap())
        .media_origin(Duration::ZERO)
        .coverage(full_coverage().into_iter().collect())
        .beat(BeatSnapshot::new(
            BeatArtifact::new(0.0, marks(3), Vec::new()),
            BeatState::Final,
            Vec::new(),
        ))
        .build();
    assert!(analysis.grid().is_none());
    let support = analysis.grid_support();
    assert_eq!(support.observed_beats(), 3);
    assert_eq!(support.inlier_beats(), None);
    assert_eq!(support.coherence(), None);
    assert_eq!(support.phase_drift_seconds(), None);
    round_trip(&analysis);
}

#[kithara::test]
fn support_uses_the_canonical_projection_without_an_explicit_grid() {
    let analysis = TrackAnalysis::builder()
        .token("canonical-fit".into())
        .revision(2)
        .source_sample_rate(NonZeroU32::new(48_000).unwrap())
        .media_origin(Duration::new(1, 0))
        .coverage(full_coverage().into_iter().collect())
        .beat(BeatSnapshot::new(
            BeatArtifact::new(120.0, marks(65), Vec::new()),
            BeatState::Provisional,
            Vec::new(),
        ))
        .build();
    let support = analysis.grid_support();
    assert_eq!(support.inlier_beats(), Some(65));
    assert_eq!(support.coherence(), Some(1.0));
    assert!(support.phase_drift_seconds().unwrap() < 1e-8);
    assert_eq!(
        support.clean_spans(),
        std::slice::from_ref(&(ORIGIN..ORIGIN + 64 * PERIOD + 1))
    );
    assert_eq!(analysis.beat().unwrap().state(), BeatState::Provisional);
    round_trip(&analysis);
}

#[kithara::test]
fn grid_only_publication_has_no_measured_inlier_count() {
    let source = publication(marks(3), full_coverage(), Vec::new(), geometry(3));
    let analysis = TrackAnalysis::builder()
        .token("grid-only".into())
        .revision(1)
        .source_sample_rate(source.source_sample_rate())
        .media_origin(Duration::new(1, 0))
        .coverage(full_coverage().into_iter().collect())
        .grid(source.grid().unwrap().clone())
        .build();
    assert!(analysis.grid().is_some());
    assert!(analysis.beat().is_none());
    let support = analysis.grid_support();
    assert_eq!(support.inlier_beats(), None);
    assert_eq!(support.observed_beats(), 0);
    assert_eq!(support.coherence(), None);
    assert_eq!(support.phase_drift_seconds(), None);
    round_trip(&analysis);
}

#[kithara::test]
fn gaps_strictly_between_observed_markers_break_clean_spans() {
    let gap = ORIGIN + 6 * PERIOD + 1..ORIGIN + 7 * PERIOD;
    for (coverage, unanalysed) in [
        (
            vec![0..gap.start, gap.end..ORIGIN + 80 * PERIOD],
            Vec::new(),
        ),
        (full_coverage(), std::iter::once(gap).collect()),
    ] {
        let analysis = publication(marks(12), coverage, unanalysed, geometry(12));
        let support = analysis.grid_support();
        assert_eq!(
            support.observed_beats(),
            12,
            "both gap endpoints are covered"
        );
        assert_eq!(support.inlier_beats(), Some(12));
        assert_eq!(support.coherence(), Some(1.0));
        assert_eq!(
            support.clean_spans(),
            &[
                ORIGIN..ORIGIN + 6 * PERIOD + 1,
                ORIGIN + 7 * PERIOD..ORIGIN + 11 * PERIOD + 1,
            ][..]
        );
        assert_eq!(support.phase_drift_seconds(), None);
        round_trip(&analysis);
    }
}

#[kithara::test]
fn observed_all_outlier_snapshot_preserves_zero_inliers() {
    let observations = vec![
        (ORIGIN + 4_800, Some(1.0)),
        (ORIGIN + PERIOD + 4_800, Some(1.0)),
    ];
    let analysis = publication(observations, full_coverage(), Vec::new(), geometry(4));
    let support = analysis.grid_support();
    assert_eq!(support.observed_beats(), 2);
    assert_eq!(support.inlier_beats(), Some(0));
    assert_eq!(support.coherence(), Some(0.0));
    assert!(support.clean_spans().is_empty());
    assert_eq!(support.phase_drift_seconds(), None);
    assert_eq!(round_trip(&analysis).grid_support().inlier_beats(), Some(0));
}

#[kithara::test]
fn exact_40ms_boundary_is_admitted_and_plus_one_frame_is_rejected() {
    // Beat 2 lies at 1.0 s (frame ORIGIN + 2 * PERIOD at 48 kHz).
    // Exact 40 ms tolerance is 1,920 frames; in f64, 1.04 - 1.0 exceeds 0.04.
    let exact_tolerance_frames: i64 = 1_920;
    for signed_offset in [exact_tolerance_frames, -exact_tolerance_frames] {
        let mut observations = marks(3);
        observations[2].0 = observations[2]
            .0
            .checked_add_signed(signed_offset)
            .expect("valid shifted frame");
        let shifted = observations[2].0;
        let analysis = publication(observations, full_coverage(), Vec::new(), geometry(3));
        let support = analysis.grid_support();
        assert_eq!(support.observed_beats(), 3);
        assert_eq!(support.inlier_beats(), Some(3));
        assert_eq!(support.coherence(), Some(1.0));
        assert_eq!(support.max_residual_seconds(), Some(0.04));
        assert_eq!(support.supported_bounds(), Some(&(ORIGIN..shifted + 1)));
        round_trip(&analysis);
    }

    let beyond_tolerance_frames = exact_tolerance_frames + 1;
    for signed_offset in [beyond_tolerance_frames, -beyond_tolerance_frames] {
        let mut observations = marks(3);
        observations[2].0 = observations[2]
            .0
            .checked_add_signed(signed_offset)
            .expect("valid shifted frame");
        let analysis = publication(observations, full_coverage(), Vec::new(), geometry(3));
        let support = analysis.grid_support();
        assert_eq!(support.observed_beats(), 3);
        assert_eq!(support.inlier_beats(), Some(2));
        assert_eq!(
            support.clean_spans(),
            std::slice::from_ref(&(ORIGIN..ORIGIN + PERIOD + 1))
        );
        assert_eq!(
            support.supported_bounds(),
            Some(&(ORIGIN..ORIGIN + PERIOD + 1))
        );
        round_trip(&analysis);
    }
}

#[kithara::test]
fn generated_extrapolation_keeps_support_measured_only_and_excludes_synthetic_ordinals() {
    let steady_marks: Vec<(u64, Option<f32>)> = (40..72_u32)
        .map(|i| (ORIGIN + u64::from(i) * PERIOD, Some(1.0)))
        .collect();
    let downbeats: Vec<(u64, Option<f32>)> = (40..72_u32)
        .step_by(4)
        .map(|i| (ORIGIN + u64::from(i) * PERIOD, Some(0.9)))
        .collect();
    let analysis = TrackAnalysis::builder()
        .token("generated-extrapolation".into())
        .revision(9)
        .source_sample_rate(NonZeroU32::new(48_000).expect("nonzero fixture rate"))
        .media_origin(Duration::new(1, 0))
        .extent(ORIGIN + 96 * PERIOD)
        .coverage(std::iter::once(0..ORIGIN + 96 * PERIOD).collect())
        .settled(true)
        .fingerprint(
            AnalysisFingerprint::builder()
                .beat("support-fixture:v1")
                .build(),
        )
        .beat(BeatSnapshot::new(
            BeatArtifact::new(120.0, steady_marks, downbeats),
            BeatState::Final,
            Vec::new(),
        ))
        .build();

    let grid_beats = &analysis.grid().expect("projected grid").as_raw().beats;
    assert_eq!(grid_beats.len(), 88);
    let support = analysis.grid_support();
    assert_eq!(support.observed_beats(), 32);
    assert_eq!(support.inlier_beats(), Some(32));
    assert_eq!(support.coherence(), Some(1.0));
    assert_eq!(
        support.clean_spans(),
        std::slice::from_ref(&(ORIGIN + 40 * PERIOD..ORIGIN + 71 * PERIOD + 1))
    );
    let got = round_trip(&analysis);
    assert_eq!(got.grid(), analysis.grid());

    // An observation landing directly on a synthetic extrapolated ordinal is never
    // counted as an inlier (without BeatEvidence on ordinal 0 it would match).
    let colliding_grid = BeatGridModel::try_from(RawBeatGrid {
        state: BeatGridState::Final,
        duration: None,
        meter: None,
        model_id: "synthetic-match-excluded".into(),
        beats: geometry(4),
        bpm: 120.0,
        schema_version: GRID_SCHEMA_VERSION,
        revision: 1,
    })
    .expect("ordered analytical geometry");
    let build_colliding = |token: &str, evidence: Option<crate::artifact::BeatEvidence>| {
        let mut snapshot = BeatSnapshot::new(
            BeatArtifact::new(120.0, vec![(ORIGIN, Some(1.0))], Vec::new()),
            BeatState::Final,
            Vec::new(),
        );
        snapshot.set_evidence(evidence);
        TrackAnalysis::builder()
            .token(token.into())
            .revision(1)
            .source_sample_rate(NonZeroU32::new(48_000).expect("nonzero fixture rate"))
            .media_origin(Duration::new(1, 0))
            .extent(ORIGIN + 4 * PERIOD)
            .coverage(full_coverage().into_iter().collect())
            .fingerprint(
                AnalysisFingerprint::builder()
                    .beat("support-fixture:v1")
                    .build(),
            )
            .grid(colliding_grid.clone())
            .beat(snapshot)
            .build_snapshot()
    };
    let baseline = build_colliding("synthetic-match-baseline", None);
    assert_eq!(baseline.grid_support().inlier_beats(), Some(1));

    let synthetic_only = build_colliding(
        "synthetic-match-excluded",
        Some(crate::artifact::BeatEvidence::new(
            std::iter::once(0..1).collect(),
            None,
            None,
        )),
    );
    let excluded_support = synthetic_only.grid_support();
    assert_eq!(excluded_support.observed_beats(), 1);
    assert_eq!(excluded_support.inlier_beats(), Some(0));
    assert_eq!(excluded_support.coherence(), Some(0.0));
    assert!(excluded_support.clean_spans().is_empty());
    assert_eq!(
        excluded_support.classification(),
        GridSupportClass::Insufficient
    );
}

fn projected(bpm: f64, marks: Vec<(u64, Option<f32>)>) -> TrackAnalysis {
    TrackAnalysis::builder()
        .token("projected-support".into())
        .revision(9)
        .source_sample_rate(NonZeroU32::new(48_000).expect("nonzero fixture rate"))
        .media_origin(Duration::new(1, 0))
        .extent(ORIGIN + 80 * PERIOD)
        .coverage(full_coverage().into_iter().collect())
        .settled(true)
        .fingerprint(
            AnalysisFingerprint::builder()
                .beat("support-fixture:v1")
                .build(),
        )
        .beat(BeatSnapshot::new(
            BeatArtifact::new(bpm, marks, Vec::new()),
            BeatState::Final,
            Vec::new(),
        ))
        .build()
}

#[kithara::test]
fn selected_lattice_publishes_period_phase_residuals_and_supported_bounds() {
    let analysis = publication(marks(65), full_coverage(), Vec::new(), geometry(65));
    let support = analysis.grid_support();
    assert_eq!(support.period_seconds(), Some(0.5));
    assert_eq!(support.phase_seconds(), Some(0.0));
    assert_eq!(support.max_residual_seconds(), Some(0.0));
    assert_eq!(support.rms_residual_seconds(), Some(0.0));
    assert_eq!(
        support.supported_bounds(),
        Some(&(ORIGIN..ORIGIN + 64 * PERIOD + 1))
    );
    assert_eq!(support.median_window_drift_seconds(), Some(0.0));
    assert_eq!(support.steady_drift_tolerance_seconds(), 0.010);
    assert_eq!(support.classification(), GridSupportClass::Steady);
    assert_eq!(support.phase_drift_seconds(), Some(0.0));
    round_trip(&analysis);
}

/// A second observation of one beat adds no window evidence. The lattice stays
/// steady with the repeated observation after beat 0 or after beat 16.
#[kithara::test]
fn a_near_duplicate_observation_keeps_a_steady_lattice_steady() {
    for after in [0_usize, 16] {
        let mut observations = marks(33);
        let frame = observations[after].0 + 1;
        observations.insert(after + 1, (frame, Some(1.0)));
        let analysis = publication(observations, full_coverage(), Vec::new(), geometry(33));
        let support = analysis.grid_support();
        assert_eq!(support.observed_beats(), 34, "repeated after beat {after}");
        assert_eq!(
            support.classification(),
            GridSupportClass::Steady,
            "repeated after beat {after}"
        );
        round_trip(&analysis);
    }
}

/// 65 markers sit 24,015 frames apart, or one frame more. Against the 120 BPM
/// lattice the drift over 32 beats is exactly 10 ms, or one frame beyond it.
#[kithara::test]
fn window_drift_at_exactly_ten_milliseconds_stays_steady() {
    let mut drifts = Vec::new();
    for (interval, class) in [
        (24_015, GridSupportClass::Steady),
        (24_016, GridSupportClass::NonSteady),
    ] {
        let observations: Vec<(u64, Option<f32>)> = (0..65_u32)
            .map(|i| (ORIGIN + u64::from(i) * interval, Some(1.0)))
            .collect();
        let analysis = publication(observations, full_coverage(), Vec::new(), geometry(65));
        let support = analysis.grid_support();
        assert_eq!(
            support.classification(),
            class,
            "{interval}-frame intervals"
        );
        drifts.push(support.max_window_drift_seconds());
        round_trip(&analysis);
    }
    assert_eq!(drifts, [Some(0.010), Some(0.010_666_667)]);
}

/// One listed beat sits at the largest finite media time, with one observation
/// at media zero.
#[kithara::test]
fn a_residual_too_large_for_nanoseconds_stays_finite() {
    let geometry = vec![GridBeat {
        at: f64::MAX,
        ordinal: 0,
    }];
    let analysis = publication(marks(1), full_coverage(), Vec::new(), geometry);
    let support = analysis.grid_support();
    assert_eq!(support.max_residual_seconds(), Some(f64::MAX));
    assert_eq!(support.rms_residual_seconds(), None);
}

#[kithara::test]
fn short_measured_runs_stay_insufficient_without_a_steady_claim() {
    let analysis = publication(marks(32), full_coverage(), Vec::new(), geometry(32));
    let support = analysis.grid_support();
    assert_eq!(support.phase_drift_seconds(), None);
    assert_eq!(support.median_window_drift_seconds(), None);
    assert_eq!(support.classification(), GridSupportClass::Insufficient);
    assert_eq!(support.period_seconds(), Some(0.5));
    round_trip(&analysis);
}

#[kithara::test]
fn measured_window_drift_keeps_a_tempo_change_nonsteady() {
    let grid: Vec<_> = (0_i32..=64)
        .map(|i| GridBeat {
            at: f64::from(i.min(32)) * 0.5 + f64::from((i - 32).max(0)) * 0.51,
            ordinal: i64::from(i),
        })
        .collect();
    let observations = (0_u32..=64)
        .map(|i| {
            let frame =
                ORIGIN + u64::from(i.min(32)) * PERIOD + u64::from(i.saturating_sub(32)) * 24_480;
            (frame, Some(1.0))
        })
        .collect();
    let analysis = publication(observations, full_coverage(), Vec::new(), grid);
    let support = analysis.grid_support();
    assert!((support.phase_drift_seconds().unwrap() - 0.16).abs() < 1e-9);
    assert!(support.median_window_drift_seconds().unwrap() > 0.010);
    assert_eq!(support.classification(), GridSupportClass::NonSteady);
    round_trip(&analysis);
}

#[kithara::test]
fn snapped_flat_geometry_cannot_erase_measured_tempo_drift() {
    let observations = (0_u32..=64)
        .map(|i| {
            let frame =
                ORIGIN + u64::from(i.min(32)) * PERIOD + u64::from(i.saturating_sub(32)) * 24_480;
            (frame, Some(1.0))
        })
        .collect();
    let analysis = publication(observations, full_coverage(), Vec::new(), geometry(65));
    let support = analysis.grid_support();
    assert_eq!(support.period_seconds(), Some(0.5));
    assert!(
        support
            .phase_drift_seconds()
            .is_none_or(|drift| drift < 1e-9),
        "snapped geometry reports no fitted tempo departure"
    );
    assert!(
        support.median_window_drift_seconds().unwrap() > 0.010,
        "measured windows keep the tempo change"
    );
    assert_eq!(support.classification(), GridSupportClass::NonSteady);
    round_trip(&analysis);
}

#[kithara::test]
fn quantized_constant_tempo_stays_steady_with_bounded_residuals() {
    const PERIOD_127_14: u64 = 22_652;
    const DETECTOR_FRAME: u64 = 960;
    let observations: Vec<(u64, Option<f32>)> = (0..65_u32)
        .map(|i| {
            let raw = ORIGIN + u64::from(i) * PERIOD_127_14;
            let quantized = ((raw + DETECTOR_FRAME / 2) / DETECTOR_FRAME) * DETECTOR_FRAME;
            (quantized, Some(1.0))
        })
        .collect();
    let analysis = projected(127.14, observations);
    let support = analysis.grid_support();
    assert_eq!(support.observed_beats(), 65);
    assert!(support.max_residual_seconds().unwrap() <= 0.015);
    assert!(support.median_window_drift_seconds().unwrap() <= 0.010);
    assert_eq!(support.classification(), GridSupportClass::Steady);
    assert!(support.supported_bounds().is_some());
    round_trip(&analysis);
}

#[kithara::test]
fn synthetic_markers_without_confidence_cannot_confirm_a_steady_fit() {
    let observations = (0..65_u32)
        .map(|i| (ORIGIN + u64::from(i) * PERIOD, None))
        .collect();
    let analysis = publication(observations, full_coverage(), Vec::new(), geometry(65));
    let support = analysis.grid_support();
    assert_eq!(support.observed_beats(), 0);
    assert_eq!(support.inlier_beats(), None);
    assert_eq!(support.supported_bounds(), None);
    assert_eq!(support.max_residual_seconds(), None);
    assert_eq!(support.median_window_drift_seconds(), None);
    assert_eq!(support.classification(), GridSupportClass::Insufficient);
    round_trip(&analysis);
}

/// 65 markers sit on the 120 BPM lattice. A later 16-beat stretch has a 1 ms
/// longer period, and the earlier windows stay flat.
#[kithara::test]
fn a_minority_changed_window_cannot_hide_behind_zero_median_drift() {
    let mut observations = marks(65);
    for (index, (frame, _)) in observations.iter_mut().enumerate() {
        if index >= 48 {
            *frame += u64::try_from(index - 48).expect("fixture ordinal") * 48;
        }
    }
    let analysis = publication(observations, full_coverage(), Vec::new(), geometry(65));
    let support = analysis.grid_support();
    assert!(support.max_window_drift_seconds().unwrap() > 0.010);
    assert_eq!(support.classification(), GridSupportClass::NonSteady);
    round_trip(&analysis);
}

/// A phase-shifted island keeps most interval periods but does not support the
/// declared global phase. Confidence cannot admit this island.
#[kithara::test]
fn constant_window_period_does_not_hide_global_phase_outliers() {
    let mut observations = marks(65);
    for (frame, _) in &mut observations[16..48] {
        *frame += 4_800;
    }
    let analysis = publication(observations, full_coverage(), Vec::new(), geometry(65));
    let support = analysis.grid_support();
    assert!(support.max_residual_seconds().unwrap() > 0.04);
    assert_eq!(support.classification(), GridSupportClass::NonSteady);
    round_trip(&analysis);
}

#[kithara::test]
fn a_changed_tail_is_measured_when_it_ends_between_window_steps() {
    let mut observations = marks(80);
    for (index, (frame, _)) in observations.iter_mut().enumerate().skip(65) {
        *frame += u64::try_from(index - 64).expect("fixture ordinal") * 48;
    }
    let analysis = publication(observations, full_coverage(), Vec::new(), geometry(80));
    let support = analysis.grid_support();
    assert!(support.max_window_drift_seconds().unwrap() > 0.010);
    assert_eq!(support.classification(), GridSupportClass::NonSteady);
    round_trip(&analysis);
}

#[kithara::test]
fn a_fully_rejected_lattice_keeps_its_phase_and_measured_residual() {
    let mut observations = marks(65);
    for (frame, _) in &mut observations {
        *frame += 4_800;
    }
    let analysis = publication(observations, full_coverage(), Vec::new(), geometry(65));
    let support = analysis.grid_support();
    assert_eq!(support.coherence(), Some(0.0));
    assert_eq!(support.phase_seconds(), Some(0.0));
    assert!((support.max_residual_seconds().unwrap() - 0.1).abs() < 1e-9);
    assert_eq!(support.supported_bounds(), None);
    assert_eq!(support.classification(), GridSupportClass::NonSteady);
    round_trip(&analysis);
}

#[kithara::test]
fn supplied_grid_jitter_cannot_claim_one_steady_lattice() {
    let mut grid = geometry(65);
    for beat in grid.iter_mut().skip(1).step_by(2) {
        beat.at += 0.005;
    }
    let analysis = publication(marks(65), full_coverage(), Vec::new(), grid);
    let support = analysis.grid_support();
    assert_eq!(support.max_window_drift_seconds(), Some(0.0));
    assert_eq!(support.max_residual_seconds(), Some(0.0));
    assert_eq!(support.classification(), GridSupportClass::NonSteady);
    round_trip(&analysis);
}
