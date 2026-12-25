use std::num::NonZeroU32;

use kithara_platform::time::Duration;
use kithara_signal::{ExponentialApproach, SessionFrame};
use kithara_test_utils::kithara;
use num_traits::ToPrimitive;

use super::{
    Correction, CorrectionOffset, Coverage, Interval, SourceGrid, SourceGridError, Span,
    bridge_source_law, curve,
};
use crate::{SpeedCurve, TrackBeat, TrackGrid};

fn reference_by_frame(grid: &SourceGrid, frame: f64) -> Option<&Interval> {
    if !frame.is_finite()
        || frame < 0.0
        || grid
            .decoded_frames
            .and_then(|frames| frames.to_f64())
            .is_some_and(|end| frame > end)
    {
        return None;
    }
    grid.intervals
        .partition_point(|interval| *interval.frames.start() <= frame)
        .checked_sub(1)
        .and_then(|index| grid.intervals.get(index))
        .filter(|interval| interval.frames.contains(&frame))
}

fn reference_by_beat(grid: &SourceGrid, beat: f64) -> Option<&Interval> {
    if !beat.is_finite() {
        return None;
    }
    grid.intervals
        .partition_point(|interval| *interval.beats.start() <= beat)
        .checked_sub(1)
        .and_then(|index| grid.intervals.get(index))
        .filter(|interval| interval.beats.contains(&beat))
}

fn reference_maximum(grid: &SourceGrid) -> Option<f64> {
    let mut frame = grid.observed.as_ref()?.start().as_secs_f64() * f64::from(grid.rate.get());
    let mut maximum: f64 = 0.0;
    loop {
        maximum = maximum.max(60.0 / reference_by_frame(grid, frame)?.bpm(grid.rate)?);
        let interval = reference_by_frame(grid, frame)?;
        let end = *interval.frames.end();
        let Some(next) = reference_by_frame(grid, end) else {
            return Some(maximum);
        };
        if *next.frames.end() == end {
            return Some(maximum);
        }
        frame = end;
    }
}

fn reference_interval(grid: &SourceGrid, beat: f64) -> Option<(f64, Option<f64>)> {
    let mut interval = reference_by_beat(grid, beat)?;
    let slope = 60.0 / interval.bpm(grid.rate)?;
    loop {
        let end = *interval.frames.end();
        let next = reference_by_frame(grid, end)?;
        if *next.frames.end() == end {
            return Some((slope, None));
        }
        if 60.0 / next.bpm(grid.rate)? != slope {
            return Some((slope, Some(reference_by_frame(grid, end)?.beat_at(end)?)));
        }
        interval = next;
    }
}

fn bounds(interval: &Interval) -> [u64; 4] {
    [
        interval.frames.start().to_bits(),
        interval.frames.end().to_bits(),
        interval.beats.start().to_bits(),
        interval.beats.end().to_bits(),
    ]
}

fn compare_reference(grid: &SourceGrid) {
    assert_eq!(
        grid.maximum_slope().map(f64::to_bits),
        reference_maximum(grid).map(f64::to_bits)
    );
    let boundaries = grid.intervals.iter().flat_map(|interval| {
        [
            *interval.frames.start(),
            *interval.frames.end(),
            (interval.frames.start() + interval.frames.end()) / 2.0,
            *interval.beats.start(),
            *interval.beats.end(),
            (interval.beats.start() + interval.beats.end()) / 2.0,
        ]
    });
    for value in boundaries.chain([-0.0, 0.0, -1.0, f64::NAN, f64::INFINITY, f64::NEG_INFINITY]) {
        for query in [value.next_down(), value, value.next_up()] {
            assert_eq!(
                grid.interval_at(query)
                    .map(|(slope, end)| (slope.to_bits(), end.map(f64::to_bits))),
                reference_interval(grid, query)
                    .map(|(slope, end)| (slope.to_bits(), end.map(f64::to_bits))),
                "beat {query:?}: {grid:?}"
            );
            assert_eq!(
                grid.interval_at_frame(query).map(|(frames, beats)| [
                    frames.start().to_bits(),
                    frames.end().to_bits(),
                    beats.start().to_bits(),
                    beats.end().to_bits(),
                ]),
                reference_by_frame(grid, query).map(bounds),
                "frame {query:?}: {grid:?}"
            );
            assert_eq!(
                grid.interval_at_beat(query).map(|(frames, beats)| [
                    frames.start().to_bits(),
                    frames.end().to_bits(),
                    beats.start().to_bits(),
                    beats.end().to_bits(),
                ]),
                reference_by_beat(grid, query).map(bounds),
                "public beat {query:?}: {grid:?}"
            );
        }
    }
}

