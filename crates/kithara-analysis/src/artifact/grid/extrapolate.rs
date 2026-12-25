use std::ops::Range;

use kithara_beat::GridBeat;
use num_traits::ToPrimitive;
use rangemap::RangeSet;

use super::fit::{PlacedStretch, Placement};
use crate::{
    artifact::{InferredSeam, meter::SpanBoundaries},
    consts,
};

pub(super) struct ExtrapolateCtx<'a> {
    pub(super) measured_markers: &'a [(u64, GridBeat)],
    pub(super) placement: &'a Placement,
    pub(super) boundaries: &'a SpanBoundaries,
    pub(super) coverage: &'a RangeSet<u64>,
    pub(super) origin: u64,
    pub(super) extent: Option<u64>,
    pub(super) duration: Option<f64>,
    pub(super) rate: f64,
}

#[derive(Clone, Copy)]
enum EdgeDirection {
    Intro,
    Outro,
}

pub(super) struct ExtrapolatedGrid {
    pub(super) beats: Vec<GridBeat>,
    pub(super) extrapolated: Vec<Range<i64>>,
    pub(super) inferred_seams: Vec<InferredSeam>,
}

pub(super) fn extrapolate_edges(ctx: &ExtrapolateCtx<'_>) -> ExtrapolatedGrid {
    let measured = &ctx.placement.measured;
    let mut beats: Vec<GridBeat> = measured.iter().map(|(_, beat)| *beat).collect();
    let Some((extent, duration)) = ctx.extent.zip(ctx.duration) else {
        return ExtrapolatedGrid {
            beats,
            extrapolated: Vec::new(),
            inferred_seams: Vec::new(),
        };
    };
    let inferred_seams = insert_inferred_seams(ctx, &mut beats, extent, duration);
    let (Some(first_stretch), Some(last_stretch)) = (
        ctx.placement.stretches.first(),
        ctx.placement.stretches.last(),
    ) else {
        return ExtrapolatedGrid {
            beats,
            inferred_seams,
            extrapolated: Vec::new(),
        };
    };

    let mut extrapolated: Vec<Range<i64>> = Vec::new();
    let mut out: Vec<GridBeat> = Vec::with_capacity(measured.len());

    if let Some((intro, range)) = build_intro(ctx, first_stretch, duration) {
        extrapolated.push(range);
        out.extend(intro);
    }
    out.append(&mut beats);
    if let Some((outro, range)) = build_outro(ctx, last_stretch, extent, duration) {
        extrapolated.push(range);
        out.extend(outro);
    }

    ExtrapolatedGrid {
        beats: out,
        extrapolated,
        inferred_seams,
    }
}

fn in_seam_order(seam: GridBeat, prev: GridBeat, next: GridBeat, duration: f64) -> bool {
    prev.ordinal.checked_add(1) == Some(seam.ordinal)
        && seam.ordinal.checked_add(1) == Some(next.ordinal)
        && seam.at > prev.at
        && seam.at < next.at
        && seam.at < duration
}

fn admits_inferred_seam(
    ctx: &ExtrapolateCtx<'_>,
    seam: GridBeat,
    (prev_frame, prev_beat): (u64, GridBeat),
    (next_frame, next_beat): (u64, GridBeat),
    (extent, duration): (u64, f64),
) -> bool {
    if !in_seam_order(seam, prev_beat, next_beat, duration) {
        return false;
    }
    let Some(seam_frame) = frame_from_media(seam.at, ctx.origin, ctx.rate) else {
        return false;
    };
    seam_frame > prev_frame
        && seam_frame < next_frame
        && seam_frame < extent
        && !span_crosses_boundary(ctx, prev_frame, next_frame)
}

fn can_insert_beat(beats: &[GridBeat], idx: usize, seam: GridBeat) -> bool {
    let after_prev = idx == 0 || beats[idx - 1].at < seam.at;
    let before_next = idx == beats.len() || seam.at < beats[idx].at;
    let distinct_ordinal = beats
        .get(idx)
        .is_none_or(|beat| beat.ordinal != seam.ordinal);
    after_prev && before_next && distinct_ordinal
}

