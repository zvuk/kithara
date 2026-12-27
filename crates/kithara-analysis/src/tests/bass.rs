//! Analytical fixtures use a source rate of 100 `Hz`.
//! Each window has 25 frames. Level limits are `-72..0` `dB`.
//! The caller sets the occupancy cut to -36 `dBFS`.
//! Low-band sample `255` means 0 `dBFS`. Sample `0` means -72 `dBFS`.
//!
//! The token is `bass-v1`. Default snapshot and grid revisions are `9`.
//! The default media origin is source frame `0`.
//! Bars use `4/4` meter at 120 `BPM`. Media boundaries are 0, 2, and 4 seconds.
//! Coverage uses half-open source-frame ranges.

use std::{
    num::{NonZeroU16, NonZeroU32},
    ops::Range,
};

use kithara_beat::{BeatGridModel, BeatGridState, GridBeat, RawBeatGrid};
use kithara_platform::time::Duration;
use kithara_signal::ChannelLayout;
use kithara_sync::Meter;
use kithara_test_utils::kithara;

use crate::{
    AnalysisFingerprint, EnergyMap, GRID_SCHEMA_VERSION, RangeSet, TrackAnalysis, WeightedLoudness,
    WeightedPower,
};

const RATE: u32 = 100;
const STEP: u32 = 25;
const EXTENT: u64 = 500;
const REVISION: u64 = 9;
const THRESHOLD_DB: f32 = -36.0;
const KICK: u8 = 255;
const QUIET: u8 = 0;
const LOUD: u8 = 255;

fn rate() -> NonZeroU32 {
    NonZeroU32::new(RATE).expect("fixture rate")
}

fn step() -> NonZeroU32 {
    NonZeroU32::new(STEP).expect("fixture step")
}

fn coverage(spans: impl IntoIterator<Item = Range<u64>>) -> RangeSet<u64> {
    spans.into_iter().collect()
}

fn full() -> RangeSet<u64> {
    coverage(std::iter::once(0..EXTENT))
}

fn bin(broadband: u8, low: u8) -> [u8; EnergyMap::CHANNELS] {
    [broadband, low, QUIET, QUIET, QUIET, 0]
}

fn map(lows: &[u8], coverage: RangeSet<u64>, layout: ChannelLayout) -> EnergyMap {
    EnergyMap::new(
        rate(),
        Some(layout),
        4,
        step(),
        -72.0..0.0,
        lows.iter().map(|&low| bin(LOUD, low)).collect(),
        coverage,
    )
    .expect("energy map")
}

fn sparse_lows() -> Vec<u8> {
    let mut lows = vec![QUIET; 20];
    lows[0] = KICK;
    lows
}

fn sustained_lows() -> Vec<u8> {
    vec![KICK; 20]
}

fn origin_lows() -> Vec<u8> {
    let mut lows = vec![QUIET; 20];
    lows[..4].fill(KICK);
    lows[4] = KICK;
    lows[12..].fill(KICK);
    lows
}

fn grid(meter: Option<Meter>, revision: u64) -> BeatGridModel {
    grid_with_state(meter, revision, BeatGridState::Final)
}

fn grid_with_state(meter: Option<Meter>, revision: u64, state: BeatGridState) -> BeatGridModel {
    BeatGridModel::try_from(RawBeatGrid {
        state,
        duration: Some(4.0),
        meter,
        model_id: "bass-v1".into(),
        beats: (0..=8_i32)
            .map(|ordinal| GridBeat {
                ordinal: i64::from(ordinal),
                at: f64::from(ordinal) * 0.5,
            })
            .collect(),
        bpm: 120.0,
        schema_version: GRID_SCHEMA_VERSION,
        revision,
    })
    .expect("grid")
}

fn four_four() -> Meter {
    Meter {
        beats_per_bar: NonZeroU16::new(4).expect("meter"),
        origin_beat_ordinal: 0,
    }
}