#[kithara::test]
fn source_traversals_preserve_every_affine_seam_and_incomplete_axis() {
    let markers: &[&[(f64, i64)]] = &[
        &[],
        &[(0.0, 0)],
        &[(1.0, -2)],
        &[(0.0, 0), (0.5, 1), (1.0, 2), (1.75, 3), (2.5, 4), (3.0, 5)],
        &[
            (0.125, -4),
            (0.5, -2),
            (1.375, -1),
            (2.0, 3),
            (3.5, 6),
            (7.0, 14),
        ],
        &[
            (0.0, 0),
            (1.0, 1),
            (2.0_f64.next_up(), 2),
            (3.0_f64.next_up(), 3),
        ],
    ];
    for points in markers {
        for rate in [
            NonZeroU32::MIN,
            NonZeroU32::new(44_100).expect("rate"),
            NonZeroU32::new(48_000).expect("rate"),
        ] {
            for bpm in [30.0, 120.0, 132.0] {
                for duration in [None, Some(8.0)] {
                    let model = TrackGrid::new(
                        points
                            .iter()
                            .map(|&(at, ordinal)| TrackBeat { at, ordinal })
                            .collect(),
                        Vec::new(),
                        None,
                        bpm,
                        duration,
                    )
                    .expect("valid sparse source markers");
                    for decoded_frames in [None, Some(8 * u64::from(rate.get()))] {
                        for complete in [false, true] {
                            let source = SourceGrid::new(&model, rate, decoded_frames, complete);
                            if complete && decoded_frames.is_none() {
                                assert_eq!(source.err(), Some(SourceGridError::IncompleteAxis));
                            } else {
                                compare_reference(&source.expect("representable source geometry"));
                            }
                        }
                    }
                }
            }
        }
    }
}

#[kithara::test]
fn an_uncovered_gap_ends_the_connected_source_law() {
    let source = SourceGrid {
        intervals: vec![
            Interval {
                frames: 0.0..=1.0,
                beats: 0.0..=1.0,
                lattice: None,
            },
            Interval {
                frames: 2.0..=3.0,
                beats: 2.0..=3.0,
                lattice: None,
            },
        ],
        rate: NonZeroU32::MIN,
        observed: Some(Duration::ZERO..=Duration::from_secs(3)),
        meter: None,
        complete: false,
        decoded_frames: None,
    };
    compare_reference(&source);
    assert_eq!(source.maximum_slope(), Some(1.0));
    assert_eq!(source.interval_at(0.5), Some((1.0, None)));
    assert_eq!(source.interval_at(1.5), None);
}

const RATE: u32 = 48_000;

fn steady_host() -> crate::TempoTrajectory {
    crate::TempoTrajectory::new(
        crate::TempoStep {
            frame: SessionFrame::new(0),
            beat: crate::SessionBeat::default(),
            tempo: crate::Tempo::new(120.0).expect("tempo"),
        },
        std::num::NonZeroU16::new(4).expect("meter"),
        NonZeroU32::new(RATE).expect("rate"),
    )
}

