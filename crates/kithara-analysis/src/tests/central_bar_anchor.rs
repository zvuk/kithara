use std::num::NonZeroU32;

use kithara_beat::BeatGridModel;
use kithara_platform::time::Duration;
use kithara_test_utils::kithara;

use crate::{AnalysisFingerprint, BeatArtifact, BeatSnapshot, BeatState, TrackAnalysis};

/// Builds analytical fixture `central-bar-anchor:v1`: 64 measured beats at 120
/// BPM.
///
/// Source frames use 44.1 or 48 kHz, media zero is at source time 3 s, and
/// the first beat is at media time 2 s. Coverage includes the full source
/// extent. No detector or model runs. Beat and downbeat confidence is 1.0. Time
/// error is at most one source frame. Period error is at most 2 ns.
fn publication(rate: u32, downbeats: &[u32], revision: u64) -> TrackAnalysis {
    let frame = |ordinal: u32| (5 * u64::from(rate)) + u64::from(ordinal) * u64::from(rate) / 2;
    let extent = frame(64);
    TrackAnalysis::builder()
        .token("central-bar-anchor-v1".into())
        .revision(revision)
        .source_sample_rate(NonZeroU32::new(rate).expect("invariant: fixture rate is nonzero"))
        .media_origin(Duration::from_secs(3))
        .extent(extent)
        .coverage(std::iter::once(0..extent).collect())
        .settled(true)
        .fingerprint(
            AnalysisFingerprint::builder()
                .beat("central-bar-anchor:v1")
                .build(),
        )
        .beat(BeatSnapshot::new(
            BeatArtifact::new(
                120.0,
                (0..64).map(|ordinal| (frame(ordinal), Some(1.0))).collect(),
                downbeats
                    .iter()
                    .map(|&ordinal| (frame(ordinal), Some(1.0)))
                    .collect(),
            ),
            BeatState::Final,
            Vec::new(),
        ))
        .build()
}

fn grid(analysis: &TrackAnalysis) -> &BeatGridModel {
    let published = analysis.grid().expect("measured beats publish a grid");
    let projected = BeatGridModel::try_from(analysis).expect("public grid projection");
    assert_eq!(published.as_raw(), projected.as_raw());
    published
}

fn anchor(model: &BeatGridModel) -> Option<i64> {
    model.as_raw().meter.map(|meter| {
        assert_eq!(meter.beats_per_bar.get(), 4);
        meter.origin_beat_ordinal
    })
}

/// The central class supplies the anchor, and the listed bar lines stay on it.
#[kithara::test]
fn central_bar_anchor_uses_supported_window_instead_of_the_first_phase_match() {
    let analysis = publication(48_000, &[1, 5, 24, 28, 32, 36, 40], 11);
    let model = grid(&analysis);
    assert_eq!(anchor(model), Some(24));
    let downbeats: Vec<i64> = model
        .geometry()
        .downbeats()
        .iter()
        .map(|downbeat| downbeat.ordinal)
        .collect();
    assert!(!downbeats.is_empty());
    assert!(downbeats.iter().all(|ordinal| ordinal.rem_euclid(4) == 0));
}

#[kithara::test]
fn central_bar_anchor_requires_four_measured_bar_starts() {
    let analysis = publication(48_000, &[24, 28, 32], 11);
    assert_eq!(anchor(grid(&analysis)), None);
}

/// A duplicate bar line does not replace a missing bar start, next to its
/// twin or elsewhere in the artifact order.
#[kithara::test]
fn central_bar_anchor_duplicate_does_not_replace_a_missing_bar_start() {
    for downbeats in [&[0, 4, 8, 8][..], &[0, 4, 8, 4][..]] {
        let analysis = publication(48_000, downbeats, 11);
        assert_eq!(
            analysis
                .beat()
                .expect("measured snapshot")
                .artifact()
                .downbeats()
                .len(),
            4
        );
        assert_eq!(anchor(grid(&analysis)), None, "{downbeats:?}");
    }
    let complete = publication(48_000, &[0, 4, 8, 4, 12], 11);
    assert_eq!(anchor(grid(&complete)), Some(0));
}