fn publication(
    energy: EnergyMap,
    grid: Option<BeatGridModel>,
    origin: Option<Duration>,
    coverage: RangeSet<u64>,
    sample_rate: NonZeroU32,
    revision: u64,
    weighted: Option<WeightedLoudness>,
) -> TrackAnalysis {
    TrackAnalysis::builder()
        .token("bass-v1".into())
        .source_sample_rate(sample_rate)
        .extent(EXTENT)
        .revision(revision)
        .settled(true)
        .coverage(coverage)
        .fingerprint(
            AnalysisFingerprint::builder()
                .energy("energy:bass-v1")
                .build(),
        )
        .energy(energy)
        .maybe_grid(grid)
        .maybe_media_origin(origin)
        .maybe_weighted_loudness(weighted)
        .build()
}

fn weighted(power: f64, revision: u64, range: Range<u64>) -> WeightedLoudness {
    WeightedLoudness::new(
        rate(),
        ChannelLayout::STEREO,
        revision,
        range.end,
        vec![
            WeightedPower::new(range, Some(power), ChannelLayout::STEREO.channels()).expect("bar"),
        ],
        Vec::new(),
    )
    .expect("weighted")
}

fn windows(map: &EnergyMap, range: Range<u64>) -> Vec<(Range<u64>, f32)> {
    map.bass_windows(range).collect()
}

#[kithara::test]
fn one_kick_occupancy_stays_low_while_the_bar_average_rises() {
    let sparse = map(&sparse_lows(), full(), ChannelLayout::STEREO);
    let sustained = map(&sustained_lows(), full(), ChannelLayout::STEREO);
    let bar = 0..200;
    let sparse_windows = windows(&sparse, bar.clone());
    assert_eq!(sparse_windows.len(), 8);
    assert_eq!(sparse_windows[0], (0..25, 0.0));
    assert!(sparse_windows[1..].iter().all(|(_, db)| *db == -72.0));
    assert_eq!(sparse.band_db(0, 1), Some(0.0));
    assert_eq!(sparse.band_db(EnergyMap::LOW_BAND_CHANNEL, 1), Some(-72.0));
    let sparse_occupancy = sparse
        .bass_occupancy(bar.clone(), THRESHOLD_DB)
        .expect("measured sparse bar");
    let sustained_occupancy = sustained
        .bass_occupancy(bar.clone(), THRESHOLD_DB)
        .expect("measured sustained bar");
    assert_eq!(sparse_occupancy, 0.125);
    assert_eq!(sustained_occupancy, 1.0);
    let mean = sparse.mean_db_in_range(0.0..2.0).expect("covered bar");
    assert!(
        mean[1] > THRESHOLD_DB,
        "mean {mean:?} hides the silent windows"
    );
    assert!(windows(&sustained, bar).iter().all(|(_, db)| *db == 0.0));
}

#[kithara::test]
fn query_bounds_and_coverage_gaps_keep_measured_windows() {
    let mut hole = full();
    hole.remove(25..50);
    let sparse = map(&sparse_lows(), hole, ChannelLayout::STEREO);
    assert!(windows(&sparse, 10..10).is_empty());
    assert!(windows(&sparse, Range { start: 40, end: 10 }).is_empty());
    assert!(windows(&sparse, 500..600).is_empty());
    assert_eq!(sparse.bass_occupancy(500..600, THRESHOLD_DB), None);
    assert_eq!(sparse.bass_occupancy(0..200, f32::NAN), None);
    assert_eq!(windows(&sparse, 10..40), vec![(10..25, 0.0)]);
    assert_eq!(windows(&sparse, 0..75), vec![(0..25, 0.0), (50..75, -72.0)]);
    assert_eq!(sparse.bass_occupancy(0..75, THRESHOLD_DB), Some(0.5));
    let partial = map(
        &sparse_lows(),
        coverage(std::iter::once(0..10)),
        ChannelLayout::STEREO,
    );
    assert_eq!(windows(&partial, 0..25), vec![(0..10, 0.0)]);
    assert_eq!(partial.bass_occupancy(0..25, THRESHOLD_DB), Some(1.0));
}