/// A grid whose beat spacing alternates by a few frames, as analysis jitter
/// does, so no two neighbouring intervals share a slope.
fn jittered(beats: i64) -> SourceGrid {
    let mut at = 0_u64;
    let beats = (0..beats)
        .map(|ordinal| {
            let beat = TrackBeat {
                at: at.to_f64().expect("frame") / f64::from(RATE),
                ordinal,
            };
            at += if ordinal % 2 == 0 { 24_000 } else { 24_048 };
            beat
        })
        .collect();
    let model = TrackGrid::new(beats, Vec::new(), None, 120.0, None).expect("jittered grid");
    SourceGrid::new(&model, NonZeroU32::new(RATE).expect("rate"), None, false)
        .expect("source geometry")
}

fn laws(curve: &SpeedCurve) -> Vec<(u64, ExponentialApproach)> {
    match curve {
        SpeedCurve::ApproachSteps(laws) => laws.to_vec(),
        other => panic!("expected stepped laws, received {other:?}"),
    }
}

fn plan(
    source: &SourceGrid,
    correction: Option<&Correction>,
    horizon: u64,
) -> (Vec<(u64, ExponentialApproach)>, u64, Coverage) {
    let (curve, frames, coverage) = curve(
        &steady_host(),
        source,
        0.0,
        Span {
            start: SessionFrame::new(0),
            landing: None,
            horizon,
        },
        &[(0, 0.0)],
        correction,
    )
    .expect("planned source curve");
    (laws(&curve), frames, coverage)
}

/// The bounded plan matches the unbounded plan through its coverage. The law
/// the unbounded plan starts there is the bounded plan's last, starting on
/// the first boundary at or past `reach`.
fn assert_cut(
    bounded: &[(u64, ExponentialApproach)],
    coverage: Coverage,
    unbounded: &[(u64, ExponentialApproach)],
    reach: u64,
) {
    let Coverage::Until(until) = coverage else {
        panic!("a bounded plan inside the grid covers a frame span, got {coverage:?}");
    };
    assert!(until >= reach, "coverage {until} stops before {reach}");
    let prefix: Vec<_> = unbounded
        .iter()
        .copied()
        .take_while(|(at, _)| *at <= until)
        .collect();
    assert_eq!(bounded, prefix.as_slice());
    assert_eq!(bounded.last().map(|(at, _)| *at), Some(until));
    assert!(
        bounded
            .iter()
            .filter(|(at, _)| *at >= reach)
            .all(|(at, _)| *at + 1 >= until),
        "only the bridge into the last law and the last law start past {reach}"
    );
}

#[kithara::test]
fn a_long_grid_is_planned_only_to_the_first_boundary_past_the_horizon() {
    let source = jittered(400);
    let (unbounded, _, end) = plan(&source, None, u64::MAX);
    assert_eq!(end, Coverage::GridEnd);
    assert!(unbounded.len() > 300, "one law per jittered interval");

    let horizon = 4 * u64::from(RATE);
    let (bounded, frames, coverage) = plan(&source, None, horizon);
    assert_eq!(frames, 0);
    assert_cut(&bounded, coverage, &unbounded, horizon);
    assert!(
        bounded.len() < 20,
        "{} laws for a 4 s horizon",
        bounded.len()
    );
}

#[kithara::test]
fn a_long_correction_makes_bounded_progress_before_its_geometry_ends() {
    let source = jittered(100);
    let correction = Correction {
        phase: 0.02,
        starts: 0,
        scale: source.maximum_slope().expect("slope"),
        epsilon: 0.001,
    };
    let (unbounded, whole, _) = plan(&source, Some(&correction), u64::MAX);
    let horizon = u64::from(RATE);
    assert!(whole > 2 * horizon, "the correction outlasts the horizon");

    let (bounded, frames, coverage) = plan(&source, Some(&correction), horizon);
    assert_eq!(frames, horizon);
    assert_eq!(coverage, Coverage::Until(horizon));
    assert_eq!(bounded.last().map(|(at, _)| *at), Some(horizon));
    assert_eq!(bounded.first(), unbounded.first());
    assert!(bounded.len() < unbounded.len());
}

