use std::{
    iter,
    num::{NonZeroU16, NonZeroU32},
};

use kithara_platform::time::Duration;
use kithara_signal::{ChannelLayout, Speakers};
use kithara_test_utils::{Xorshift64, kithara};

use crate::{
    AnalysisFingerprint, BeatGridModel, BeatGridState, EnergyMap, GridBeat, Meter, RangeSet,
    RawBeatGrid, TrackAnalysis,
    blob::{
        Reader, Writer,
        energy::{read_layout, write_layout},
    },
};

/// A four-band bin whose five measured channels all read `level`.
const fn bin(level: u8) -> [u8; EnergyMap::CHANNELS] {
    [level, level, level, level, level, 0]
}

#[kithara::test]
fn energy_ranges_preserve_missing_silence_and_power_averaging() {
    let coverage: RangeSet<_> = [0..100, 200..400].into_iter().collect();
    let map = EnergyMap::new(
        NonZeroU32::new(100).expect("rate"),
        Some(ChannelLayout::STEREO),
        4,
        NonZeroU32::new(100).expect("step"),
        -72.0..0.0,
        vec![bin(0), bin(255), bin(255), bin(0)],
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
    let map = EnergyMap::new(
        rate,
        Some(ChannelLayout::STEREO),
        5,
        step,
        -72.0..0.0,
        frames,
        coverage.clone(),
    )
    .expect("valid map");
    let track = TrackAnalysis::builder()
        .token("energy-corpus".into())
        .source_sample_rate(rate)
        .extent(11_520_000)
        .revision(1)
        .settled(true)
        .coverage(coverage)
        .fingerprint(
            AnalysisFingerprint::builder()
                .energy("energy:lr4:w4:v3")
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
        Some(ChannelLayout::STEREO),
        4,
        NonZeroU32::new(100).expect("step"),
        -72.0..0.0,
        vec![bin(0), bin(255), bin(255), bin(0), bin(0)],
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
        vec![Some(vec![0.0; 5]), Some(vec![-72.0; 5])]
    );
}

#[kithara::test]
fn an_energy_document_rejects_a_conflicting_source_axis() {
    let rate = NonZeroU32::new(100).expect("rate");
    let coverage: RangeSet<_> = iter::once(0..100).collect();
    let map = EnergyMap::new(
        rate,
        Some(ChannelLayout::STEREO),
        4,
        rate,
        -72.0..0.0,
        vec![bin(128)],
        coverage.clone(),
    )
    .expect("map");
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

#[kithara::test]
fn energy_layout_provenance_round_trips_and_gates_measured_ranges() {
    let rate = NonZeroU32::new(100).expect("rate");
    let coverage: RangeSet<_> = [0..100, 200..300].into_iter().collect();
    let surround = ChannelLayout::from_speakers([
        Speakers::FRONT_LEFT | Speakers::FRONT_RIGHT,
        Speakers::FRONT_CENTER | Speakers::LFE,
        Speakers::BACK_LEFT | Speakers::BACK_RIGHT,
    ])
    .expect("5.1");
    let map = |layout, coverage: &RangeSet<u64>| {
        EnergyMap::new(
            rate,
            layout,
            4,
            rate,
            -72.0..0.0,
            vec![bin(0), bin(9), bin(255)],
            coverage.clone(),
        )
    };
    for layout in [
        ChannelLayout::MONO,
        ChannelLayout::STEREO,
        ChannelLayout::unspecified(1),
        ChannelLayout::unspecified(2),
    ] {
        let energy = map(Some(layout), &coverage).expect("native layout");
        let track = TrackAnalysis::builder()
            .token("layout".into())
            .source_sample_rate(rate)
            .extent(300)
            .revision(1)
            .settled(true)
            .coverage(coverage.clone())
            .energy(energy.clone())
            .build();
        let mut bytes = Vec::new();
        track.write_to(&mut bytes).expect("document");
        let read = TrackAnalysis::try_from(bytes.as_slice()).expect("reader");
        let read = read.energy().expect("energy");
        assert_eq!(read, &energy);
        assert_eq!(read.channel_layout(), Some(layout));
        assert_eq!(read.band_db(0, 0), Some(-72.0));
        assert_eq!(read.band_db(0, 1), None);
    }
    for layout in [None, Some(ChannelLayout::unspecified(6)), Some(surround)] {
        assert!(matches!(
            map(layout, &coverage),
            Err(crate::BlobError::Corrupt)
        ));
    }
    let pending = map(None, &RangeSet::new()).expect("nothing admitted yet");
    let track = TrackAnalysis::builder()
        .token("pending".into())
        .source_sample_rate(rate)
        .extent(300)
        .revision(1)
        .settled(false)
        .coverage(RangeSet::new())
        .energy(pending.clone())
        .build();
    let mut bytes = Vec::new();
    track.write_to(&mut bytes).expect("document");
    let read = TrackAnalysis::try_from(bytes.as_slice()).expect("reader");
    assert_eq!(read.energy(), Some(&pending));
    assert_eq!(pending.channel_layout(), None);
    let unmeasured = map(Some(surround), &RangeSet::new()).expect("refused source");
    assert_eq!(unmeasured.channel_layout(), Some(surround));
    assert_eq!(unmeasured.mean_db_in_range(0.0..3.0), None);
    assert!(matches!(
        map(Some(ChannelLayout::unspecified(0)), &RangeSet::new()),
        Err(crate::BlobError::Corrupt)
    ));
}

#[kithara::test]
fn energy_layout_wire_rejects_empty_unknown_and_foreign_tags() {
    let surround = ChannelLayout::from_speakers([
        Speakers::FRONT_LEFT | Speakers::FRONT_RIGHT | Speakers::FRONT_CENTER,
        Speakers::LFE | Speakers::BACK_LEFT | Speakers::BACK_RIGHT,
    ])
    .expect("5.1");
    for layout in [
        None,
        Some(ChannelLayout::MONO),
        Some(ChannelLayout::unspecified(6)),
        Some(surround),
    ] {
        let mut bytes = Vec::new();
        write_layout(&mut Writer::new(&mut bytes), layout);
        let mut reader = Reader::new(&bytes);
        assert_eq!(read_layout(&mut reader).expect("layout"), layout);
        assert_eq!(reader.remaining(), 0);
    }
    for (tag, value) in [(1, 0), (1, 1 << 8), (2, 0), (3, 2)] {
        let mut bytes = Vec::new();
        let mut writer = Writer::new(&mut bytes);
        writer.write_u8(tag);
        writer.write_u16(value);
        assert!(matches!(
            read_layout(&mut Reader::new(&bytes)),
            Err(crate::BlobError::Corrupt)
        ));
    }
}