fn insert_inferred_seams(
    ctx: &ExtrapolateCtx<'_>,
    beats: &mut Vec<GridBeat>,
    extent: u64,
    duration: f64,
) -> Vec<InferredSeam> {
    let measured = &ctx.placement.measured;
    let mut inferred: Vec<InferredSeam> = Vec::new();
    for &seam in &ctx.placement.seams {
        if inferred.len() >= consts::EXTRAPOLATION_MAX_INFERRED_SEAMS {
            break;
        }
        let measured_idx = measured.partition_point(|(_, beat)| beat.ordinal < seam.ordinal);
        let Some((&prev, &next)) = measured_idx
            .checked_sub(1)
            .and_then(|left| measured.get(left).zip(measured.get(measured_idx)))
        else {
            continue;
        };
        if !admits_inferred_seam(ctx, seam, prev, next, (extent, duration)) {
            continue;
        }
        let idx = beats.partition_point(|beat| beat.ordinal < seam.ordinal);
        if can_insert_beat(beats, idx, seam) {
            beats.insert(idx, seam);
            let seam_ord = InferredSeam::new(seam.ordinal);
            let pos = inferred.partition_point(|&ord| ord < seam_ord);
            inferred.insert(pos, seam_ord);
        }
    }
    inferred
}

fn build_intro(
    ctx: &ExtrapolateCtx<'_>,
    stretch: &PlacedStretch,
    duration: f64,
) -> Option<(Vec<GridBeat>, Range<i64>)> {
    let stretch_beats = &ctx.placement.measured[stretch.range.clone()];
    let &(anchor_frame, anchor_beat) = stretch_beats.first()?;
    let horizon = edge_horizon(
        ctx,
        stretch,
        EdgeDirection::Intro,
        anchor_frame,
        anchor_beat,
    );
    if horizon <= 0 {
        return None;
    }

    let mut intro: Vec<GridBeat> = Vec::with_capacity(usize::try_from(horizon).unwrap_or(0));
    let mut prev_frame = anchor_frame;
    let mut prev_at = anchor_beat.at;

    for step in 1..=horizon {
        let Some(ordinal) = anchor_beat.ordinal.checked_sub(step) else {
            break;
        };
        let Some(at) = stretch.line.at(ordinal) else {
            break;
        };
        if !at.is_finite() || at < 0.0 || at >= prev_at || at >= duration {
            break;
        }
        let Some(frame) = frame_from_media(at, ctx.origin, ctx.rate) else {
            break;
        };
        if frame >= prev_frame || span_crosses_boundary(ctx, frame, prev_frame) {
            break;
        }
        intro.push(GridBeat { at, ordinal });
        prev_frame = frame;
        prev_at = at;
    }

    intro.reverse();
    let range = extrapolated_ordinal_range(&intro)?;
    Some((intro, range))
}

fn build_outro(
    ctx: &ExtrapolateCtx<'_>,
    stretch: &PlacedStretch,
    extent: u64,
    duration: f64,
) -> Option<(Vec<GridBeat>, Range<i64>)> {
    let stretch_beats = &ctx.placement.measured[stretch.range.clone()];
    let &(anchor_frame, anchor_beat) = stretch_beats.last()?;
    let horizon = edge_horizon(
        ctx,
        stretch,
        EdgeDirection::Outro,
        anchor_frame,
        anchor_beat,
    );
    if horizon <= 0 {
        return None;
    }

    let mut outro: Vec<GridBeat> = Vec::with_capacity(usize::try_from(horizon).unwrap_or(0));
    let mut prev_frame = anchor_frame;
    let mut prev_at = anchor_beat.at;

    for step in 1..=horizon {
        let Some(ordinal) = anchor_beat.ordinal.checked_add(step) else {
            break;
        };
        let Some(at) = stretch.line.at(ordinal) else {
            break;
        };
        if !at.is_finite() || at <= prev_at || at >= duration {
            break;
        }
        let Some(frame) = frame_from_media(at, ctx.origin, ctx.rate) else {
            break;
        };
        if frame <= prev_frame || frame >= extent || span_crosses_boundary(ctx, prev_frame, frame) {
            break;
        }
        outro.push(GridBeat { at, ordinal });
        prev_frame = frame;
        prev_at = at;
    }

    let range = extrapolated_ordinal_range(&outro)?;
    Some((outro, range))
}

