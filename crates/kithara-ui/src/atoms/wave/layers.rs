use std::{cmp::Reverse, ops::Range};

use num_traits::cast::AsPrimitive;

#[cfg(test)]
use super::zoom_math::{bar_bucket_range, bar_grid, norm_to_x, window_bounds};
use super::{
    bars::{self, Played},
    zoom_math::{FoldedBar, band_count, consts, fold_bucket_range, lookback_buckets},
};
use crate::{
    draw::{DrawListBuilder, FillRule, Pt, Rect, Rgba, Verb},
    render::{WaveBandTones, WaveBands, WaveBucket, WaveTones},
    skin::WaveSkin,
};

impl WaveBandTones {
    pub(super) fn map(self, mut transform: impl FnMut(Rgba) -> Rgba) -> Self {
        Self {
            hit: transform(self.hit),
            line: transform(self.line),
            shape: transform(self.shape),
        }
    }
}

impl WaveTones {
    pub(super) const fn bands(&self, mode: WaveBands) -> [WaveBandTones; 4] {
        match mode {
            WaveBands::Three => [self.low, self.mid, self.high, self.high],
            WaveBands::Four => [self.low, self.low_mid, self.high_mid, self.high],
        }
    }
}

/// Smoothed normalized peak heights (`0.0..=1.0`) for one bar across stereo sides.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(super) struct SmoothedHeights {
    pub(super) left: [f32; 4],
    pub(super) right: [f32; 4],
}

/// Non-overlapping normalized vertical segment (`0.0..=1.0`) of a peak or hit line.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct LineSegment {
    pub(super) end: f32,
    pub(super) start: f32,
    pub(super) band: usize,
}

#[derive(Clone, Copy)]
pub(super) struct OverviewWave<'wave> {
    pub(super) buckets: &'wave [WaveBucket],
    pub(super) played: Option<Played>,
    pub(super) bands: WaveBands,
    pub(super) metrics: WaveSkin,
    pub(super) tones: [WaveBandTones; 4],
}

#[cfg(test)]
#[derive(Clone, Copy)]
pub(super) struct WindowBars<'wave> {
    pub(super) buckets: &'wave [WaveBucket],
    pub(super) played: Option<Played>,
    pub(super) bands: WaveBands,
    pub(super) metrics: WaveSkin,
    pub(super) tones: [WaveBandTones; 4],
    pub(super) position: f32,
    pub(super) zoom: f32,
}

struct BarLayerPlan<'plan> {
    folded: &'plan [Option<FoldedBar>],
    played: Option<Played>,
    vis_range: Range<usize>,
    bands: WaveBands,
    metrics: WaveSkin,
    tones: [WaveBandTones; 4],
}

#[derive(Clone, Copy)]
struct QuadSpan {
    above: bool,
    axis: f32,
    ha: f32,
    hb: f32,
    xa: f32,
    xb: f32,
}

fn line_width_logical(bar_width: f32, share: f32) -> f32 {
    (bar_width * share).max(1.0).min(bar_width.max(1.0))
}

pub(super) fn smooth_at(
    folded: &[Option<FoldedBar>],
    index: usize,
    count: usize,
) -> Option<SmoothedHeights> {
    folded.get(index)?.as_ref()?;
    let start = index.saturating_sub(consts::SMOOTH_RADIUS);
    let end = (index + consts::SMOOTH_RADIUS + 1).min(folded.len());
    let mut left_sum = [0.0_f32; 4];
    let mut right_sum = [0.0_f32; 4];
    let mut samples = 0_u32;
    for neighbor in folded[start..end].iter().flatten() {
        samples += 1;
        for band in 0..count {
            left_sum[band] += f32::from(neighbor.peak.left[band]) / 255.0;
            right_sum[band] += f32::from(neighbor.peak.right[band]) / 255.0;
        }
    }
    if samples == 0 {
        return None;
    }
    let denom: f32 = samples.as_();
    Some(SmoothedHeights {
        left: left_sum.map(|sum| sum / denom),
        right: right_sum.map(|sum| sum / denom),
    })
}

