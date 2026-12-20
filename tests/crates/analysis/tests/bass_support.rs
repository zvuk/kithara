//! Public bass queries use measured source frames at 100 Hz.
//! One 25-frame low-band pulse occupies one eighth of a 200-frame bar.

use std::num::{NonZeroU16, NonZeroU32};

use kithara::{
    analysis::{
        BassBarOccupancy, BeatGridModel, BeatGridState, EnergyMap, GRID_SCHEMA_VERSION, GridBeat,
        Meter, RawBeatGrid, TrackAnalysis,
    },
    platform::time::Duration,
    signal::ChannelLayout,
};
use kithara_integration_tests::kithara;

#[kithara::test]
fn public_bass_queries_keep_measured_bars_separate_from_weighted_evidence() {
    let rate = NonZeroU32::new(100).expect("source rate");
    let coverage = std::iter::once(0..200).collect();
    let grid = BeatGridModel::try_from(RawBeatGrid {
        state: BeatGridState::Final,
        duration: Some(2.0),
        meter: Some(Meter {
            beats_per_bar: NonZeroU16::new(4).expect("meter"),
            origin_beat_ordinal: 0,
        }),
        model_id: "public-bass".into(),
        beats: (0..=4_i32)
            .map(|ordinal| GridBeat {
                ordinal: i64::from(ordinal),
                at: f64::from(ordinal) * 0.5,
            })
            .collect(),
        bpm: 120.0,
        schema_version: GRID_SCHEMA_VERSION,
        revision: 9,
    })
    .expect("confirmed grid");
    let energy = EnergyMap::new(
        rate,
        Some(ChannelLayout::MONO),
        4,
        NonZeroU32::new(25).expect("window step"),
        -72.0..0.0,
        (0..8)
            .map(|window| [255, if window == 0 { 255 } else { 0 }, 0, 0, 0, 0])
            .collect(),
        coverage,
    )
    .expect("measured energy");
    let analysis = TrackAnalysis::builder()
        .token("public-bass".into())
        .source_sample_rate(rate)
        .media_origin(Duration::ZERO)
        .extent(200)
        .revision(9)
        .coverage(std::iter::once(0..200).collect())
        .grid(grid)
        .energy(energy)
        .build();
    let expected: Vec<BassBarOccupancy> = vec![(0..200, Some(0.125))];
    assert_eq!(analysis.bass_per_bar(-36.0), Some((9, expected)));
    assert_eq!(analysis.bass_occupancy(0..200, -36.0), Some(0.125));
    assert!(analysis.bass_weighted(0..200, 9, -36.0).is_none());
    assert!(analysis.weighted_loudness().is_none());
}