#[kithara::test]
fn partial_bins_and_holes_use_covered_frame_weights() {
    let energy = map(&sparse_lows(), full(), ChannelLayout::STEREO);
    assert_eq!(
        energy.bass_occupancy(0..60, THRESHOLD_DB),
        Some(25.0 / 60.0)
    );
    assert_eq!(
        energy.bass_occupancy(10..60, THRESHOLD_DB),
        Some(15.0 / 50.0)
    );
    let fragmented = map(
        &sparse_lows(),
        coverage([0..10, 15..60]),
        ChannelLayout::STEREO,
    );
    assert_eq!(
        windows(&fragmented, 0..60),
        vec![
            (0..10, 0.0),
            (15..25, 0.0),
            (25..50, -72.0),
            (50..60, -72.0),
        ]
    );
    assert_eq!(
        fragmented.bass_occupancy(0..60, THRESHOLD_DB),
        Some(20.0 / 55.0)
    );
}

#[kithara::test]
fn skipped_bar_boundaries_do_not_invent_a_long_bar_or_duration_tail() {
    let mut raw = grid(Some(four_four()), REVISION).as_raw().clone();
    raw.beats.retain(|beat| beat.ordinal != 4);
    let skipped = publication(
        map(&sparse_lows(), full(), ChannelLayout::STEREO),
        Some(BeatGridModel::try_from(raw.clone()).expect("skipped boundary")),
        Some(Duration::ZERO),
        full(),
        rate(),
        REVISION,
        None,
    );
    assert_eq!(
        skipped.bass_per_bar(THRESHOLD_DB),
        Some((REVISION, Vec::new()))
    );
    raw.beats.truncate(1);
    let single = publication(
        map(&sparse_lows(), full(), ChannelLayout::STEREO),
        Some(BeatGridModel::try_from(raw).expect("one boundary")),
        Some(Duration::ZERO),
        full(),
        rate(),
        REVISION,
        None,
    );
    assert_eq!(
        single.bass_per_bar(THRESHOLD_DB),
        Some((REVISION, Vec::new()))
    );
}

#[kithara::test]
fn weighted_join_rejects_foreign_layout_and_grid_revision_and_retains_gaps() {
    for (layout, grid_revision) in [
        (ChannelLayout::MONO, REVISION),
        (ChannelLayout::STEREO, REVISION + 1),
    ] {
        let analysis = publication(
            map(&sustained_lows(), full(), layout),
            Some(grid(Some(four_four()), grid_revision)),
            Some(Duration::ZERO),
            full(),
            rate(),
            REVISION,
            Some(weighted(0.25, REVISION, 0..200)),
        );
        assert_eq!(analysis.bass_weighted(0..200, REVISION, THRESHOLD_DB), None);
    }
    let analysis = publication(
        map(
            &sustained_lows(),
            coverage([0..25, 50..EXTENT]),
            ChannelLayout::STEREO,
        ),
        Some(grid(Some(four_four()), REVISION)),
        Some(Duration::ZERO),
        full(),
        rate(),
        REVISION,
        Some(weighted(0.25, REVISION, 0..200)),
    );
    let (occupancy, power) = analysis
        .bass_weighted(0..200, REVISION, THRESHOLD_DB)
        .expect("compatible source");
    assert_eq!(occupancy, None);
    assert_eq!(power.power(), Some(0.25));
}

#[kithara::test]
fn unknown_meter_keeps_windows_and_publishes_no_bar_zero() {
    let energy = map(&sparse_lows(), full(), ChannelLayout::STEREO);
    let unknown = publication(
        energy.clone(),
        Some(grid(None, REVISION)),
        Some(Duration::ZERO),
        full(),
        rate(),
        REVISION,
        None,
    );
    assert_eq!(unknown.bass_per_bar(THRESHOLD_DB), None);
    assert_eq!(unknown.bass_occupancy(0..200, THRESHOLD_DB), Some(0.125));
    assert_eq!(
        unknown.bass_windows(0..25).collect::<Vec<_>>(),
        vec![(0..25, 0.0)]
    );
    let confirmed = publication(
        energy,
        Some(grid(Some(four_four()), REVISION)),
        Some(Duration::ZERO),
        full(),
        rate(),
        REVISION,
        None,
    );
    assert_eq!(
        confirmed.bass_per_bar(THRESHOLD_DB),
        Some((REVISION, vec![(0..200, Some(0.125)), (200..400, Some(0.0))]))
    );
}