#[kithara::test]
fn a_grid_ending_inside_the_horizon_is_followed_to_its_end() {
    let source = jittered(6);
    let (unbounded, _, _) = plan(&source, None, u64::MAX);
    let (bounded, _, coverage) = plan(&source, None, 60 * u64::from(RATE));
    assert_eq!(coverage, Coverage::GridEnd);
    assert_eq!(bounded, unbounded);
}

#[kithara::test]
fn a_bridge_keeps_native_frame_precision_at_a_rounded_source_beat() {
    let beats = [
        (95, 43.1818125),
        (96, 43.63635416666666),
        (97, 44.090916666666665),
        (98, 44.545458333333336),
        (99, 45.0),
    ]
    .into_iter()
    .map(|(ordinal, at)| TrackBeat { at, ordinal })
    .collect();
    let model = TrackGrid::new(beats, Vec::new(), None, 132.0, None).expect("source grid");
    let source = SourceGrid::new(&model, NonZeroU32::new(RATE).expect("rate"), None, false)
        .expect("source geometry");
    let host = steady_host();
    let law = ExponentialApproach::new(2.0, 2.0, 0.0).expect("Host law");
    for beat in [
        96.99995833333333,
        96.99995833333334,
        96.99995833333336,
        96.99995833333337,
        96.9999583333334,
    ] {
        let (_, speed) = bridge_source_law(
            &source,
            &host,
            SessionFrame::new(0),
            0..1,
            beat,
            law,
            CorrectionOffset::Beat(0.0),
        )
        .expect("crossing source law");
        assert_eq!(speed.to_f32(), Some(0.909125_f32), "source beat {beat:.17}");
    }
}

/// Output frames advanced by stepped laws over `start..end`.
fn advance(laws: &[(u64, ExponentialApproach)], start: u64, end: u64) -> f64 {
    laws.iter()
        .enumerate()
        .skip(
            laws.partition_point(|(at, _)| *at <= start)
                .saturating_sub(1),
        )
        .take_while(|(_, (at, _))| *at < end)
        .filter_map(|(index, (at, law))| {
            let after = laws.get(index + 1).map_or(end, |(next, _)| *next);
            let from = start.max(*at);
            let to = end.min(after);
            (from < to).then(|| {
                law.advance_over(
                    (from - at).to_f64().expect("offset"),
                    (to - from).to_f64().expect("span"),
                )
                .expect("valid law")
            })
        })
        .sum()
}

fn rate_at(laws: &[(u64, ExponentialApproach)], frame: u64) -> f64 {
    let index = laws
        .partition_point(|(at, _)| *at <= frame)
        .checked_sub(1)
        .expect("a law covers the frame");
    let (at, law) = &laws[index];
    law.rate_at((frame - at).to_f64().expect("offset"))
        .expect("valid law")
}

#[kithara::test]
fn a_renewal_from_the_planned_position_continues_the_unbounded_plan() {
    let source = jittered(400);
    let horizon = 4 * u64::from(RATE);
    let (unbounded, _, _) = plan(&source, None, u64::MAX);
    let (first, _, coverage) = plan(&source, None, horizon);
    let Coverage::Until(seam) = coverage else {
        panic!("the first plan stops inside the grid");
    };
    let planned = Duration::from_secs_f64(advance(&first, 0, seam) / f64::from(RATE));
    let (second, _, _) = curve(
        &steady_host(),
        &source,
        planned.as_secs_f64(),
        Span {
            start: SessionFrame::new(i64::try_from(seam).expect("seam")),
            landing: None,
            horizon,
        },
        &[(0, 0.0)],
        None,
    )
    .expect("renewed plan");
    let second = laws(&second);
    for offset in 0..horizon {
        let renewed = rate_at(&second, offset);
        let whole = rate_at(&unbounded, seam + offset);
        assert!(
            (renewed - whole).abs() < 1e-9,
            "rate {offset} past the seam: {renewed} vs {whole}"
        );
        let renewed = advance(&second, 0, offset + 1);
        let whole = advance(&unbounded, seam, seam + offset + 1);
        assert!(
            (renewed - whole).abs() < 1e-3,
            "media frames {offset} past the seam: {renewed} vs {whole}"
        );
    }
}