fn edge_horizon(
    ctx: &ExtrapolateCtx<'_>,
    stretch: &PlacedStretch,
    direction: EdgeDirection,
    anchor_frame: u64,
    anchor_beat: GridBeat,
) -> i64 {
    let conflicting = match direction {
        EdgeDirection::Intro => ctx
            .measured_markers
            .iter()
            .take_while(|&&(frame, _)| frame < anchor_frame)
            .count(),
        EdgeDirection::Outro => ctx
            .measured_markers
            .iter()
            .rev()
            .take_while(|&&(frame, _)| frame > anchor_frame)
            .count(),
    };
    if conflicting >= consts::EXTRAPOLATION_MAX_CONFLICTING_MARKS {
        return 0;
    }

    let stretch_beats = contiguous_edge_slice(
        ctx,
        &ctx.placement.measured[stretch.range.clone()],
        direction,
    );
    let Some(&(_, strict_anchor)) = (match direction {
        EdgeDirection::Intro => stretch_beats
            .iter()
            .find(|&&(frame, beat)| is_strict_inlier(frame, beat, ctx.origin, ctx.rate).is_some()),
        EdgeDirection::Outro => stretch_beats
            .iter()
            .rev()
            .find(|&&(frame, beat)| is_strict_inlier(frame, beat, ctx.origin, ctx.rate).is_some()),
    }) else {
        return 0;
    };
    let edge_drift = match direction {
        EdgeDirection::Intro => strict_anchor.ordinal.checked_sub(anchor_beat.ordinal),
        EdgeDirection::Outro => anchor_beat.ordinal.checked_sub(strict_anchor.ordinal),
    };
    let Some(edge_drift) = edge_drift
        .filter(|&drift| (0..=consts::EXTRAPOLATION_MAX_EDGE_DRIFT_BEATS).contains(&drift))
    else {
        return 0;
    };

    let span_offset = consts::EXTRAPOLATION_EDGE_WINDOW_BEATS - 1;
    let (lo, hi) = match direction {
        EdgeDirection::Intro => (
            strict_anchor.ordinal,
            strict_anchor.ordinal.saturating_add(span_offset),
        ),
        EdgeDirection::Outro => (
            strict_anchor.ordinal.saturating_sub(span_offset),
            strict_anchor.ordinal,
        ),
    };

    let mut inliers: Vec<(f64, f64)> = Vec::new();
    for &(frame, beat) in stretch_beats {
        if beat.ordinal < lo || beat.ordinal > hi {
            continue;
        }
        let Some(observed) = is_strict_inlier(frame, beat, ctx.origin, ctx.rate) else {
            continue;
        };
        if let Some(dx) = (beat.ordinal - strict_anchor.ordinal).to_f64() {
            inliers.push((dx, observed));
        }
    }
    if inliers.len() < consts::EXTRAPOLATION_MIN_INLIERS {
        return 0;
    }

    horizon_from_sigma(edge_period_uncertainty(&inliers, stretch.line.period()))
        .saturating_sub(edge_drift)
}

fn observed_time(frame: u64, origin: u64, rate: f64) -> Option<f64> {
    frame
        .checked_sub(origin)
        .and_then(|rel| rel.to_f64())
        .map(|rel| rel / rate)
}

fn is_strict_inlier(frame: u64, beat: GridBeat, origin: u64, rate: f64) -> Option<f64> {
    let observed = observed_time(frame, origin, rate)?;
    ((observed - beat.at).abs() <= consts::STEADY_TOLERANCE_SECONDS).then_some(observed)
}

