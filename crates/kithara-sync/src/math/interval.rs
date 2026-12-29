use std::{num::NonZeroU32, ops::RangeInclusive};

use num_traits::ToPrimitive;

use super::source::SourceGridError;
use crate::TrackGrid;

#[derive(Clone, Debug)]
pub(super) struct Interval {
    pub(super) frames: RangeInclusive<f64>,
    pub(super) beats: RangeInclusive<f64>,
    /// Frames per beat when the interval states one tempo: a coalesced
    /// lattice with its lead-in and tail. Such an interval maps by that tempo
    /// from its first beat, saturates at its stored end and reports that
    /// tempo. `None` maps and reports between the measured ends.
    pub(super) lattice: Option<f64>,
}

impl Interval {
    fn new(start: (f64, f64), end: (f64, f64)) -> Result<Self, SourceGridError> {
        if !start.0.is_finite() || !end.0.is_finite() || !start.1.is_finite() || !end.1.is_finite()
        {
            return Err(SourceGridError::Coordinate);
        }
        if start.0 >= end.0 {
            return Err(SourceGridError::NonIncreasingPosition);
        }
        if start.1 >= end.1 {
            return Err(SourceGridError::NonIncreasingBeat);
        }
        Ok(Self {
            frames: start.0..=end.0,
            beats: start.1..=end.1,
            lattice: None,
        })
    }

    pub(super) fn beat_at(&self, frame: f64) -> Option<f64> {
        self.lattice.map_or_else(
            || interpolate(frame, &self.frames, &self.beats),
            |beat_frames| {
                closed(frame, &self.frames, &self.beats, |offset| {
                    offset / beat_frames + *self.beats.start()
                })
                .map(|beat| beat.min(*self.beats.end()))
            },
        )
    }

    /// The stated tempo of an interval that states one, else the tempo of its
    /// chord.
    pub(super) fn bpm(&self, rate: NonZeroU32) -> Option<f64> {
        let bpm = self.lattice.map_or_else(
            || {
                let frames = self.frames.end() - self.frames.start();
                let beats = self.beats.end() - self.beats.start();
                beats * f64::from(rate.get()) * 60.0 / frames
            },
            |beat_frames| f64::from(rate.get()) * 60.0 / beat_frames,
        );
        (bpm.is_finite() && bpm > 0.0).then_some(bpm)
    }

    pub(super) fn frame_at(&self, beat: f64) -> Option<f64> {
        self.lattice.map_or_else(
            || interpolate(beat, &self.beats, &self.frames),
            |beat_frames| {
                closed(beat, &self.beats, &self.frames, |offset| {
                    beat_frames.mul_add(offset, *self.frames.start())
                })
                .map(|frame| frame.min(*self.frames.end()))
            },
        )
    }
}

/// Maps `value` across one pair of closed ranges. Each end maps to its exact
/// counterpart. The interior maps by `interior` on the offset from the start
/// of `input`.
fn closed(
    value: f64,
    input: &RangeInclusive<f64>,
    output: &RangeInclusive<f64>,
    interior: impl FnOnce(f64) -> f64,
) -> Option<f64> {
    if !input.contains(&value) {
        return None;
    }
    if value == *input.start() {
        return Some(*output.start());
    }
    if value == *input.end() {
        return Some(*output.end());
    }
    let result = interior(value - *input.start());
    result.is_finite().then_some(result)
}

fn interpolate(
    value: f64,
    input: &RangeInclusive<f64>,
    output: &RangeInclusive<f64>,
) -> Option<f64> {
    closed(value, input, output, |offset| {
        let fraction = offset / (input.end() - input.start());
        (output.end() - output.start()).mul_add(fraction, *output.start())
    })
}

fn ordinal(value: i64) -> Option<f64> {
    let scalar = value.to_f64()?;
    (scalar.to_i64() == Some(value)).then_some(scalar)
}