/// Analytical source clock: 48 kHz, media origin zero, 256 beats. Only the
/// published nanosecond rounding can depart from 127.14 BPM.
#[kithara::test]
fn steady_lattice_clock_rounding_has_one_source_interval() {
    let period = 60.0 / 127.14;
    let make = |changed: bool| {
        let beats = (0..256_i32)
            .map(|ordinal| {
                let at = f64::from(ordinal) * period
                    + if changed && ordinal > 128 {
                        f64::from(ordinal - 128) * 0.001
                    } else {
                        0.0
                    };
                TrackBeat {
                    at: (at * 1e9).round() / 1e9,
                    ordinal: i64::from(ordinal),
                }
            })
            .collect();
        let grid =
            TrackGrid::new(beats, Vec::new(), None, 127.14, None).expect("analytical source grid");
        SourceGrid::new(&grid, NonZeroU32::new(RATE).expect("rate"), None, false)
            .expect("source lattice")
    };
    let source = make(false);
    assert_eq!(source.intervals.len(), 1);
    let (slope, end) = source.interval_at(0.0).expect("one affine source law");
    assert!(end.is_none());
    assert!((slope - period).abs() < 1e-11);
    for ordinal in 0..256_i32 {
        let frame = source
            .frame_at_beat(f64::from(ordinal))
            .expect("supported beat");
        assert!((frame / f64::from(RATE) - f64::from(ordinal) * period).abs() < 1e-9);
    }
    let changed = make(true);
    assert!(changed.intervals.len() > 1, "real drift keeps its geometry");
    assert!(changed.interval_at(0.0).expect("piecewise law").1.is_some());
}

/// Fixture: rate 48 kHz, stated BPM 1e-300, three markers. Later lattice frames
/// overflow, so the source keeps both measured slopes.
#[kithara::test]
fn overflowed_stated_lattice_keeps_piecewise_source_geometry() {
    let beats = vec![
        TrackBeat {
            at: 0.0,
            ordinal: 0,
        },
        TrackBeat {
            at: 1e-280,
            ordinal: 1_000_000_000,
        },
        TrackBeat {
            at: 2e-280,
            ordinal: 1 << 62,
        },
    ];
    let grid =
        TrackGrid::new(beats, Vec::new(), None, 1e-300, None).expect("overflow lattice grid");
    let source = SourceGrid::new(&grid, NonZeroU32::new(RATE).expect("rate"), None, false)
        .expect("piecewise source geometry");
    assert!(
        source.intervals.len() > 1,
        "overflowed lattice frames keep distinct measured tempos"
    );
}

/// A stated-tempo tail stays its own source interval. Two decoded extents of
/// the same listed beats then map every listed beat to the same frame.
#[kithara::test]
fn a_stated_tempo_tail_stays_a_separate_source_interval() {
    let beats: Vec<_> = (0..24)
        .map(|ordinal| TrackBeat {
            at: f64::from(ordinal) * 0.5,
            ordinal: i64::from(ordinal),
        })
        .collect();
    let grid =
        TrackGrid::new(beats, Vec::new(), None, 120.0, Some(12.0)).expect("synthetic lattice grid");
    let rate = NonZeroU32::new(RATE).expect("rate");
    let full = SourceGrid::new(&grid, rate, Some(12 * 48_000), false).expect("full axis source");
    let trimmed =
        SourceGrid::new(&grid, rate, Some(23 * 24_000), false).expect("trimmed axis source");
    assert_eq!(full.intervals.len(), 2);
    assert_eq!(trimmed.intervals.len(), 1);
    for beat in [0.0, 6.5, 13.25, 23.0] {
        assert_eq!(
            full.frame_at_beat(beat),
            trimmed.frame_at_beat(beat),
            "beat {beat} must map to one frame on both axes"
        );
    }
}