#[kithara::test]
fn bass_per_bar_requires_a_final_grid_even_with_meter() {
    let analysis = |state| {
        publication(
            map(&sparse_lows(), full(), ChannelLayout::STEREO),
            Some(grid_with_state(Some(four_four()), REVISION, state)),
            Some(Duration::ZERO),
            full(),
            rate(),
            REVISION,
            None,
        )
    };
    let provisional = analysis(BeatGridState::Provisional);
    let confirmed = analysis(BeatGridState::Final);
    assert_eq!(
        provisional.bass_windows(0..25).collect::<Vec<_>>(),
        vec![(0..25, 0.0)]
    );
    assert_eq!(provisional.bass_occupancy(0..200, THRESHOLD_DB), Some(0.125));
    assert_eq!(provisional.bass_per_bar(THRESHOLD_DB), None);
    assert_eq!(
        confirmed.bass_per_bar(THRESHOLD_DB),
        Some((REVISION, vec![(0..200, Some(0.125)), (200..400, Some(0.0))]))
    );
}

#[kithara::test]
fn incomplete_bar_coverage_leaves_occupancy_unavailable() {
    let mut energy_gap = full();
    energy_gap.remove(25..50);
    let gapped = publication(
        map(&sparse_lows(), energy_gap, ChannelLayout::STEREO),
        Some(grid(Some(four_four()), REVISION)),
        Some(Duration::ZERO),
        full(),
        rate(),
        REVISION,
        None,
    );
    assert_eq!(
        gapped.bass_per_bar(THRESHOLD_DB),
        Some((REVISION, vec![(0..200, None), (200..400, Some(0.0))]))
    );
    assert_eq!(
        gapped.bass_occupancy(0..200, THRESHOLD_DB),
        Some(0.125 / 0.875)
    );
    let snapshot_gap = publication(
        map(&sparse_lows(), full(), ChannelLayout::STEREO),
        Some(grid(Some(four_four()), REVISION)),
        Some(Duration::ZERO),
        coverage([0..25, 50..EXTENT]),
        rate(),
        REVISION,
        None,
    );
    assert_eq!(
        snapshot_gap.bass_per_bar(THRESHOLD_DB),
        Some((REVISION, vec![(0..200, None), (200..400, Some(0.0))]))
    );
}

#[kithara::test]
fn bars_follow_media_origin_and_the_confirmed_grid_revision() {
    let energy = map(&origin_lows(), full(), ChannelLayout::STEREO);
    let shifted = publication(
        energy.clone(),
        Some(grid(Some(four_four()), 11)),
        Some(Duration::from_secs(1)),
        full(),
        rate(),
        REVISION,
        None,
    );
    assert_eq!(
        shifted.bass_per_bar(THRESHOLD_DB),
        Some((11, vec![(100..300, Some(0.125)), (300..500, Some(1.0))]))
    );
    assert_eq!(shifted.revision(), REVISION);
    assert_eq!(shifted.bass_occupancy(100..300, THRESHOLD_DB), Some(0.125));
    let missing_origin = publication(
        energy.clone(),
        Some(grid(Some(four_four()), REVISION)),
        None,
        full(),
        rate(),
        REVISION,
        None,
    );
    assert_eq!(missing_origin.bass_per_bar(THRESHOLD_DB), None);
    assert_eq!(
        missing_origin.bass_occupancy(100..300, THRESHOLD_DB),
        Some(0.125)
    );
    let missing_grid = publication(
        energy,
        None,
        Some(Duration::ZERO),
        full(),
        rate(),
        REVISION,
        None,
    );
    assert_eq!(missing_grid.bass_per_bar(THRESHOLD_DB), None);
}

#[kithara::test]
fn snapshot_coverage_and_rate_mismatch_gate_window_queries() {
    let energy = map(&sparse_lows(), full(), ChannelLayout::STEREO);
    let clipped = publication(
        energy.clone(),
        Some(grid(Some(four_four()), REVISION)),
        Some(Duration::ZERO),
        coverage(std::iter::once(0..100)),
        rate(),
        REVISION,
        None,
    );
    assert_eq!(
        clipped.bass_windows(0..200).collect::<Vec<_>>(),
        vec![
            (0..25, 0.0),
            (25..50, -72.0),
            (50..75, -72.0),
            (75..100, -72.0)
        ]
    );
    assert_eq!(clipped.bass_occupancy(0..200, THRESHOLD_DB), Some(0.25));
    let mismatched = publication(
        energy,
        Some(grid(Some(four_four()), REVISION)),
        Some(Duration::ZERO),
        full(),
        NonZeroU32::new(200).expect("other rate"),
        REVISION,
        None,
    );
    assert!(mismatched.bass_windows(0..200).next().is_none());
    assert_eq!(mismatched.bass_occupancy(0..200, THRESHOLD_DB), None);
    assert_eq!(mismatched.bass_per_bar(THRESHOLD_DB), None);
}

