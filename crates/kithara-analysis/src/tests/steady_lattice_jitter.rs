use std::num::{NonZeroU16, NonZeroU32};

use kithara_platform::time::Duration;
use kithara_signal::SessionFrame;
use kithara_sync::{
    SessionBeat, SourceGrid, SpeedCurve, Tempo, TempoStep, TempoTrajectory, speed_curve,
};
use kithara_test_utils::kithara;
use num_traits::ToPrimitive;

use crate::{
    AnalysisFingerprint, BeatArtifact, BeatSnapshot, BeatState, GridSupportClass, TrackAnalysis,
};

const RATE: u32 = 48_000;
const DETECTOR_HZ: u32 = 50;
const OBSERVED: u32 = 80;
const HELD_OUT: u32 = 32;
const STEP_LIMIT_SECONDS: f64 = 2e-9;
const ONSET_LIMIT_SECONDS: f64 = 0.015;

fn onset(ordinal: u32) -> f64 {
    2.007 + f64::from(ordinal) * 60.0 / 127.14
}

fn quantized_track(rate: NonZeroU32) -> TrackAnalysis {
    let marks = (0..OBSERVED)
        .map(|ordinal| {
            let tick = (onset(ordinal) * f64::from(DETECTOR_HZ))
                .round()
                .to_u64()
                .expect("50 Hz tick");
            (tick * u64::from(rate.get() / DETECTOR_HZ), Some(1.0))
        })
        .collect();
    let extent = 55 * u64::from(rate.get());
    TrackAnalysis::builder()
        .token("steady-jitter-v1".into())
        .revision(1)
        .source_sample_rate(rate)
        .media_origin(Duration::ZERO)
        .extent(extent)
        .coverage(std::iter::once(0..extent).collect())
        .settled(true)
        .fingerprint(
            AnalysisFingerprint::builder()
                .beat("steady-jitter:50hz:v1")
                .build(),
        )
        .beat(BeatSnapshot::new(
            BeatArtifact::new(127.0, marks, Vec::new()),
            BeatState::Final,
            Vec::new(),
        ))
        .build()
}

fn advance(curve: &SpeedCurve, frames: u32) -> f64 {
    match curve {
        SpeedCurve::Constant(speed) => f64::from(*speed) * f64::from(frames),
        SpeedCurve::Approach(law) => {
            assert_eq!(law.time_constant(), 0.0);
            assert_eq!(law.initial(), law.target());
            law.advance(f64::from(frames)).expect("source advance")
        }
        other => panic!("expected one constant speed, got {other:?}"),
    }
}

#[kithara::test]
fn quantized_127_14_source_advance_tracks_every_fitted_beat_and_held_out_onset() {
    let rate = NonZeroU32::new(RATE).expect("nonzero sample rate");
    let track = quantized_track(rate);
    let marks = track.beat().expect("measured beats").artifact().beats();
    assert_eq!(marks.len(), usize::try_from(OBSERVED).expect("beat count"));
    for ticks in [23, 24] {
        let gap = ticks * u64::from(RATE / DETECTOR_HZ);
        assert!(marks.windows(2).any(|pair| pair[1] - pair[0] == gap));
    }
    assert_eq!(
        track.grid_support().classification(),
        GridSupportClass::Steady
    );
    let grid = track.grid().expect("published grid");
    let beats = &grid.as_raw().beats;
    let start = beats.partition_point(|beat| beat.ordinal < 0);
    let cue = Duration::try_from_secs_f64(beats[start].at).expect("fitted cue");
    let source = SourceGrid::new(grid.geometry(), rate, track.extent(), true).expect("source grid");
    let host = TempoTrajectory::new(
        TempoStep {
            frame: SessionFrame::new(0),
            beat: SessionBeat::default(),
            tempo: Tempo::new(120.0).expect("host tempo"),
        },
        NonZeroU16::new(4).expect("meter"),
        rate,
    );
    let frames_per_beat = RATE / 2;
    let horizon = u64::from((OBSERVED + HELD_OUT) * frames_per_beat);
    let (curve, _) = speed_curve(&host, &source, cue, SessionFrame::new(0), None, horizon)
        .expect("full source law");
    for ordinal in 0..OBSERVED + HELD_OUT {
        let elapsed = ordinal * frames_per_beat;
        let position = cue.as_secs_f64() + advance(&curve, elapsed) / f64::from(RATE);
        let mapped = source
            .frame_at_beat(f64::from(ordinal))
            .expect("source beat")
            / f64::from(RATE);
        assert!(
            (position - mapped).abs() <= STEP_LIMIT_SECONDS,
            "source beat {ordinal}"
        );
        assert!(
            (position - onset(ordinal)).abs() <= ONSET_LIMIT_SECONDS,
            "onset {ordinal}"
        );
        if ordinal < OBSERVED {
            let beat = beats[start + usize::try_from(ordinal).expect("beat index")];
            assert_eq!(beat.ordinal, i64::from(ordinal));
            assert!(
                (beat.at - position).abs() <= STEP_LIMIT_SECONDS,
                "public beat {ordinal}"
            );
        }
    }
}