pub(super) fn shape_column_order(a: [f32; 4], b: [f32; 4], count: usize) -> ([usize; 4], usize) {
    let mut order = [0, 1, 2, 3];
    order[..count].sort_by(|&p, &q| (a[q] + b[q]).total_cmp(&(a[p] + b[p])));
    (order, count)
}

pub(super) fn peak_segments(levels: [u8; 4], count: usize) -> ([LineSegment; 4], usize) {
    let mut order = [0, 1, 2, 3];
    order[..count].sort_by_key(|&band| (levels[band], Reverse(band)));
    segments_from_sorted(&order[..count], levels)
}

pub(super) fn band_hits(
    curr: FoldedBar,
    prev: Option<FoldedBar>,
    rise: f32,
    count: usize,
) -> [bool; 4] {
    let Some(prev) = prev else {
        return [false; 4];
    };
    if !rise.is_finite() || rise <= 0.0 {
        return [false; 4];
    }
    let threshold = (rise * 255.0 - 1e-4).max(f32::MIN_POSITIVE);
    let mut hits = [false; 4];
    for (band, hit) in hits.iter_mut().enumerate().take(count) {
        *hit = side_jumped(
            curr.peak.left[band],
            prev.peak.left[band],
            curr.floor.left[band],
            threshold,
        ) || side_jumped(
            curr.peak.right[band],
            prev.peak.right[band],
            curr.floor.right[band],
            threshold,
        );
    }
    hits
}

fn hit_order(levels: [u8; 4], hits: [bool; 4], count: usize) -> ([usize; 4], usize) {
    let mut order = [0_usize; 4];
    let mut len = 0;
    for band in 0..count {
        if hits[band] && levels[band] > 0 {
            order[len] = band;
            len += 1;
        }
    }
    order[..len].sort_by_key(|&band| (Reverse(levels[band]), band));
    (order, len)
}

pub(super) fn hit_segments(
    levels: [u8; 4],
    hits: [bool; 4],
    count: usize,
) -> ([LineSegment; 4], usize) {
    let mut order = [0_usize; 4];
    let mut active = 0;
    for band in 0..count {
        if hits[band] && levels[band] > 0 {
            order[active] = band;
            active += 1;
        }
    }
    order[..active].sort_by_key(|&band| (levels[band], Reverse(band)));
    segments_from_sorted(&order[..active], levels)
}

fn side_jumped(curr_peak: u8, prev_peak: u8, floor: u8, threshold: f32) -> bool {
    let up = f32::from(curr_peak.saturating_sub(prev_peak));
    let over = f32::from(curr_peak.saturating_sub(floor));
    up >= threshold && over >= threshold
}

fn segments_from_sorted(order: &[usize], levels: [u8; 4]) -> ([LineSegment; 4], usize) {
    let mut out = [LineSegment {
        band: 0,
        end: 0.0,
        start: 0.0,
    }; 4];
    let mut len = 0;
    let mut prev = 0.0_f32;
    for &band in order {
        let h = f32::from(levels[band]) / 255.0;
        if h <= prev {
            continue;
        }
        out[len] = LineSegment {
            band,
            end: h,
            start: prev,
        };
        len += 1;
        prev = h;
    }
    (out, len)
}

/// Draws a full-track overview or micro waveform in three opaque layers.
pub(super) fn draw_overview(list: &mut DrawListBuilder, bounds: Rect, wave: OverviewWave<'_>) {
    let step = bars::step(wave.metrics);
    let columns = bars::columns(bounds, wave.metrics).min(wave.buckets.len());
    if columns == 0 {
        return;
    }
    let lookback = lookback_buckets(wave.metrics.attack_lookback_ms);
    let folded: Vec<Option<FoldedBar>> = (0..columns)
        .map(|col| {
            let start = col * wave.buckets.len() / columns;
            let end = ((col + 1) * wave.buckets.len() / columns)
                .max(start + 1)
                .min(wave.buckets.len());
            fold_bucket_range(wave.buckets, start..end, lookback, wave.bands)
        })
        .collect();
    let plan = BarLayerPlan {
        bands: wave.bands,
        folded: &folded,
        metrics: wave.metrics,
        played: wave.played,
        tones: wave.tones,
        vis_range: 0..columns,
    };
    emit_bars(list, bounds, &plan, |col| {
        let col_x: f32 = col.as_();
        bounds.x + wave.metrics.content_inset + col_x * step + wave.metrics.bar_width / 2.0
    });
}