#[kithara::test]
fn equal_channel_energy_keeps_the_same_bass_occupancy() {
    let stereo = map(&sparse_lows(), full(), ChannelLayout::STEREO);
    let mono = map(&sparse_lows(), full(), ChannelLayout::MONO);
    assert_eq!(
        stereo.bass_occupancy(0..200, THRESHOLD_DB),
        mono.bass_occupancy(0..200, THRESHOLD_DB)
    );
    assert_eq!(windows(&stereo, 0..200), windows(&mono, 0..200));
}

#[kithara::test]
fn bass_weighted_joins_compatible_native_k_without_inventing_it() {
    let energy = map(&sustained_lows(), full(), ChannelLayout::STEREO);
    let range = 0..200;
    let loud = publication(
        energy.clone(),
        Some(grid(Some(four_four()), REVISION)),
        Some(Duration::ZERO),
        full(),
        rate(),
        REVISION,
        Some(weighted(0.25, REVISION, range.clone())),
    );
    let quiet = publication(
        energy.clone(),
        Some(grid(Some(four_four()), REVISION)),
        Some(Duration::ZERO),
        full(),
        rate(),
        REVISION,
        Some(weighted(0.01, REVISION, range.clone())),
    );
    let (loud_occupancy, loud_k) = loud
        .bass_weighted(range.clone(), REVISION, THRESHOLD_DB)
        .expect("compatible join");
    let (quiet_occupancy, quiet_k) = quiet
        .bass_weighted(range.clone(), REVISION, THRESHOLD_DB)
        .expect("compatible join");
    assert_eq!(loud_occupancy, Some(1.0));
    assert_eq!(quiet_occupancy, Some(1.0));
    assert_eq!(loud_k.power(), Some(0.25));
    assert_eq!(quiet_k.power(), Some(0.01));
    assert_ne!(loud_k.lufs(), quiet_k.lufs());
    assert_eq!(loud.bass_weighted(0..100, REVISION, THRESHOLD_DB), None);
    let stale = publication(
        energy.clone(),
        Some(grid(Some(four_four()), REVISION)),
        Some(Duration::ZERO),
        full(),
        rate(),
        REVISION,
        Some(weighted(0.25, 8, range.clone())),
    );
    assert_eq!(
        stale.bass_weighted(range.clone(), REVISION, THRESHOLD_DB),
        None
    );
    let bass_only = publication(
        energy,
        Some(grid(Some(four_four()), REVISION)),
        Some(Duration::ZERO),
        full(),
        rate(),
        REVISION,
        None,
    );
    assert_eq!(
        bass_only.bass_occupancy(range.clone(), THRESHOLD_DB),
        Some(1.0)
    );
    assert_eq!(bass_only.bass_weighted(range, REVISION, THRESHOLD_DB), None);
}

#[kithara::test]
fn weighted_join_keeps_geometry_revision_across_later_publications() {
    let analysis = publication(
        map(&sustained_lows(), full(), ChannelLayout::STEREO),
        Some(grid(Some(four_four()), REVISION)),
        Some(Duration::ZERO),
        full(),
        rate(),
        REVISION + 1,
        Some(weighted(0.25, REVISION, 0..200)),
    );
    let (occupancy, power) = analysis
        .bass_weighted(0..200, REVISION, THRESHOLD_DB)
        .expect("same geometry in a later publication");
    assert_eq!(occupancy, Some(1.0));
    assert_eq!(power.power(), Some(0.25));
}