/// A coalesced lattice maps each whole listed beat back from its own frame.
/// A chord through both ends of 23 beats maps the frame of beat 13 one unit
/// below 13.
#[kithara::test]
fn a_coalesced_lattice_returns_each_whole_beat_from_its_frame() {
    let beats: Vec<_> = (0..24)
        .map(|ordinal| TrackBeat {
            at: f64::from(ordinal) * 0.5,
            ordinal: i64::from(ordinal),
        })
        .collect();
    let grid =
        TrackGrid::new(beats, Vec::new(), None, 120.0, Some(12.0)).expect("synthetic lattice grid");
    let source = SourceGrid::new(&grid, NonZeroU32::new(RATE).expect("rate"), None, false)
        .expect("source lattice");
    for ordinal in 0..24_i32 {
        let beat = f64::from(ordinal);
        let frame = beat * 24_000.0;
        assert_eq!(source.frame_at_beat(beat), Some(frame), "beat {beat}");
        assert_eq!(
            source.beat_at_frame(frame),
            Some(beat),
            "frame {frame} of beat {beat}"
        );
    }
}

/// A coalesced lattice maps by the stated tempo and saturates at its stored
/// end. The stored end rounds early or late from the lattice. Frames and
/// beats just inside an end stay at or before that end.
#[kithara::test]
fn a_coalesced_lattice_stays_monotone_at_its_stored_end() {
    for period in [24_001_u32, 24_002] {
        let beats: Vec<_> = (0..35_u32)
            .map(|ordinal| {
                let seconds = f64::from(ordinal) * f64::from(period) / f64::from(RATE);
                TrackBeat {
                    at: (seconds * 1e9).round() / 1e9,
                    ordinal: i64::from(ordinal),
                }
            })
            .collect();
        let start = beats.first().expect("first beat").at * f64::from(RATE);
        let end = beats.last().expect("last beat").at * f64::from(RATE);
        let before_end = f64::next_down(end);
        let bpm = f64::from(RATE) * 60.0 / f64::from(period);
        let grid =
            TrackGrid::new(beats, Vec::new(), None, bpm, None).expect("rounded lattice grid");
        let source = SourceGrid::new(&grid, NonZeroU32::new(RATE).expect("rate"), None, false)
            .expect("source lattice");
        assert_eq!(
            source.intervals.len(),
            1,
            "period {period} coalesces into one interval"
        );
        assert_eq!(
            source.frame_at_beat(0.0),
            Some(start),
            "period {period} maps beat 0 to the first frame"
        );
        assert_eq!(
            source.beat_at_frame(start),
            Some(0.0),
            "period {period} maps the first frame to beat 0"
        );
        assert_eq!(
            source.frame_at_beat(34.0),
            Some(end),
            "period {period} maps beat 34 to the stored end"
        );
        assert_eq!(
            source.beat_at_frame(end),
            Some(34.0),
            "period {period} maps the stored end to beat 34"
        );
        assert!(
            source
                .frame_at_beat(f64::next_down(34.0))
                .is_some_and(|frame| frame <= end),
            "period {period} keeps a beat just below 34 at or before the stored end"
        );
        assert!(
            source
                .beat_at_frame(before_end)
                .is_some_and(|beat| beat <= 34.0 && beat > 33.0),
            "period {period} keeps a frame just below the stored end inside the last beat"
        );
        assert!(
            source
                .frame_at_beat(f64::next_up(0.0))
                .is_some_and(|frame| frame >= start),
            "period {period} keeps a beat just above 0 at or after the first frame"
        );
        assert!(
            source
                .beat_at_frame(f64::next_up(start))
                .is_some_and(|beat| beat >= 0.0),
            "period {period} keeps a frame just above the start at or after beat 0"
        );
        assert!(
            source
                .frame_at_beat(17.0)
                .zip(source.beat_at_frame(source.frame_at_beat(17.0).expect("frame of beat 17")))
                .is_some_and(|(frame, beat)| {
                    frame > start && frame < end && (beat - 17.0).abs() <= 1e-9
                }),
            "period {period} maps interior beat 17 inside the lattice and back"
        );
    }
}