#[cfg(test)]
pub(super) fn draw_window(list: &mut DrawListBuilder, bounds: Rect, view: WindowBars<'_>) {
    const PAD: i64 = 3;

    if view.buckets.is_empty() {
        return;
    }
    let window = window_bounds(view.position, view.zoom);
    let window_width = bounds.w.round();
    let step = bars::step(view.metrics);
    let Some(grid) = bar_grid(window_width, step, view.zoom, &window) else {
        return;
    };
    if grid.last <= grid.first {
        return;
    }
    let fold_first = grid.first - PAD;
    let fold_last = grid.last + PAD;
    let Ok(pad_usize) = usize::try_from(PAD) else {
        return;
    };
    let Ok(vis_len) = usize::try_from(grid.last - grid.first) else {
        return;
    };
    let lookback = lookback_buckets(view.metrics.attack_lookback_ms);
    let folded: Vec<Option<FoldedBar>> = (fold_first..fold_last)
        .map(|bar| {
            let range = bar_bucket_range(bar, grid.norm_width, view.buckets.len());
            fold_bucket_range(view.buckets, range, lookback, view.bands)
        })
        .collect();
    let plan = BarLayerPlan {
        bands: view.bands,
        folded: &folded,
        metrics: view.metrics,
        played: view.played,
        tones: view.tones,
        vis_range: pad_usize..pad_usize + vis_len,
    };
    emit_bars(list, bounds, &plan, |idx| {
        let idx_i64 = i64::try_from(idx).unwrap_or(0);
        let bar_f: f32 = (fold_first + idx_i64).as_();
        bounds.x
            + norm_to_x(bar_f * grid.norm_width, &window, window_width)
            + view.metrics.bar_width / 2.0
    });
}

fn emit_bars(
    list: &mut DrawListBuilder,
    bounds: Rect,
    plan: &BarLayerPlan<'_>,
    center_x_of: impl Fn(usize) -> f32,
) {
    let available_height = (bounds.h / 2.0 - plan.metrics.content_inset).max(0.0);
    if available_height <= 0.0 || plan.folded.is_empty() {
        return;
    }
    let count = band_count(plan.bands);
    let smoothed: Vec<Option<SmoothedHeights>> = (0..plan.folded.len())
        .map(|idx| smooth_at(plan.folded, idx, count))
        .collect();
    emit_isolated_shapes(list, bounds, plan, &smoothed, &center_x_of);
    emit_connected_shapes(list, bounds, plan, &smoothed, &center_x_of);
    emit_peak_lines(list, bounds, plan, &center_x_of);
    emit_hit_lines(list, bounds, plan, &center_x_of);
}

fn emit_isolated_shapes(
    list: &mut DrawListBuilder,
    bounds: Rect,
    plan: &BarLayerPlan<'_>,
    smoothed: &[Option<SmoothedHeights>],
    center_x_of: &impl Fn(usize) -> f32,
) {
    let half_bar = plan.metrics.bar_width / 2.0;
    for idx in plan.vis_range.clone() {
        let Some(only) = smoothed[idx] else {
            continue;
        };
        if has_neighbor(smoothed, idx) {
            continue;
        }
        let center = center_x_of(idx);
        emit_column_quads(
            list,
            bounds,
            plan,
            (center - half_bar, center + half_bar, only, only),
        );
    }
}

fn has_neighbor(smoothed: &[Option<SmoothedHeights>], idx: usize) -> bool {
    let prev = idx > 0 && smoothed[idx - 1].is_some();
    let next = idx + 1 < smoothed.len() && smoothed[idx + 1].is_some();
    prev || next
}

