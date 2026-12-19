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

fn reference_native_beat_frames(interval: &Interval) -> Option<i64> {
    let frames = *interval.frames.end() - *interval.frames.start();
    let beats = *interval.beats.end() - *interval.beats.start();
    let per_beat = frames / beats;
    per_beat
        .is_finite()
        .then_some(per_beat.round())
        .and_then(|rounded| rounded.to_i64())
        .filter(|frames| *frames > 0)
}

fn reference_section_slope(start: &Interval, end: &Interval, rate: NonZeroU32) -> Option<f64> {
    let frames = *end.frames.end() - *start.frames.start();
    let beats = *end.beats.end() - *start.beats.start();
    let bpm = beats * f64::from(rate.get()) * 60.0 / frames;
    (bpm.is_finite() && bpm > 0.0).then_some(60.0 / bpm)
}

fn reference_interval(grid: &SourceGrid, beat: f64) -> Option<(f64, Option<f64>)> {
    let start = reference_by_beat(grid, beat)?;
    let mut end = start;
    let tempo = reference_native_beat_frames(start)?;
    loop {
        let frame = *end.frames.end();
        let next = reference_by_frame(grid, frame)?;
        if *next.frames.end() == frame {
            return Some((reference_section_slope(start, end, grid.rate)?, None));
        }
        if reference_native_beat_frames(next)? != tempo {
            return Some((
                reference_section_slope(start, end, grid.rate)?,
                Some(reference_by_frame(grid, frame)?.beat_at(frame)?),
            ));
        }
        end = next;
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
            },
            Interval {
                frames: 2.0..=3.0,
                beats: 2.0..=3.0,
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

fn interval_slope(grid: &SourceGrid, index: usize) -> f64 {
    60.0 / grid.intervals[index].bpm(grid.rate).expect("interval tempo")
}

fn regular_grid(beats: i64, noise: impl Fn(i64, f64) -> f64) -> SourceGrid {
    let beats = (0..beats)
        .map(|ordinal| {
            let at = ordinal.to_f64().expect("ordinal") * 0.5;
            TrackBeat {
                at: noise(ordinal, at),
                ordinal,
            }
        })
        .collect();
    let model = TrackGrid::new(beats, Vec::new(), None, 120.0, None).expect("regular grid");
    SourceGrid::new(&model, NonZeroU32::new(RATE).expect("rate"), None, false)
        .expect("source geometry")
}

fn planned_law(source: &SourceGrid, media: f64) -> SpeedCurve {
    curve(
        &steady_host(),
        source,
        media,
        Span {
            start: SessionFrame::new(0),
            landing: None,
            horizon: u64::MAX,
        },
        &[(0, 0.0)],
        None,
    )
    .expect("planned source curve")
    .0
}

#[kithara::test]
fn a_steady_regular_grid_keeps_one_constant_law() {
    let source = regular_grid(17, |_, at| at);
    assert_eq!(interval_slope(&source, 0), interval_slope(&source, 1));
    assert_eq!(planned_law(&source, 0.0), SpeedCurve::Constant(1.0));
}

#[kithara::test]
fn f64_beat_noise_does_not_split_a_regular_grid_law() {
    let source = regular_grid(17, |ordinal, at| {
        if ordinal % 2 == 1 {
            at.next_up()
        } else {
            at
        }
    });
    assert_ne!(
        interval_slope(&source, 0).to_bits(),
        interval_slope(&source, 1).to_bits(),
        "neighboring interval slopes must differ by f64 noise before the section law"
    );
    assert_eq!(planned_law(&source, 0.0), SpeedCurve::Constant(1.0));
    assert_eq!(planned_law(&source, 0.25), SpeedCurve::Constant(1.0));
}

#[kithara::test]
fn analysis_rounding_does_not_split_a_regular_grid_law() {
    let source = regular_grid(17, |ordinal, at| {
        if ordinal % 2 == 1 {
            at + 1e-7
        } else {
            at
        }
    });
    assert_ne!(
        interval_slope(&source, 0).to_bits(),
        interval_slope(&source, 1).to_bits(),
        "neighboring interval slopes must differ by analysis rounding before the section law"
    );
    assert_eq!(planned_law(&source, 0.0), SpeedCurve::Constant(1.0));
}

#[kithara::test]
fn a_variable_tempo_grid_still_steps_at_each_tempo_change() {
    let source = jittered(8);
    let curve = planned_law(&source, 0.0);
    let stepped = laws(&curve);
    assert!(
        stepped.len() > 1,
        "a variable-tempo grid keeps a law change at each tempo section"
    );
    assert_ne!(curve, SpeedCurve::Constant(1.0));
}