/// The stated-tempo tail continues from the stored end of the lattice and
/// states the same period. The whole axis keeps one law, whichever way the
/// stored end rounded.
#[kithara::test]
fn a_tail_continues_from_the_stored_end_of_a_coalesced_lattice() {
    for period in [24_001_u32, 24_002] {
        let beats: Vec<_> = (0..35_u32)
            .map(|ordinal| {
                let seconds = f64::from(ordinal) * f64::from(period) / f64::from(RATE);
                TrackBeat {
                    at: (seconds * 1e9).round() / 1e9,
                    ordinal: i64::from(ordinal),
                }
            })
            .collect();
        let end = beats.last().expect("last beat").at * f64::from(RATE);
        let bpm = f64::from(RATE) * 60.0 / f64::from(period);
        let grid =
            TrackGrid::new(beats, Vec::new(), None, bpm, Some(18.0)).expect("rounded lattice grid");
        let source = SourceGrid::new(&grid, NonZeroU32::new(RATE).expect("rate"), None, false)
            .expect("source lattice");
        assert_eq!(
            source.intervals.len(),
            2,
            "period {period} keeps the tail as a second interval"
        );
        assert_eq!(
            source.intervals[0].frames.end(),
            source.intervals[1].frames.start(),
            "period {period} continues the tail from the stored lattice end"
        );
        assert_eq!(
            *source.intervals[0].frames.end(),
            end,
            "period {period} stores the last published beat as the lattice end"
        );
        let (curve, _, _) = curve(
            &steady_host(),
            &source,
            0.0,
            Span {
                start: SessionFrame::new(0),
                landing: None,
                horizon: 830_000,
            },
            &[(0, 0.0)],
            None,
        )
        .expect("planned source curve");
        match &curve {
            SpeedCurve::Constant(_) => {}
            SpeedCurve::Approach(law) => {
                assert_eq!(
                    law.time_constant(),
                    0.0,
                    "period {period} keeps one law across the tail"
                );
            }
            other => panic!("period {period} must keep one law across the tail, got {other:?}"),
        }
    }
}

fn assert_one_constant_law(curve: &SpeedCurve) {
    match curve {
        SpeedCurve::Constant(_) => {}
        SpeedCurve::Approach(law) => {
            assert_eq!(law.time_constant(), 0.0);
            assert_eq!(law.initial(), law.target());
        }
        other => panic!("expected one constant advance law, received {other:?}"),
    }
}

#[kithara::test]
fn complete_steady_lattice_near_beat_multiple_extent_stays_within_decoded_end() {
    let rate = NonZeroU32::new(RATE).expect("rate");
    let scale = f64::from(RATE);
    let bpm = 127.14;
    let period = 60.0 / bpm;
    let beat_frames = scale * 60.0 / bpm;
    let beats: Vec<_> = (0..=47_i32)
        .map(|ordinal| TrackBeat {
            at: (f64::from(ordinal) * period * 1e9).round() / 1e9,
            ordinal: i64::from(ordinal),
        })
        .collect();
    let last = beats.last().expect("last beat");
    let last_frame = last.at * scale;
    let duration = last.at + 256.0 * period;
    let horizon = duration * scale;
    let decoded_frames = horizon.ceil().to_u64().expect("decoded frames");
    assert_eq!(((horizon - last_frame) / beat_frames).floor(), 256.0);
    assert!(beat_frames.mul_add(256.0, last_frame) > horizon);
    let grid =
        TrackGrid::new(beats, Vec::new(), None, bpm, Some(duration)).expect("steady lattice grid");
    let source =
        SourceGrid::new(&grid, rate, Some(decoded_frames), true).expect("complete steady grid");
    assert!(
        source
            .intervals
            .iter()
            .all(|interval| *interval.frames.end() <= horizon),
        "every interval end must stay inside the horizon"
    );
    let tail = source.intervals.last().expect("stated tempo tail");
    assert_eq!(tail.lattice, Some(beat_frames));
    assert_eq!(*tail.beats.end() - *tail.beats.start(), 255.0);
    let (curve, _, _) = curve(
        &steady_host(),
        &source,
        0.0,
        Span {
            start: SessionFrame::new(0),
            landing: None,
            horizon: u64::MAX,
        },
        &[(0, 0.0)],
        None,
    )
    .expect("planned source curve");
    assert_one_constant_law(&curve);
    let one_hz = NonZeroU32::new(1).expect("rate");
    let huge_horizon = 6_184_943_488_255_489.0;
    let huge_grid = TrackGrid::new(
        vec![
            TrackBeat {
                at: 0.0,
                ordinal: 0,
            },
            TrackBeat {
                at: 2.0,
                ordinal: 3,
            },
        ],
        Vec::new(),
        None,
        90.0,
        Some(huge_horizon),
    )
    .expect("huge horizon grid");
    assert_eq!(
        SourceGrid::new(&huge_grid, one_hz, Some(6_184_943_488_255_490), true).err(),
        Some(SourceGridError::Ordinal { ordinal: 3 })
    );
}