#[kithara::test]
fn nonintegral_media_times_share_exact_frame_boundaries_and_weighted_ranges() {
    let source_rate = NonZeroU32::new(48_000).expect("source rate");
    let bounds = vec![1..96_001, 96_001..192_001];
    let mut raw = grid(Some(four_four()), REVISION).as_raw().clone();
    raw.duration = Some(4.1);
    for beat in &mut raw.beats {
        let ordinal = u32::try_from(beat.ordinal).expect("fixture ordinal");
        beat.at = f64::from(ordinal * 24_000 + 1) / 48_000.0;
    }
    let energy = EnergyMap::new(
        source_rate,
        Some(ChannelLayout::STEREO),
        4,
        source_rate,
        -72.0..0.0,
        vec![bin(LOUD, LOUD); 5],
        coverage(std::iter::once(0..240_000)),
    )
    .expect("native energy");
    let bars = bounds
        .iter()
        .cloned()
        .map(|range| WeightedPower::new(range, Some(0.25), 2).expect("native bar"))
        .collect();
    let windows = (30..=40_u64)
        .map(|step| {
            let end = step * 4_800;
            WeightedPower::new(end - 144_000..end, Some(0.25), 2).expect("native window")
        })
        .collect();
    let weighted = WeightedLoudness::new(
        source_rate,
        ChannelLayout::STEREO,
        REVISION,
        192_001,
        bars,
        windows,
    )
    .expect("native weighted series");
    let analysis = TrackAnalysis::builder()
        .token("bass-fractional-frame-v1".into())
        .source_sample_rate(source_rate)
        .extent(240_000)
        .revision(REVISION)
        .media_origin(Duration::ZERO)
        .coverage(coverage(std::iter::once(0..240_000)))
        .energy(energy)
        .weighted_loudness(weighted)
        .grid(BeatGridModel::try_from(raw).expect("fractional media geometry"))
        .build();
    let (_, measured) = analysis.bass_per_bar(THRESHOLD_DB).expect("confirmed bars");
    assert_eq!(measured[0].0.end, measured[1].0.start);
    assert_eq!(
        measured
            .iter()
            .map(|(range, _)| range.clone())
            .collect::<Vec<_>>(),
        bounds
    );
    for (range, occupancy) in measured {
        assert_eq!(occupancy, Some(1.0));
        let (_, power) = analysis
            .bass_weighted(range.clone(), REVISION, THRESHOLD_DB)
            .expect("exact native weighted range");
        assert_eq!(power.range(), range);
    }
}

#[kithara::test]
fn extrapolated_downbeats_leave_only_measured_bars_and_keep_windows() {
    let mut raw = grid(Some(four_four()), REVISION).as_raw().clone();
    raw.duration = Some(6.0);
    raw.beats.extend((9..=12_i32).map(|ordinal| GridBeat {
        ordinal: i64::from(ordinal),
        at: f64::from(ordinal) * 0.5,
    }));
    let mut snapshot = crate::BeatSnapshot::new(
        crate::BeatArtifact::new(
            120.0,
            (4..=8_u64)
                .map(|ordinal| (ordinal * 50, Some(1.0)))
                .collect(),
            Vec::new(),
        ),
        crate::BeatState::Final,
        Vec::new(),
    );
    snapshot.set_evidence(Some(crate::artifact::BeatEvidence::new(
        vec![0..4, 9..13],
        None,
        None,
    )));
    let measured_coverage = coverage(std::iter::once(0..700));
    let analysis = TrackAnalysis::builder()
        .token("bass-extrapolated-edges-v1".into())
        .source_sample_rate(rate())
        .extent(700)
        .revision(REVISION)
        .media_origin(Duration::ZERO)
        .coverage(measured_coverage.clone())
        .energy(map(&[LOUD; 28], measured_coverage, ChannelLayout::STEREO))
        .grid(BeatGridModel::try_from(raw).expect("edge geometry"))
        .beat(snapshot)
        .build_snapshot();
    assert_eq!(
        analysis.bass_per_bar(THRESHOLD_DB),
        Some((REVISION, vec![(200..400, Some(1.0))]))
    );
    assert_eq!(analysis.bass_occupancy(0..200, THRESHOLD_DB), Some(1.0));
    assert_eq!(
        analysis.bass_windows(0..25).collect::<Vec<_>>(),
        vec![(0..25, 0.0)]
    );
}