fn edge_period_uncertainty(points: &[(f64, f64)], nominal_period: f64) -> f64 {
    let Some(count) = points.len().to_f64() else {
        return f64::INFINITY;
    };
    if points.len() < 3 {
        return f64::INFINITY;
    }
    let (sum_x, sum_y) = points
        .iter()
        .fold((0.0, 0.0), |(sx, sy), &(x, y)| (sx + x, sy + y));
    let mean_x = sum_x / count;
    let mean_y = sum_y / count;
    let (sxx, sxy) = points.iter().fold((0.0, 0.0), |(xx, xy), &(x, y)| {
        let dx = x - mean_x;
        (xx + dx * dx, xy + dx * (y - mean_y))
    });
    if sxx <= 0.0 {
        return f64::INFINITY;
    }
    let slope = sxy / sxx;
    let intercept = mean_y - slope * mean_x;
    let rss = points.iter().fold(0.0, |acc, &(x, y)| {
        let resid = y - (intercept + slope * x);
        acc + resid * resid
    });
    let variance = rss / (count - 2.0);
    let se_slope = (variance / sxx).sqrt();
    if !se_slope.is_finite() || !slope.is_finite() {
        return f64::INFINITY;
    }
    se_slope.max((slope - nominal_period).abs())
}

fn horizon_from_sigma(sigma_p: f64) -> i64 {
    if !sigma_p.is_finite() {
        return 0;
    }
    if sigma_p <= f64::EPSILON {
        return consts::EXTRAPOLATION_MAX_HORIZON_BEATS;
    }
    (consts::EXTRAPOLATION_MAX_ACCUMULATED_ERROR_SECONDS / sigma_p)
        .floor()
        .to_i64()
        .unwrap_or(0)
        .clamp(0, consts::EXTRAPOLATION_MAX_HORIZON_BEATS)
}

fn frame_from_media(at: f64, origin: u64, rate: f64) -> Option<u64> {
    (at * rate)
        .round()
        .to_u64()
        .and_then(|rel| origin.checked_add(rel))
}

fn contiguous_edge_slice<'a>(
    ctx: &ExtrapolateCtx<'_>,
    stretch_beats: &'a [(u64, GridBeat)],
    direction: EdgeDirection,
) -> &'a [(u64, GridBeat)] {
    let Some((&(first_frame, _), &(last_frame, _))) =
        stretch_beats.first().zip(stretch_beats.last())
    else {
        return &[];
    };
    match direction {
        EdgeDirection::Intro => {
            if span_crosses_boundary(ctx, first_frame, first_frame) {
                return &[];
            }
            for i in 1..stretch_beats.len() {
                if span_crosses_boundary(ctx, stretch_beats[i - 1].0, stretch_beats[i].0) {
                    return &stretch_beats[..i];
                }
            }
            stretch_beats
        }
        EdgeDirection::Outro => {
            if span_crosses_boundary(ctx, last_frame, last_frame) {
                return &[];
            }
            for i in (0..stretch_beats.len() - 1).rev() {
                if span_crosses_boundary(ctx, stretch_beats[i].0, stretch_beats[i + 1].0) {
                    return &stretch_beats[i + 1..];
                }
            }
            stretch_beats
        }
    }
}

fn span_crosses_boundary(ctx: &ExtrapolateCtx<'_>, start_frame: u64, end_frame: u64) -> bool {
    let Some(end) = end_frame.checked_add(1) else {
        return true;
    };
    let span = start_frame..end;
    !ctx.boundaries.clean(ctx.coverage, &span)
}

fn extrapolated_ordinal_range(beats: &[GridBeat]) -> Option<Range<i64>> {
    let first = beats.first()?.ordinal;
    let last_end = beats.last()?.ordinal.checked_add(1)?;
    (first < last_end).then_some(first..last_end)
}