fn emit_connected_shapes(
    list: &mut DrawListBuilder,
    bounds: Rect,
    plan: &BarLayerPlan<'_>,
    smoothed: &[Option<SmoothedHeights>],
    center_x_of: &impl Fn(usize) -> f32,
) {
    let half_bar = plan.metrics.bar_width / 2.0;
    let start = plan.vis_range.start.saturating_sub(1);
    let end = (plan.vis_range.end + 1).min(smoothed.len());
    for idx in start..end.saturating_sub(1) {
        let (Some(a), Some(b)) = (smoothed[idx], smoothed[idx + 1]) else {
            continue;
        };
        let xa = column_start_x(smoothed, idx, center_x_of(idx), half_bar);
        let xb = column_end_x(smoothed, idx + 1, center_x_of(idx + 1), half_bar);
        emit_column_quads(list, bounds, plan, (xa, xb, a, b));
    }
}

fn column_start_x(
    smoothed: &[Option<SmoothedHeights>],
    idx: usize,
    center: f32,
    half_bar: f32,
) -> f32 {
    if idx > 0 && smoothed[idx - 1].is_some() {
        center
    } else {
        center - half_bar
    }
}

fn column_end_x(
    smoothed: &[Option<SmoothedHeights>],
    idx: usize,
    center: f32,
    half_bar: f32,
) -> f32 {
    if idx + 1 < smoothed.len() && smoothed[idx + 1].is_some() {
        center
    } else {
        center + half_bar
    }
}

fn emit_column_quads(
    list: &mut DrawListBuilder,
    bounds: Rect,
    plan: &BarLayerPlan<'_>,
    (xa, xb, a, b): (f32, f32, SmoothedHeights, SmoothedHeights),
) {
    if xb <= bounds.x || xa >= bounds.x + bounds.w || xb <= xa {
        return;
    }
    let count = band_count(plan.bands);
    let available = (bounds.h / 2.0 - plan.metrics.content_inset).max(0.0);
    let axis = bounds.y + bounds.h / 2.0;
    for (side_a, side_b, above) in [(a.left, b.left, true), (a.right, b.right, false)] {
        let (order, order_len) = shape_column_order(side_a, side_b, count);
        for &band in &order[..order_len] {
            let ha = side_a[band] * available;
            let hb = side_b[band] * available;
            emit_band_quad(
                list,
                QuadSpan {
                    above,
                    axis,
                    ha,
                    hb,
                    xa,
                    xb,
                },
                plan.tones[band].shape,
                plan.played,
            );
        }
    }
}

fn emit_peak_lines(
    list: &mut DrawListBuilder,
    bounds: Rect,
    plan: &BarLayerPlan<'_>,
    center_x_of: &impl Fn(usize) -> f32,
) {
    let count = band_count(plan.bands);
    let available = (bounds.h / 2.0 - plan.metrics.content_inset).max(0.0);
    let axis = bounds.y + bounds.h / 2.0;
    let line_w = line_width_logical(plan.metrics.bar_width, plan.metrics.line_width);
    for idx in plan.vis_range.clone() {
        let Some(bar) = plan.folded[idx] else {
            continue;
        };
        let center_x = center_x_of(idx);
        let Some(left) = visible_line_left(bounds, center_x, line_w) else {
            continue;
        };
        let bar_tones = bar_tones_at(plan, center_x);
        for (side, above) in [(bar.peak.left, true), (bar.peak.right, false)] {
            let (segments, seg_len) = peak_segments(side, count);
            emit_line_segments(
                list,
                (axis, available, left, line_w, above),
                &segments[..seg_len],
                &bar_tones,
            );
        }
    }
}

fn emit_line_segments(
    list: &mut DrawListBuilder,
    (axis, available, left, line_w, above): (f32, f32, f32, f32, bool),
    segments: &[LineSegment],
    bar_tones: &[WaveBandTones; 4],
) {
    for seg in segments {
        let start_h = seg.start * available;
        let end_h = seg.end * available;
        let seg_h = end_h - start_h;
        if seg_h <= 0.0 {
            continue;
        }
        let y = if above { axis - end_h } else { axis + start_h };
        list.fill_rect(
            Rect {
                h: seg_h,
                w: line_w,
                x: left,
                y,
            },
            bar_tones[seg.band].line,
        );
    }
}

