use std::{
    iter,
    num::{NonZeroU16, NonZeroU32},
};

use kithara_platform::time::Duration;
use kithara_test_utils::{Xorshift64, kithara};

use crate::{
    AnalysisFingerprint, BeatGridModel, BeatGridState, EnergyMap, GridBeat, Meter, RangeSet,
    RawBeatGrid, TrackAnalysis,
};

#[kithara::test]
fn energy_ranges_preserve_missing_silence_and_power_averaging() {
    let coverage: RangeSet<_> = [0..100, 200..400].into_iter().collect();
    let map = EnergyMap::new(
        NonZeroU32::new(100).expect("rate"),
        NonZeroU32::new(100).expect("step"),
        -72.0..0.0,
        vec![[0; 5], [255; 5], [255; 5], [0; 5]],
        coverage,
    )
    .expect("map");
    assert_eq!(map.band_db(0, 0), Some(-72.0));
    assert_eq!(map.band_db(0, 1), None);
    assert_eq!(map.mean_db_in_range(1.0..2.0), None);
    let mean = map.mean_db_in_range(2.0..4.0).expect("covered range");
    assert!((mean[0] + 3.0103).abs() < 0.001);
    assert_eq!(map.mean_db_in_range(f64::NAN..4.0), None);
    assert_eq!(map.band_db(5, 0), None);
}

#[kithara::test]
fn a_seed_1770_high_entropy_map_round_trips_above_the_corpus_budget() {
    let rate = NonZeroU32::new(48_000).expect("rate");
    let step = NonZeroU32::new(12_288).expect("step");
    let coverage: RangeSet<_> = iter::once(0..11_520_000).collect();
    let mut random = Xorshift64::new(1770);
    let frames = (0..938)
        .map(|_| std::array::from_fn(|_| random.next_u64().to_le_bytes()[0]))
        .collect();
    let map = EnergyMap::new(rate, step, -72.0..0.0, frames, coverage.clone()).expect("valid map");
    let track = TrackAnalysis::builder()
        .token("energy-corpus".into())
        .source_sample_rate(rate)
        .extent(11_520_000)
        .revision(1)
        .settled(true)
        .coverage(coverage)
        .fingerprint(
            AnalysisFingerprint::builder()
                .energy("energy:lr4:w4:v1")
                .build(),
        )
        .energy(map.clone())
        .build();
    let mut bytes = Vec::new();
    track
        .write_to(&mut bytes)
        .expect("valid high-entropy document");
    assert!(bytes.len() > 3072);
    let read = TrackAnalysis::try_from(bytes.as_slice()).expect("reader accepts the document");
    assert_eq!(read.energy(), Some(&map));
}

#[kithara::test]
fn bar_queries_translate_media_zero_to_the_source_axis() {
    let coverage = iter::once(0..500).collect();
    let map = EnergyMap::new(
        NonZeroU32::new(100).expect("rate"),
        NonZeroU32::new(100).expect("step"),
        -72.0..0.0,
        vec![[0; 5], [255; 5], [255; 5], [0; 5], [0; 5]],
        coverage,
    )
    .expect("map");
    let grid = BeatGridModel::try_from(RawBeatGrid {
        state: BeatGridState::Final,
        duration: Some(4.0),
        meter: Some(Meter {
            beats_per_bar: NonZeroU16::new(4).expect("meter"),
            origin_beat_ordinal: 0,
        }),
        model_id: "energy-test".into(),
        beats: (0..=8_i32)
            .map(|ordinal| GridBeat {
                ordinal: i64::from(ordinal),
                at: f64::from(ordinal) * 0.5,
            })
            .collect(),
        bpm: 120.0,
        schema_version: 1,
        revision: 1,
    })
    .expect("grid");
    assert_eq!(
        map.energy_per_bar(&grid, Duration::from_secs(1)),
        vec![Some([0.0; 5]), Some([-72.0; 5])]
    );
}

#[kithara::test]
fn an_energy_document_rejects_a_conflicting_source_axis() {
    let rate = NonZeroU32::new(100).expect("rate");
    let coverage: RangeSet<_> = iter::once(0..100).collect();
    let map =
        EnergyMap::new(rate, rate, -72.0..0.0, vec![[128; 5]], coverage.clone()).expect("map");
    let track = TrackAnalysis::builder()
        .token("axis".into())
        .source_sample_rate(NonZeroU32::new(200).expect("other rate"))
        .extent(100)
        .revision(1)
        .settled(true)
        .coverage(coverage)
        .energy(map)
        .build();
    assert!(matches!(
        track.write_to(&mut Vec::new()),
        Err(crate::BlobError::Corrupt)
    ));
}