/// Windows 22..38 and 26..42 have equal distance from midpoint beat 31.5.
#[kithara::test]
fn central_bar_anchor_breaks_equal_distance_ties_by_the_earlier_window() {
    let analysis = publication(48_000, &[22, 26, 30, 34, 38], 11);
    assert_eq!(anchor(grid(&analysis)), Some(22));
}

#[kithara::test]
#[case::beats_only(&[])]
#[case::one_bar(&[24])]
#[case::phase_tie(&[5, 9, 13, 17, 43, 47, 51, 55])]
#[case::distinct_phase_tie(&[0, 4, 8, 12, 25, 29, 33, 37])]
#[case::duplicate_phase_tie(&[0, 4, 8, 12, 25, 29, 33, 37, 37])]
#[case::spacing_tie(&[0, 4, 8, 11, 14])]
fn central_bar_anchor_keeps_unknown_evidence_unknown(#[case] downbeats: &[u32]) {
    let unknown = publication(48_000, downbeats, 11);
    let beats_only = publication(48_000, &[], 11);
    let model = grid(&unknown);
    assert_eq!(anchor(model), None);
    assert_eq!(model.as_raw().beats, grid(&beats_only).as_raw().beats);
    assert_eq!(model.as_raw().bpm, grid(&beats_only).as_raw().bpm);
}

#[kithara::test]
fn central_bar_anchor_preserves_source_clock_and_period_at_both_rates() {
    let downbeats = [1, 5, 24, 28, 32, 36, 40];
    let mut anchors = Vec::new();
    for rate in [44_100, 48_000] {
        let analysis = publication(rate, &downbeats, 11);
        let beats_only = publication(rate, &[], 11);
        let model = grid(&analysis);
        assert_eq!(anchor(model), Some(24));
        assert_eq!(model.as_raw().beats, grid(&beats_only).as_raw().beats);
        assert_eq!(model.as_raw().bpm, grid(&beats_only).as_raw().bpm);
        assert!((model.as_raw().bpm - 120.0).abs() < 1e-9);
        assert_eq!(analysis.media_origin(), Some(Duration::from_secs(3)));
        assert_eq!(analysis.fingerprint().beat(), Some("central-bar-anchor:v1"));
        assert_eq!(analysis.source_sample_rate().get(), rate);
        assert!(analysis.is_complete());
        let beats = &model.as_raw().beats;
        for pair in beats.windows(2) {
            assert!((pair[1].at - pair[0].at - 0.5).abs() <= 2e-9);
        }
        let selected = beats
            .iter()
            .find(|beat| beat.ordinal == 24)
            .expect("selected measured beat");
        assert!((selected.at - 14.0).abs() <= 1.0 / f64::from(rate));
        anchors.push(selected.at);
    }
    assert!((anchors[0] - anchors[1]).abs() <= 1.0 / 48_000.0);
}

#[kithara::test]
fn central_bar_anchor_keeps_prior_snapshot_identity_and_geometry() {
    let before = publication(48_000, &[24, 28, 32], 11);
    let held = before.clone();
    let after = publication(48_000, &[1, 5, 24, 28, 32, 36, 40], 12);
    assert_eq!(anchor(grid(&after)), Some(24));
    for previous in [&before, &held] {
        assert_eq!(anchor(grid(previous)), None);
        assert_eq!(previous.revision(), 11);
        assert_eq!(grid(previous).as_raw().revision, 11);
        assert_eq!(previous.token(), after.token());
        assert_eq!(grid(previous).as_raw().beats, grid(&after).as_raw().beats);
        assert_eq!(
            previous
                .beat()
                .expect("snapshot")
                .artifact()
                .downbeats()
                .len(),
            3
        );
    }
    assert_eq!(after.revision(), 12);
    assert_eq!(grid(&after).as_raw().revision, 12);
    assert_eq!(grid(&after).as_raw().model_id, after.token().as_str());
}