fn emit_hit_lines(
    list: &mut DrawListBuilder,
    bounds: Rect,
    plan: &BarLayerPlan<'_>,
    center_x_of: &impl Fn(usize) -> f32,
) {
    let count = band_count(plan.bands);
    let available = (bounds.h / 2.0 - plan.metrics.content_inset).max(0.0);
    let axis = bounds.y + bounds.h / 2.0;
    let line_w = line_width_logical(plan.metrics.bar_width, plan.metrics.line_width);
    for idx in plan.vis_range.clone() {
        let Some(bar) = plan.folded[idx] else {
            continue;
        };
        let prev = idx
            .checked_sub(1)
            .and_then(|prev_idx| plan.folded[prev_idx]);
        let hits = band_hits(bar, prev, plan.metrics.transient_rise, count);
        if !hits[..count].iter().any(|&hit| hit) {
            continue;
        }
        let center_x = center_x_of(idx);
        let Some(left) = visible_line_left(bounds, center_x, line_w) else {
            continue;
        };
        let bar_tones = bar_tones_at(plan, center_x);
        for (side, above) in [(bar.peak.left, true), (bar.peak.right, false)] {
            emit_side_hits(
                list,
                (axis, available, left, line_w, above),
                (side, hits, count),
                &bar_tones,
            );
        }
    }
}

fn emit_side_hits(
    list: &mut DrawListBuilder,
    (axis, available, left, line_w, above): (f32, f32, f32, f32, bool),
    (side, hits, count): ([u8; 4], [bool; 4], usize),
    bar_tones: &[WaveBandTones; 4],
) {
    let (order, order_len) = hit_order(side, hits, count);
    for &band in &order[..order_len] {
        let height = f32::from(side[band]) / 255.0 * available;
        if height <= 0.0 {
            continue;
        }
        let y = if above { axis - height } else { axis };
        list.fill_rect(
            Rect {
                h: height,
                w: line_w,
                x: left,
                y,
            },
            bar_tones[band].hit,
        );
    }
}

fn visible_line_left(bounds: Rect, center_x: f32, line_w: f32) -> Option<f32> {
    let left = center_x - line_w / 2.0;
    (left + line_w > bounds.x && left < bounds.x + bounds.w).then_some(left)
}

fn bar_tones_at(plan: &BarLayerPlan<'_>, center_x: f32) -> [WaveBandTones; 4] {
    plan.played.map_or(plan.tones, |played| {
        plan.tones.map(|band| played.tones(center_x, band))
    })
}

fn emit_band_quad(list: &mut DrawListBuilder, quad: QuadSpan, color: Rgba, played: Option<Played>) {
    if quad.xb <= quad.xa || (quad.ha <= 0.0 && quad.hb <= 0.0) {
        return;
    }
    let Some(played) = played else {
        emit_quad(list, quad, color);
        return;
    };
    let split = played.end_x();
    if !split.is_finite() || split <= quad.xa {
        emit_quad(list, quad, color);
    } else if split >= quad.xb {
        emit_quad(list, quad, played.composited_color(color));
    } else {
        let t = (split - quad.xa) / (quad.xb - quad.xa);
        let hm = quad.ha + (quad.hb - quad.ha) * t;
        emit_quad(
            list,
            QuadSpan {
                hb: hm,
                xb: split,
                ..quad
            },
            played.composited_color(color),
        );
        emit_quad(
            list,
            QuadSpan {
                ha: hm,
                xa: split,
                ..quad
            },
            color,
        );
    }
}

fn emit_quad(list: &mut DrawListBuilder, quad: QuadSpan, color: Rgba) {
    if quad.xb <= quad.xa || (quad.ha <= 0.0 && quad.hb <= 0.0) {
        return;
    }
    let ya = if quad.above {
        quad.axis - quad.ha
    } else {
        quad.axis + quad.ha
    };
    let yb = if quad.above {
        quad.axis - quad.hb
    } else {
        quad.axis + quad.hb
    };
    let path = list.path(
        FillRule::NonZero,
        [
            Verb::MoveTo(Pt {
                x: quad.xa,
                y: quad.axis,
            }),
            Verb::LineTo(Pt { x: quad.xa, y: ya }),
            Verb::LineTo(Pt { x: quad.xb, y: yb }),
            Verb::LineTo(Pt {
                x: quad.xb,
                y: quad.axis,
            }),
            Verb::Close,
        ],
    );
    list.fill_path(path, color);
}