fn prepare_anchors(
    grid: &TrackGrid,
    scale: f64,
    decoded_end: Option<f64>,
) -> Result<Vec<(f64, i64)>, SourceGridError> {
    let mut anchors = grid
        .beats()
        .iter()
        .map(|beat| {
            let frame = beat.at * scale;
            if !frame.is_finite() {
                return Err(SourceGridError::Coordinate);
            }
            if decoded_end.is_some_and(|end| frame > end) {
                return Err(SourceGridError::OutsideExtent {
                    ordinal: beat.ordinal,
                });
            }
            Ok((frame, beat.ordinal))
        })
        .collect::<Result<Vec<_>, SourceGridError>>()?;
    if anchors.is_empty() {
        anchors.push((0.0, 0));
    }
    Ok(anchors)
}

fn extend_intervals(
    intervals: &mut Vec<Interval>,
    grid: &TrackGrid,
    scale: f64,
    decoded_end: Option<f64>,
    beat_frames: f64,
    last: (f64, i64),
) -> Result<(), SourceGridError> {
    let stated_end = grid.duration().map(|seconds| seconds * scale);
    let horizon = match (decoded_end, stated_end) {
        (Some(decoded), Some(stated)) => Some(decoded.min(stated)),
        (bound, None) | (None, bound) => bound,
    };
    if let Some(horizon) = horizon.filter(|end| *end > last.0) {
        let mut beats = ((horizon - last.0) / beat_frames)
            .floor()
            .to_i64()
            .ok_or(SourceGridError::Tempo)?
            .max(0);
        let beat_span = ordinal(beats).ok_or(SourceGridError::Ordinal { ordinal: last.1 })?;
        let mut end_frame = beat_frames.mul_add(beat_span, last.0);
        if !end_frame.is_finite() {
            return Err(SourceGridError::Coordinate);
        }
        if end_frame > horizon {
            beats -= 1;
            let beat_span = ordinal(beats).ok_or(SourceGridError::Ordinal { ordinal: last.1 })?;
            end_frame = beat_frames.mul_add(beat_span, last.0);
            if !end_frame.is_finite() {
                return Err(SourceGridError::Coordinate);
            }
            if end_frame > horizon {
                return Err(SourceGridError::Ordinal { ordinal: last.1 });
            }
        }
        if beats > 0 {
            let end_ordinal = last
                .1
                .checked_add(beats)
                .ok_or(SourceGridError::Ordinal { ordinal: last.1 })?;
            let start =
                ordinal(last.1).ok_or(SourceGridError::InexactStartOrdinal { ordinal: last.1 })?;
            let end = ordinal(end_ordinal).ok_or(SourceGridError::InexactEndOrdinal {
                ordinal: end_ordinal,
            })?;
            intervals.push(Interval::new((last.0, start), (end_frame, end))?);
        }
    }
    Ok(())
}

fn validate_intervals(
    intervals: &[Interval],
    rate: NonZeroU32,
    decoded_end: Option<f64>,
) -> Result<(), SourceGridError> {
    for (index, interval) in intervals.iter().enumerate() {
        if decoded_end.is_some_and(|end| *interval.frames.end() > end) {
            return Err(SourceGridError::IntervalOutsideExtent { index });
        }
        if interval.bpm(rate).is_none() {
            return Err(SourceGridError::IntervalTempo { index });
        }
    }
    Ok(())
}

