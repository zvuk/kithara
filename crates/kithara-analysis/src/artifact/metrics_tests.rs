use std::{iter, num::NonZeroU32};

use kithara_test_utils::kithara;

use crate::{ActiveBounds, AnalysisFingerprint, LoudnessSummary, TrackAnalysis};

#[kithara::test]
fn dj_metric_sections_round_trip_with_and_without_loudness_range() {
    for lra in [None, Some(3.25)] {
        let loudness = LoudnessSummary::new(-16.98, -16.9897, lra).expect("finite summary");
        let bounds = ActiveBounds::new(300, 599, -48.0).expect("source bounds");
        let tags = AnalysisFingerprint::builder()
            .loudness("r128:tp4:v1")
            .bounds("active:rms48:v1")
            .build();
        let track = TrackAnalysis::builder()
            .token("metrics".into())
            .source_sample_rate(NonZeroU32::new(100).expect("rate"))
            .extent(1000)
            .coverage(iter::once(0..1000).collect())
            .revision(1)
            .settled(true)
            .fingerprint(tags.clone())
            .loudness(loudness)
            .active_bounds(bounds)
            .build();
        let mut bytes = Vec::new();
        track.write_to(&mut bytes).expect("v1 writer");
        let read = TrackAnalysis::try_from(bytes.as_slice()).expect("engine-free v1 reader");
        assert_eq!(read.loudness(), Some(loudness));
        assert_eq!(read.active_bounds(), Some(bounds));
        assert_eq!(read.fingerprint(), &tags);
        let mut section = Vec::new();
        loudness.write_section(&mut section);
        assert_eq!(section.len(), if lra.is_some() { 16 } else { 12 });
        section.clear();
        bounds.write_section(&mut section);
        assert_eq!(section.len(), 20);
    }
}

#[kithara::test]
fn dj_metric_values_refuse_nonfinite_or_inconsistent_claims() {
    for value in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
        assert!(LoudnessSummary::new(value, -1.0, None).is_err());
        assert!(LoudnessSummary::new(-14.0, value, None).is_err());
        assert!(LoudnessSummary::new(-14.0, -1.0, Some(value)).is_err());
        assert!(ActiveBounds::new(0, 100, value).is_err());
    }
    assert!(LoudnessSummary::new(-14.0, -1.0, Some(-0.1)).is_err());
    assert!(
        LoudnessSummary::new(-14.0, 1.8, None).is_ok(),
        "intersample overload is representable"
    );
    assert!(ActiveBounds::new(100, 99, -48.0).is_err());
}
