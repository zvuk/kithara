use std::{
    io::Write,
    iter,
    num::{NonZeroU32, NonZeroU64},
    process::{Command, Stdio},
};

use kithara_signal::ChannelLayout;
use kithara_test_utils::{Xorshift64, kithara};

use crate::{
    ActiveBounds, AnalysisFingerprint, Bucket, EnergyMap, KeyEstimate, LoudnessSummary, MusicalKey,
    RangeSet, TrackAnalysis, Waveform,
};

pub(super) fn gzip_len(input: &str) -> usize {
    let mut child = Command::new("gzip")
        .args(["-6", "-n", "-c"])
        .env_remove("GZIP")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("gzip executable");
    child
        .stdin
        .take()
        .expect("gzip stdin")
        .write_all(input.as_bytes())
        .expect("gzip input");
    let output = child.wait_with_output().expect("complete gzip stream");
    assert!(output.status.success());
    assert_eq!(&output.stdout[..8], &[31, 139, 8, 0, 0, 0, 0, 0]);
    output.stdout.len()
}

pub(super) fn parity(track: &TrackAnalysis) -> String {
    let mut bytes = Vec::new();
    track.write_to(&mut bytes).expect("binary v1");
    let binary = TrackAnalysis::try_from(bytes.as_slice()).expect("binary snapshot");
    let json = track.to_json(crate::JsonFields::all()).expect("JSON v1");
    let restored = TrackAnalysis::from_json(&json).expect("JSON snapshot");
    assert_eq!(
        restored.source_sample_rate(),
        Some(binary.source_sample_rate())
    );
    assert_eq!(restored.token(), binary.token());
    assert_eq!(restored.media_origin(), binary.media_origin());
    assert_eq!(restored.extent(), binary.extent());
    assert_eq!(restored.coverage(), binary.coverage());
    assert_eq!(restored.is_complete(), binary.is_complete());
    assert_eq!(restored.is_settled(), binary.is_settled());
    assert_eq!(restored.revision(), binary.revision());
    assert_eq!(restored.fingerprint(), binary.fingerprint());
    assert_eq!(restored.grid(), binary.grid());
    assert_eq!(restored.grid_confidence(), binary.grid_confidence());
    assert_eq!(restored.key(), binary.key());
    assert_eq!(restored.energy(), binary.energy());
    assert_eq!(restored.loudness(), binary.loudness());
    assert_eq!(restored.active_bounds(), binary.active_bounds());
    assert_eq!(restored.waveform(), binary.waveform());
    assert_eq!(
        restored
            .to_json(crate::JsonFields::all())
            .expect("canonical JSON"),
        json
    );
    json
}

#[kithara::test]
fn binary_and_json_retain_overview_and_partial_coverage() {
    let rate = NonZeroU32::new(100).expect("rate");
    let waveform = Waveform::try_new(
        (0..=255).map(|i| Bucket::from([i; 8])).collect(),
        NonZeroU64::MIN,
    )
    .expect("overview");
    let energy = EnergyMap::new(
        rate,
        Some(ChannelLayout::MONO),
        4,
        rate,
        -72.0..0.0,
        vec![[1, 2, 3, 4, 5, 0]; 3],
        [0..90, 160..256].into_iter().collect(),
    )
    .expect("energy");
    let grid = serde_json::from_value(serde_json::json!({
        "v":1, "state":"final", "model":"overview", "rev":3, "bpm":120.0,
        "dur":2.56, "meter":[4,0], "beats":[[0,0.0,0.5,6]]
    }))
    .expect("grid");
    let track = TrackAnalysis::builder()
        .token("overview".into())
        .grid(grid)
        .grid_confidence(0.625)
        .energy(energy)
        .source_sample_rate(rate)
        .revision(3)
        .extent(256)
        .coverage([0..100, 150..256].into_iter().collect())
        .waveform(waveform)
        .key(
            KeyEstimate::new(MusicalKey::from_camelot("8A").expect("key"), -0.5).expect("strength"),
        )
        .loudness(LoudnessSummary::new(-15.5, 0.1, None).expect("loudness"))
        .active_bounds(ActiveBounds::new(3, 250, -48.0).expect("bounds"))
        .build();
    parity(&track);
}

#[kithara::test(native)]
fn entropy_is_not_a_reader_limit() {
    let rate = NonZeroU32::new(48_000).expect("rate");
    let step = NonZeroU32::new(12_288).expect("step");
    let coverage: RangeSet<_> = iter::once(0..11_520_000).collect();
    let mut random = Xorshift64::new(1770);
    let values = (0..938)
        .map(|_| {
            let mut frame = [0; EnergyMap::CHANNELS];
            for sample in &mut frame[..5] {
                *sample = random.next_u64().to_le_bytes()[0];
            }
            frame
        })
        .collect();
    let map = EnergyMap::new(
        rate,
        Some(ChannelLayout::STEREO),
        4,
        step,
        -72.0..0.0,
        values,
        coverage.clone(),
    )
    .expect("five planes");
    let track = TrackAnalysis::builder()
        .token("energy-corpus".into())
        .source_sample_rate(rate)
        .revision(1)
        .extent(11_520_000)
        .settled(true)
        .coverage(coverage)
        .fingerprint(
            AnalysisFingerprint::builder()
                .energy("energy:lr4:w4:v3")
                .build(),
        )
        .energy(map)
        .build();
    let json = parity(&track);
    assert!(gzip_len(&json) > 3072);
    let restored = TrackAnalysis::from_json(&json).expect("large map");
    assert_eq!(restored.energy(), track.energy());
    assert_eq!(restored.energy().expect("energy").step_frames(), step);
}