#[kithara::test]
fn complete_steady_lattice_with_lead_in_and_tail_uses_one_constant_speed_law() {
    let rate = NonZeroU32::new(RATE).expect("rate");
    let scale = f64::from(RATE);
    let bpm = 127.14;
    let period = 60.0 / bpm;
    let first_at = 0.5;
    let make = |drift: bool| {
        let beats: Vec<_> = (-4..=80_i32)
            .map(|ordinal| {
                let mut at = first_at + f64::from(ordinal + 4) * period;
                if drift && ordinal > 32 {
                    at += f64::from(ordinal - 32) * 0.0005;
                }
                TrackBeat {
                    at: (at * 1e9).round() / 1e9,
                    ordinal: i64::from(ordinal),
                }
            })
            .collect();
        let last_at = beats.last().expect("last beat").at;
        let duration = ((last_at + 3.0 * period) * 1e9).round() / 1e9;
        TrackGrid::new(beats, Vec::new(), None, bpm, Some(duration)).expect("steady lattice grid")
    };
    let grid = make(false);
    let duration = grid.duration().expect("stated duration");
    let decoded_frames = (duration * scale).ceil().to_u64().expect("decoded frames");
    assert_eq!(
        SourceGrid::new(&grid, rate, None, true).err(),
        Some(SourceGridError::IncompleteAxis)
    );
    let source =
        SourceGrid::new(&grid, rate, Some(decoded_frames), true).expect("complete steady grid");
    assert_eq!(source.intervals.len(), 3);
    assert!(
        source
            .intervals
            .iter()
            .all(|interval| interval.lattice.is_some())
    );
    let first_at = grid.beats().first().expect("first beat").at;
    let zero_at = grid
        .beats()
        .iter()
        .find(|beat| beat.ordinal == 0)
        .expect("ordinal 0")
        .at;
    for media in [0.25, first_at, zero_at] {
        let (curve, _, _) = curve(
            &steady_host(),
            &source,
            media,
            Span {
                start: SessionFrame::new(0),
                landing: None,
                horizon: u64::MAX,
            },
            &[(0, 0.0)],
            None,
        )
        .expect("planned source curve");
        assert_one_constant_law(&curve);
    }
    let drifted = make(true);
    let drifted_duration = drifted.duration().expect("stated duration");
    let drifted_frames = (drifted_duration * scale)
        .ceil()
        .to_u64()
        .expect("decoded frames");
    let drifted_source =
        SourceGrid::new(&drifted, rate, Some(drifted_frames), true).expect("complete drifted grid");
    let (curve, _, _) = curve(
        &steady_host(),
        &drifted_source,
        0.25,
        Span {
            start: SessionFrame::new(0),
            landing: None,
            horizon: u64::MAX,
        },
        &[(0, 0.0)],
        None,
    )
    .expect("planned drifted curve");
    assert!(
        matches!(curve, SpeedCurve::ApproachSteps(_)),
        "drift must produce stepped laws, received {curve:?}"
    );
}