pub(super) fn prepare(
    grid: &TrackGrid,
    rate: NonZeroU32,
    decoded_frames: Option<u64>,
) -> Result<Vec<Interval>, SourceGridError> {
    let scale = f64::from(rate.get());
    let beat_frames = scale * 60.0 / grid.bpm();
    let decoded_end = decoded_frames.and_then(|frames| frames.to_f64());
    let anchors = prepare_anchors(grid, scale, decoded_end)?;
    if !beat_frames.is_finite() || beat_frames <= 0.0 {
        return Err(SourceGridError::Tempo);
    }
    let first = anchors[0];
    let last = anchors[anchors.len() - 1];
    let mut intervals: Vec<Interval> = Vec::new();
    push_lead_in(&mut intervals, first, beat_frames)?;
    let pickup = intervals.len();
    for pair in anchors.windows(2) {
        let start = ordinal(pair[0].1)
            .ok_or(SourceGridError::InexactStartOrdinal { ordinal: pair[0].1 })?;
        let end =
            ordinal(pair[1].1).ok_or(SourceGridError::InexactEndOrdinal { ordinal: pair[1].1 })?;
        intervals.push(Interval::new((pair[0].0, start), (pair[1].0, end))?);
    }
    let listed = pickup..intervals.len();
    extend_intervals(&mut intervals, grid, scale, decoded_end, beat_frames, last)?;
    validate_intervals(&intervals, rate, decoded_end)?;
    if let Some(merged) =
        coalesced_lattice(&intervals[listed.start..listed.end], scale, beat_frames)
    {
        intervals[listed.start] = merged;
        intervals.drain(listed.start + 1..listed.end);
        share_lattice(&mut intervals, listed.start, beat_frames);
    }
    Ok(intervals)
}

/// Prepends the lead-in from media zero to the first anchor. An anchor at
/// media zero needs no lead-in.
fn push_lead_in(
    intervals: &mut Vec<Interval>,
    first: (f64, i64),
    beat_frames: f64,
) -> Result<(), SourceGridError> {
    if first.0 == 0.0 {
        return Ok(());
    }
    let initial = first
        .1
        .to_f64()
        .ok_or(SourceGridError::Ordinal { ordinal: first.1 })?
        - first.0 / beat_frames;
    if !initial.is_finite() {
        return Err(SourceGridError::Coordinate);
    }
    let end = ordinal(first.1).ok_or(SourceGridError::InexactEndOrdinal { ordinal: first.1 })?;
    intervals.push(Interval::new((0.0, initial), (first.0, end))?);
    Ok(())
}

/// Lets the lead-in and the stated-tempo tail state the period of a coalesced
/// lattice at `lattice`, so the whole axis maps and reports one tempo.
fn share_lattice(intervals: &mut [Interval], lattice: usize, beat_frames: f64) {
    let (before, after) = intervals.split_at_mut(lattice);
    for interval in before.iter_mut().chain(&mut after[1..]) {
        interval.lattice = Some(beat_frames);
    }
}

/// The listed beats as one interval when they follow the stated tempo to clock
/// precision. The lead-in and the stated-tempo tail stay separate intervals
/// and then state that same period. Check every endpoint against one anchor
/// so local rounding cannot accumulate. Allow nanosecond media rounding and
/// native frame arithmetic error.
///
/// The merged interval maps by that tempo. A
/// whole beat then returns from its frame when the lattice frames are exact.
/// The stored end stays published and the next interval continues from it. The
/// stored end can sit half a nanosecond off the lattice, so the map saturates
/// there to stay monotone.
fn coalesced_lattice(intervals: &[Interval], scale: f64, beat_frames: f64) -> Option<Interval> {
    let (Some(first), Some(last)) = (intervals.first(), intervals.last()) else {
        return None;
    };
    let frame = *first.frames.start();
    let beat = *first.beats.start();
    let follows = |at: f64, ordinal: f64| {
        let expected = beat_frames.mul_add(ordinal - beat, frame);
        let tolerance = scale * 1e-9 + 8.0 * f64::EPSILON * expected.abs().max(at.abs());
        expected.is_finite()
            && tolerance.is_finite()
            && (at - expected).abs().is_finite()
            && (at - expected).abs() <= tolerance
    };
    if intervals.windows(2).any(|pair| {
        pair[0].frames.end() != pair[1].frames.start()
            || pair[0].beats.end() != pair[1].beats.start()
    }) || !intervals.iter().all(|interval| {
        follows(*interval.frames.start(), *interval.beats.start())
            && follows(*interval.frames.end(), *interval.beats.end())
    }) {
        return None;
    }
    Some(Interval {
        frames: frame..=*last.frames.end(),
        beats: beat..=*last.beats.end(),
        lattice: Some(beat_frames),
    })
}
