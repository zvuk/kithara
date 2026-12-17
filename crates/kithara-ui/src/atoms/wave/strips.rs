use std::{
    collections::{HashMap, hash_map::Entry},
    ops::Range,
};

use kithara_platform::sync::Arc;
use num_traits::cast::AsPrimitive;

use super::{
    layers::{
        LineSegment, SmoothedHeights, band_hits, hit_segments, peak_segments, shape_column_order,
        smooth_at,
    },
    zoom_math::{FoldedBar, band_count, bar_bucket_range, fold_bucket_range},
};
use crate::{
    draw::{Image, ImageId, Rect, Rgba},
    render::{WaveBandTones, WaveBands, WaveBucket},
    skin::WaveSkin,
};

pub(crate) mod consts {
    /// Bars retained per scrolling strip, before the one-bar overlap pad on
    /// either side. Upload tiles bound the image dimensions independently.
    pub(crate) const STRIP_BARS: i64 = 128;

    /// One extra bar rasterised on each side of a strip so integer device-pixel
    /// clip boundaries never sample across a texture edge.
    pub(crate) const STRIP_PAD_BARS: i64 = 1;

    pub(super) const TOTAL_STRIP_BARS: u32 = 130;
}

/// Device-pixel geometry of a strip for one wave box and display scale.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct StripGeometry {
    pub(crate) height_logical: f32,
    pub(crate) inset_px: f32,
    pub(crate) scale: f32,
    pub(crate) step_logical: f32,
    pub(crate) bar_px: u32,
    pub(crate) gap_px: u32,
    pub(crate) height_px: u32,
    pub(crate) line_px: u32,
    pub(crate) pitch_px: u32,
}

impl StripGeometry {
    pub(crate) fn new(bounds: Rect, metrics: WaveSkin, scale: f32) -> Option<Self> {
        let scale = if scale.is_finite() && scale > 0.0 {
            scale
        } else {
            1.0
        };
        if bounds.w <= 0.0 || bounds.h <= 0.0 || metrics.bar_width <= 0.0 {
            return None;
        }
        let bar_px: u32 = (metrics.bar_width * scale).round().max(1.0).as_();
        let gap_px: u32 = if metrics.bar_gap > 0.0 {
            (metrics.bar_gap * scale).round().max(1.0).as_()
        } else {
            0
        };
        let min_line_f = scale.round().max(1.0);
        let bar_f: f32 = bar_px.as_();
        let line_px: u32 = (bar_f * metrics.line_width)
            .round()
            .max(min_line_f)
            .min(bar_f)
            .as_();
        let pitch_px = bar_px.saturating_add(gap_px);
        let height_px: u32 = (bounds.h * scale).round().max(1.0).as_();
        let pitch_f: f32 = pitch_px.as_();
        let height_f: f32 = height_px.as_();
        Some(Self {
            bar_px,
            gap_px,
            height_px,
            line_px,
            pitch_px,
            scale,
            height_logical: height_f / scale,
            inset_px: (metrics.content_inset * scale).max(0.0),
            step_logical: pitch_f / scale,
        })
    }

    pub(crate) fn strip_width_logical(self) -> f32 {
        let width_f: f32 = self.strip_width_px().as_();
        width_f / self.scale
    }

    pub(crate) fn strip_width_px(self) -> u32 {
        consts::TOTAL_STRIP_BARS.saturating_mul(self.pitch_px)
    }
}

/// Waveform buckets with optional shared allocation identity.
#[derive(Clone, Copy)]
pub(crate) enum WaveBuckets<'wave> {
    Shared(&'wave Arc<[WaveBucket]>),
    Borrowed(&'wave [WaveBucket]),
}

impl<'wave> WaveBuckets<'wave> {
    pub(crate) fn as_slice(self) -> &'wave [WaveBucket] {
        match self {
            Self::Shared(buckets) => buckets,
            Self::Borrowed(buckets) => buckets,
        }
    }
}

/// Opaque waveform source identity issued by [`WaveStrips::bind`].
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(crate) struct WaveSource(u64);

struct BoundSource {
    buckets: Arc<[WaveBucket]>,
    id: WaveSource,
}

/// Shared key fields across every strip of the current waveform view.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(crate) struct StripScope {
    pub(crate) bands: WaveBands,
    pub(crate) source: WaveSource,
    pub(crate) bg_rgba: [u8; 4],
    pub(crate) bar_px: u32,
    pub(crate) gap_px: u32,
    pub(crate) height_px: u32,
    pub(crate) inset_px_bits: u32,
    pub(crate) line_px: u32,
    pub(crate) rise_bits: u32,
    pub(crate) width_key: u32,
    pub(crate) zoom_bits: u32,
    pub(crate) revision: u64,
    pub(crate) bucket_count: usize,
    pub(crate) lookback_buckets: usize,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
struct StripKey {
    scope: StripScope,
    tones_rgba: [[[u8; 4]; 3]; 4],
    first_bar: i64,
}

#[derive(Clone, Copy, Eq, Hash, PartialEq)]
struct MarkKey {
    rgba: [u8; 4],
    width_px: u32,
}

/// Retained strip and mark image cache owned by one wave atom instance.
#[derive(Default)]
pub(crate) struct WaveStrips {
    marks: HashMap<MarkKey, Image>,
    strips: HashMap<StripKey, Vec<StripTile>>,
    source: Option<BoundSource>,
    next_source_id: u64,
}

/// One padded upload image and its non-overlapping core, in strip texels.
pub(crate) struct StripTile {
    pub(crate) image: Image,
    pub(crate) core_x_px: Range<u32>,
    pub(crate) core_y_px: Range<u32>,
    pub(crate) x_px: u32,
    pub(crate) y_px: u32,
}

/// Inputs needed to rasterise or fetch one strip.
pub(crate) struct StripRequest<'wave> {
    pub(crate) buckets: &'wave [WaveBucket],
    pub(crate) geom: StripGeometry,
    pub(crate) scope: StripScope,
    pub(crate) tones: [WaveBandTones; 4],
    pub(crate) norm_width: f32,
    pub(crate) first_bar: i64,
}

struct ProjectedSegments {
    y_bounds: Range<f32>,
    ranges: [(Range<f32>, [u8; 4]); 4],
    count: usize,
}

struct TileCanvas<'buf> {
    buf: &'buf mut [u8],
    available_h: f32,
    axis: f32,
    top_px: f32,
    width: usize,
}

impl TileCanvas<'_> {
    fn paint_segments(
        &mut self,
        x: Range<usize>,
        above: bool,
        segments: &[LineSegment],
        color_of: impl Fn(usize) -> [u8; 4],
    ) {
        if x.is_empty() || segments.is_empty() {
            return;
        }
        let Some(ProjectedSegments {
            y_bounds,
            ranges,
            count,
        }) = self.project_segments(above, segments, color_of)
        else {
            return;
        };
        let rows = self.buf.chunks_exact_mut(self.width * 4);
        let height: f32 = rows.len().as_();
        let y_start: usize = y_bounds.start.floor().max(0.0).as_();
        let y_end: usize = y_bounds.end.ceil().min(height).as_();
        for (row, pixels) in rows.enumerate().take(y_end).skip(y_start) {
            blend_row_segments(&mut pixels[x.start * 4..x.end * 4], row, &ranges[..count]);
        }
    }

    fn paint_span(&mut self, x: Range<usize>, above: bool, height: f32, color: [u8; 4]) {
        if height <= 0.0 || x.is_empty() {
            return;
        }
        let (top, bot) = if above {
            (self.axis - height, self.axis)
        } else {
            (self.axis, self.axis + height)
        };
        rasterise_band(
            self.buf,
            self.width,
            x,
            top - self.top_px..bot - self.top_px,
            color,
        );
    }

    fn project_segments(
        &self,
        above: bool,
        segments: &[LineSegment],
        color_of: impl Fn(usize) -> [u8; 4],
    ) -> Option<ProjectedSegments> {
        let mut ranges = [const { (0.0..0.0, [0_u8; 4]) }; 4];
        let mut count = 0_usize;
        let mut min_y = f32::INFINITY;
        let mut max_y = f32::NEG_INFINITY;
        for seg in segments {
            let Some(yr) = self.segment_y_range(above, *seg) else {
                continue;
            };
            min_y = min_y.min(yr.start);
            max_y = max_y.max(yr.end);
            ranges[count] = (yr, color_of(seg.band));
            count += 1;
        }
        let y_bounds = min_y..max_y;
        (count > 0).then_some(ProjectedSegments {
            y_bounds,
            ranges,
            count,
        })
    }

    fn segment_y_range(&self, above: bool, seg: LineSegment) -> Option<Range<f32>> {
        let start_h = seg.start * self.available_h;
        let end_h = seg.end * self.available_h;
        if end_h <= start_h {
            return None;
        }
        let (top, bot) = if above {
            (
                self.axis - end_h - self.top_px,
                self.axis - start_h - self.top_px,
            )
        } else {
            (
                self.axis + start_h - self.top_px,
                self.axis + end_h - self.top_px,
            )
        };
        Some(top..bot)
    }
}

fn row_coverage(yf: f32, ranges: &[(Range<f32>, [u8; 4])]) -> (f32, [f32; 3]) {
    let mut total_alpha = 0.0_f32;
    let mut sum_rgb = [0.0_f32; 3];
    for (yr, color) in ranges {
        let cov = ((yf + 1.0).min(yr.end) - yf.max(yr.start)).clamp(0.0, 1.0);
        if cov <= 0.0 {
            continue;
        }
        let alpha = cov * (f32::from(color[3]) / 255.0);
        total_alpha += alpha;
        sum_rgb[0] += f32::from(color[0]) * alpha;
        sum_rgb[1] += f32::from(color[1]) * alpha;
        sum_rgb[2] += f32::from(color[2]) * alpha;
    }
    (total_alpha, sum_rgb)
}

fn blend_row_segments(slice: &mut [u8], row: usize, ranges: &[(Range<f32>, [u8; 4])]) {
    let yf: f32 = row.as_();
    let (total_alpha, sum_rgb) = row_coverage(yf, ranges);
    if total_alpha <= 0.0 {
        return;
    }
    let pixels = slice.as_chunks_mut::<4>().0;
    let Some((first, rest)) = pixels.split_first_mut() else {
        return;
    };
    if total_alpha >= 1.0 - 1e-4 {
        for ch in 0..3 {
            first[ch] = (sum_rgb[ch] / total_alpha).round().clamp(0.0, 255.0).as_();
        }
    } else {
        let inv = 1.0 - total_alpha;
        for ch in 0..3 {
            let blended = f32::from(first[ch]).mul_add(inv, sum_rgb[ch]);
            first[ch] = blended.round().clamp(0.0, 255.0).as_();
        }
    }
    first[3] = 255;
    rest.fill(*first);
}

impl WaveStrips {
    pub(crate) fn bind(&mut self, buckets: WaveBuckets<'_>) -> WaveSource {
        match (&mut self.source, buckets) {
            (Some(bound), WaveBuckets::Shared(shared)) if Arc::ptr_eq(&bound.buckets, shared) => {
                return bound.id;
            }
            (Some(bound), WaveBuckets::Shared(shared))
                if bound.buckets.as_ref() == shared.as_ref() =>
            {
                bound.buckets = Arc::clone(shared);
                return bound.id;
            }
            (Some(bound), WaveBuckets::Borrowed(slice)) if bound.buckets.as_ref() == slice => {
                return bound.id;
            }
            _ => {}
        }
        self.strips.clear();
        self.next_source_id = self.next_source_id.wrapping_add(1);
        let id = WaveSource(self.next_source_id);
        let owned = match buckets {
            WaveBuckets::Shared(shared) => Arc::clone(shared),
            WaveBuckets::Borrowed(slice) => Arc::from(slice),
        };
        self.source = Some(BoundSource { id, buckets: owned });
        id
    }

    pub(crate) fn clear(&mut self) {
        self.strips.clear();
        self.source = None;
    }

    /// Cached `(width_px + 2) x 1` image for a sub-pixel vertical mark.
    ///
    /// Border texels carry the mark's RGB with zero alpha so linear sampling
    /// produces exact analytical coverage with no dark fringing on straight-
    /// alpha backends.
    pub(crate) fn mark_image(&mut self, width_px: u32, color: Rgba) -> Option<Image> {
        let width_px = width_px.max(1);
        let rgba = rgba_bytes(color);
        let key = MarkKey { rgba, width_px };
        if let Some(cached) = self.marks.get(&key) {
            return Some(cached.clone());
        }
        let total_w = width_px.checked_add(2)?;
        let border = [rgba[0], rgba[1], rgba[2], 0];
        let total_w_usize = usize::try_from(total_w).ok()?;
        let pixels: Arc<[u8]> = (0..total_w_usize)
            .flat_map(|col| {
                if col == 0 || col + 1 == total_w_usize {
                    border
                } else {
                    rgba
                }
            })
            .collect();
        let id = ImageId::new(&format!(
            "wave-mark:{width_px}:{:02x}{:02x}{:02x}{:02x}",
            rgba[0], rgba[1], rgba[2], rgba[3]
        ));
        let image = Image::pixels(id, total_w, 1, pixels)?;
        self.marks.insert(key, image.clone());
        Some(image)
    }

    /// Retains only strips for the active scope within `[min_bar, max_bar]`.
    pub(crate) fn prune(&mut self, scope: StripScope, min_bar: i64, max_bar: i64) {
        self.strips.retain(|key, _| {
            key.scope == scope && key.first_bar >= min_bar && key.first_bar <= max_bar
        });
    }

    #[cfg(test)]
    pub(crate) fn strip_count(&self) -> usize {
        self.strips.len()
    }

    pub(crate) fn strip_images(&mut self, request: &StripRequest<'_>) -> Option<&[StripTile]> {
        let key = StripKey {
            first_bar: request.first_bar,
            scope: request.scope,
            tones_rgba: tones_rgba_bytes(request.tones),
        };
        let tiles = match self.strips.entry(key) {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(entry) => entry.insert(rasterise_strip(request, key)?),
        };
        Some(tiles)
    }
}

pub(crate) fn rgba_bytes(color: Rgba) -> [u8; 4] {
    [
        channel_byte(color.r),
        channel_byte(color.g),
        channel_byte(color.b),
        channel_byte(color.a),
    ]
}

fn tones_rgba_bytes(tones: [WaveBandTones; 4]) -> [[[u8; 4]; 3]; 4] {
    tones.map(|band| {
        [
            rgba_bytes(band.shape),
            rgba_bytes(band.line),
            rgba_bytes(band.hit),
        ]
    })
}

fn channel_byte(channel: f32) -> u8 {
    (channel.clamp(0.0, 1.0) * 255.0).round().as_()
}

fn blend_opaque(dst: &mut [u8], src: [u8; 4], coverage: f32) {
    let alpha = (f32::from(src[3]) / 255.0) * coverage.clamp(0.0, 1.0);
    if alpha <= 0.0 {
        return;
    }
    if alpha >= 1.0 - 1e-4 {
        dst[0] = src[0];
        dst[1] = src[1];
        dst[2] = src[2];
        dst[3] = 255;
        return;
    }
    let inv = 1.0 - alpha;
    for idx in 0..3 {
        let blended = f32::from(src[idx]).mul_add(alpha, f32::from(dst[idx]) * inv);
        dst[idx] = blended.round().clamp(0.0, 255.0).as_();
    }
    dst[3] = 255;
}

fn rasterise_band(buf: &mut [u8], width: usize, x: Range<usize>, y: Range<f32>, color: [u8; 4]) {
    let rows = buf.chunks_exact_mut(width * 4);
    let height: f32 = rows.len().as_();
    let y_start: usize = y.start.floor().max(0.0).as_();
    let y_end: usize = y.end.ceil().min(height).as_();
    for (row, pixels) in rows.enumerate().take(y_end).skip(y_start) {
        let yf: f32 = row.as_();
        let coverage = ((yf + 1.0).min(y.end) - yf.max(y.start)).clamp(0.0, 1.0);
        let pixels = pixels[x.start * 4..x.end * 4].as_chunks_mut::<4>().0;
        if let Some((first, rest)) = pixels.split_first_mut() {
            blend_opaque(first, color, coverage);
            rest.fill(*first);
        }
    }
}

fn tile_spans(
    len: u32,
    max_tile: u32,
) -> Option<impl ExactSizeIterator<Item = Range<u32>> + Clone> {
    if len == 0 || max_tile == 0 {
        return None;
    }
    let count = if len <= max_tile {
        1
    } else {
        let core_max = max_tile.checked_sub(3)?;
        if core_max < 2 {
            return None;
        }
        len.div_ceil(core_max)
    };
    let base = len / count;
    let extra = len % count;
    Some((0..count).map(move |index| {
        let start = index * base + index.min(extra);
        let end = start + base + u32::from(index < extra);
        start..end
    }))
}

fn rasterise_strip(request: &StripRequest<'_>, key: StripKey) -> Option<Vec<StripTile>> {
    /// Leave atlas border room and stay strictly below `iced_wgpu`'s async upload threshold.
    const MAX_EDGE: u32 = 2046;
    const MAX_RGBA_BYTES: u32 = 2 * 1024 * 1024 - 1;

    let width = request.geom.strip_width_px();
    let height = request.geom.height_px;
    if width == 0 || height == 0 {
        return None;
    }
    let tile_width = width.min(MAX_EDGE);
    let tile_height = (MAX_RGBA_BYTES / 4).checked_div(tile_width)?.min(MAX_EDGE);
    let x_spans = tile_spans(width, tile_width)?;
    let y_spans = tile_spans(height, tile_height)?;
    let mut tiles: Vec<StripTile> = Vec::with_capacity(x_spans.len() * y_spans.len());
    for core_y in y_spans {
        let y_start = core_y.start.saturating_sub(1);
        let y_end = if core_y.end < height {
            core_y.end.saturating_add(2).min(height)
        } else {
            height
        };
        for core_x in x_spans.clone() {
            let x_start = core_x.start.saturating_sub(1);
            let x_end = if core_x.end < width {
                core_x.end.saturating_add(2).min(width)
            } else {
                width
            };
            let x = x_start..x_end;
            let y = y_start..y_end;
            tiles.push(StripTile {
                core_x_px: core_x,
                core_y_px: core_y.clone(),
                image: rasterise_tile(request, key, x.clone(), y.clone())?,
                x_px: x.start,
                y_px: y.start,
            });
        }
    }
    Some(tiles)
}

fn clip_tile_x(start_px: i64, end_px: i64, tile_x: &Range<u32>) -> Option<Range<usize>> {
    let tile_start = i64::from(tile_x.start);
    let tile_end = i64::from(tile_x.end);
    let c0 = start_px.max(tile_start);
    let c1 = end_px.min(tile_end);
    if c1 <= c0 {
        return None;
    }
    let x0 = usize::try_from(c0 - tile_start).ok()?;
    let x1 = usize::try_from(c1 - tile_start).ok()?;
    Some(x0..x1)
}

struct TilePlan {
    tile_x: Range<u32>,
    geom: StripGeometry,
    folded: Vec<Option<FoldedBar>>,
    smoothed: Vec<Option<SmoothedHeights>>,
    tones_rgba: [[[u8; 4]; 3]; 4],
    rise: f32,
    fold_first: i64,
    start_bar: i64,
    first_slot: u32,
    last_slot: u32,
    count: usize,
}

impl TilePlan {
    fn new(request: &StripRequest<'_>, key: StripKey, tile_x: Range<u32>) -> Option<Self> {
        const PAD_SLOTS: i64 = 4;

        let geom = request.geom;
        let start_bar = request.first_bar - consts::STRIP_PAD_BARS;
        let first_slot = tile_x.start / geom.pitch_px;
        let last_slot = tile_x
            .end
            .div_ceil(geom.pitch_px)
            .min(consts::TOTAL_STRIP_BARS);
        let fold_first = start_bar + i64::from(first_slot) - PAD_SLOTS;
        let fold_last = start_bar + i64::from(last_slot) + PAD_SLOTS;
        let fold_len = usize::try_from(fold_last - fold_first).ok()?;
        let count = band_count(request.scope.bands);
        let folded: Vec<Option<FoldedBar>> = (fold_first..fold_last)
            .map(|bar| {
                let range = bar_bucket_range(bar, request.norm_width, request.buckets.len());
                fold_bucket_range(
                    request.buckets,
                    range,
                    request.scope.lookback_buckets,
                    request.scope.bands,
                )
            })
            .collect();
        let smoothed: Vec<Option<SmoothedHeights>> = (0..fold_len)
            .map(|idx| smooth_at(&folded, idx, count))
            .collect();
        Some(Self {
            tile_x,
            geom,
            folded,
            smoothed,
            fold_first,
            start_bar,
            first_slot,
            last_slot,
            count,
            rise: f32::from_bits(request.scope.rise_bits),
            tones_rgba: key.tones_rgba,
        })
    }

    fn center_col(&self, slot: i64) -> i64 {
        let half = i64::from(self.geom.bar_px) / 2;
        self.left_px(slot).saturating_add(half)
    }

    fn center_f(&self, slot: i64) -> f32 {
        let pitch_f: f32 = self.geom.pitch_px.as_();
        let bar_f: f32 = self.geom.bar_px.as_();
        AsPrimitive::<f32>::as_(slot).mul_add(pitch_f, bar_f * 0.5)
    }

    fn column_x_span(&self, slot: i64, idx: usize) -> (i64, i64, f32, f32) {
        let prev = idx > 0 && self.smoothed[idx - 1].is_some();
        let next = idx + 2 < self.smoothed.len() && self.smoothed[idx + 2].is_some();
        let xa_i64 = if prev {
            self.center_col(slot)
        } else {
            self.left_px(slot)
        };
        let xb_i64 = if next {
            self.center_col(slot + 1)
        } else {
            self.right_px(slot + 1)
        };
        let xa_f = if prev {
            self.center_f(slot)
        } else {
            AsPrimitive::<f32>::as_(self.left_px(slot))
        };
        let xb_f = if next {
            self.center_f(slot + 1)
        } else {
            AsPrimitive::<f32>::as_(self.right_px(slot + 1))
        };
        (xa_i64, xb_i64, xa_f, xb_f)
    }

    fn has_neighbor(&self, idx: usize) -> bool {
        let prev = idx > 0 && self.smoothed[idx - 1].is_some();
        let next = idx + 1 < self.smoothed.len() && self.smoothed[idx + 1].is_some();
        prev || next
    }

    fn idx_of(&self, slot: i64) -> Option<usize> {
        usize::try_from((self.start_bar + slot) - self.fold_first).ok()
    }

    fn left_px(&self, slot: i64) -> i64 {
        slot.saturating_mul(i64::from(self.geom.pitch_px))
    }

    fn line_cols(&self, slot: i64) -> Option<Range<usize>> {
        let offset = i64::from((self.geom.bar_px.saturating_sub(self.geom.line_px)) / 2);
        let start = self.left_px(slot).saturating_add(offset);
        clip_tile_x(
            start,
            start.saturating_add(i64::from(self.geom.line_px)),
            &self.tile_x,
        )
    }

    fn paint_connected_shapes(&self, canvas: &mut TileCanvas<'_>) -> Option<()> {
        for slot in (i64::from(self.first_slot) - 1)..i64::from(self.last_slot) {
            let idx = self.idx_of(slot)?;
            let (Some(a), Some(b)) = (self.smoothed[idx], self.smoothed[idx + 1]) else {
                continue;
            };
            let span = self.column_x_span(slot, idx);
            self.paint_sloped_pair(canvas, span, (a, b))?;
        }
        Some(())
    }

    fn paint_flat_column(
        &self,
        canvas: &mut TileCanvas<'_>,
        cols: Range<usize>,
        heights: SmoothedHeights,
    ) {
        let available_h = canvas.available_h;
        for (side, above) in [(heights.left, true), (heights.right, false)] {
            let (order, order_len) = shape_column_order(side, side, self.count);
            for &band in &order[..order_len] {
                canvas.paint_span(
                    cols.clone(),
                    above,
                    side[band] * available_h,
                    self.tones_rgba[band][0],
                );
            }
        }
    }

    fn paint_hit_lines(&self, canvas: &mut TileCanvas<'_>) -> Option<()> {
        for slot in self.first_slot..self.last_slot {
            let s = i64::from(slot);
            let idx = self.idx_of(s)?;
            let Some(bar) = self.folded[idx] else {
                continue;
            };
            let prev = idx
                .checked_sub(1)
                .and_then(|prev_idx| self.folded[prev_idx]);
            let hits = band_hits(bar, prev, self.rise, self.count);
            if !hits[..self.count].iter().any(|&hit| hit) {
                continue;
            }
            let Some(cols) = self.line_cols(s) else {
                continue;
            };
            for (side, above) in [(bar.peak.left, true), (bar.peak.right, false)] {
                let (segments, seg_len) = hit_segments(side, hits, self.count);
                canvas.paint_segments(cols.clone(), above, &segments[..seg_len], |band| {
                    self.tones_rgba[band][2]
                });
            }
        }
        Some(())
    }

    fn paint_isolated_shapes(&self, canvas: &mut TileCanvas<'_>) -> Option<()> {
        for slot in self.first_slot..self.last_slot {
            let s = i64::from(slot);
            let idx = self.idx_of(s)?;
            let Some(only) = self.smoothed[idx] else {
                continue;
            };
            if self.has_neighbor(idx) {
                continue;
            }
            let Some(cols) = clip_tile_x(self.left_px(s), self.right_px(s), &self.tile_x) else {
                continue;
            };
            self.paint_flat_column(canvas, cols, only);
        }
        Some(())
    }

    fn paint_peak_lines(&self, canvas: &mut TileCanvas<'_>) -> Option<()> {
        for slot in self.first_slot..self.last_slot {
            let s = i64::from(slot);
            let idx = self.idx_of(s)?;
            let Some(bar) = self.folded[idx] else {
                continue;
            };
            let Some(cols) = self.line_cols(s) else {
                continue;
            };
            for (side, above) in [(bar.peak.left, true), (bar.peak.right, false)] {
                let (segments, seg_len) = peak_segments(side, self.count);
                canvas.paint_segments(cols.clone(), above, &segments[..seg_len], |band| {
                    self.tones_rgba[band][1]
                });
            }
        }
        Some(())
    }

    fn paint_sloped_band(
        &self,
        canvas: &mut TileCanvas<'_>,
        (c0, c1, xa_f, span_f): (i64, i64, f32, f32),
        (ha, hb, above): (f32, f32, bool),
        color: [u8; 4],
    ) -> Option<()> {
        if ha <= 0.0 && hb <= 0.0 {
            return Some(());
        }
        let tile_start = i64::from(self.tile_x.start);
        if (ha - hb).abs() <= 1e-4 {
            let col0 = usize::try_from(c0 - tile_start).ok()?;
            let col1 = usize::try_from(c1 - tile_start).ok()?;
            canvas.paint_span(col0..col1, above, ha, color);
            return Some(());
        }
        for px in c0..c1 {
            let col = usize::try_from(px - tile_start).ok()?;
            let px_center = AsPrimitive::<f32>::as_(px) + 0.5;
            let t = ((px_center - xa_f) / span_f).clamp(0.0, 1.0);
            let h = ha + (hb - ha) * t;
            canvas.paint_span(col..col + 1, above, h, color);
        }
        Some(())
    }

    fn paint_sloped_pair(
        &self,
        canvas: &mut TileCanvas<'_>,
        (xa_i64, xb_i64, xa_f, xb_f): (i64, i64, f32, f32),
        (a, b): (SmoothedHeights, SmoothedHeights),
    ) -> Option<()> {
        let c0 = xa_i64.max(i64::from(self.tile_x.start));
        let c1 = xb_i64.min(i64::from(self.tile_x.end));
        if c1 <= c0 {
            return Some(());
        }
        let span_f = (xb_f - xa_f).max(1.0);
        let available_h = canvas.available_h;
        for (side_a, side_b, above) in [(a.left, b.left, true), (a.right, b.right, false)] {
            let (order, order_len) = shape_column_order(side_a, side_b, self.count);
            for &band in &order[..order_len] {
                self.paint_sloped_band(
                    canvas,
                    (c0, c1, xa_f, span_f),
                    (
                        side_a[band] * available_h,
                        side_b[band] * available_h,
                        above,
                    ),
                    self.tones_rgba[band][0],
                )?;
            }
        }
        Some(())
    }

    fn right_px(&self, slot: i64) -> i64 {
        self.left_px(slot)
            .saturating_add(i64::from(self.geom.bar_px))
    }
}

fn rasterise_tile(
    request: &StripRequest<'_>,
    key: StripKey,
    x: Range<u32>,
    y: Range<u32>,
) -> Option<Image> {
    let geom = request.geom;
    let width_px = x.end - x.start;
    let height_px = y.end - y.start;
    let width_usize = usize::try_from(width_px).ok()?;
    let height_usize = usize::try_from(height_px).ok()?;
    let pixel_count = width_usize.checked_mul(height_usize)?;

    let bg = [
        request.scope.bg_rgba[0],
        request.scope.bg_rgba[1],
        request.scope.bg_rgba[2],
        255,
    ];
    let mut pixels: Arc<[u8]> = std::iter::repeat_n(bg, pixel_count).flatten().collect();
    let buf = Arc::get_mut(&mut pixels)?;

    let height_f: f32 = geom.height_px.as_();
    let available_h = (height_f / 2.0 - geom.inset_px).max(0.0);
    let axis = height_f / 2.0;
    let top_px: f32 = y.start.as_();
    let mut canvas = TileCanvas {
        available_h,
        axis,
        buf,
        top_px,
        width: width_usize,
    };
    let plan = TilePlan::new(request, key, x.clone())?;
    plan.paint_isolated_shapes(&mut canvas)?;
    plan.paint_connected_shapes(&mut canvas)?;
    plan.paint_peak_lines(&mut canvas)?;
    plan.paint_hit_lines(&mut canvas)?;

    let id = ImageId::new(&format!("wave-strip:{key:?}:{x:?}:{y:?}"));
    Image::pixels(id, width_px, height_px, pixels)
}

#[cfg(all(test, feature = "masonry"))]
pub(crate) fn rasterise_unsplit(request: &StripRequest<'_>) -> Option<Image> {
    let key = StripKey {
        first_bar: request.first_bar,
        scope: request.scope,
        tones_rgba: tones_rgba_bytes(request.tones),
    };
    rasterise_tile(
        request,
        key,
        0..request.geom.strip_width_px(),
        0..request.geom.height_px,
    )
}

#[cfg(test)]
mod tests {
    use kithara_test_utils::kithara;

    use super::*;
    use crate::builtin;

    fn sample_scope(geom: StripGeometry, bg: Rgba, source: WaveSource) -> StripScope {
        StripScope {
            source,
            bands: WaveBands::Three,
            bar_px: geom.bar_px,
            bg_rgba: rgba_bytes(bg),
            bucket_count: 64,
            gap_px: geom.gap_px,
            height_px: geom.height_px,
            inset_px_bits: geom.inset_px.to_bits(),
            line_px: geom.line_px,
            lookback_buckets: 41,
            revision: 1,
            rise_bits: 0.2_f32.to_bits(),
            width_key: 320,
            zoom_bits: 0.12_f32.to_bits(),
        }
    }

    fn distinct_tones() -> [WaveBandTones; 4] {
        let shape = Rgba {
            a: 1.0,
            b: 0.5,
            g: 0.5,
            r: 0.5,
        };
        let line = Rgba {
            a: 1.0,
            b: 1.0,
            g: 1.0,
            r: 1.0,
        };
        let hit = Rgba {
            a: 1.0,
            b: 0.8,
            g: 0.9,
            r: 1.0,
        };
        [WaveBandTones::new(shape, line, hit); 4]
    }

    #[kithara::test]
    fn bar_rows_preserve_fractional_alpha_layers() {
        let background = [20, 30, 40, 255];
        for bar_width in [1, 3, 6] {
            let width = bar_width + 2;
            let mut pixels = vec![background; width * 2].into_flattened();
            let x = 1..bar_width + 1;

            rasterise_band(
                &mut pixels,
                width,
                x.clone(),
                0.25..0.75,
                [200, 100, 50, 128],
            );
            rasterise_band(&mut pixels, width, x, 0.0..1.0, [100, 200, 220, 192]);

            for (index, pixel) in pixels.as_chunks::<4>().0.iter().enumerate() {
                let expected = if (1..=bar_width).contains(&index) {
                    [91, 162, 176, 255]
                } else {
                    background
                };
                assert_eq!(*pixel, expected, "bar_width={bar_width} pixel={index}");
            }
        }
    }

    #[kithara::test]
    fn upload_tiles_preserve_every_texel_of_the_unsplit_strip() {
        let skin = builtin::skin();
        let background = skin.rgba(skin.wave.background);
        let tones = skin.wave_tones.bands(WaveBands::Three);
        let buckets: Vec<_> = (0_u8..64)
            .map(|idx| {
                if idx == 45 {
                    WaveBucket {
                        left: [245, 210, 210, 195],
                        right: [245, 210, 210, 195],
                    }
                } else {
                    let level = (idx % 16).saturating_mul(6).saturating_add(40);
                    WaveBucket {
                        left: [level, level / 2, level / 2, level / 3],
                        right: [255 - level, level / 2, level / 2, level / 3],
                    }
                }
            })
            .collect();
        for (scale, height, bar_width) in [(2.0, 253.0, 3.0), (3.0, 720.0, 3.0), (3.0, 253.0, 6.0)]
        {
            let metrics = WaveSkin {
                bar_width,
                ..skin.wave
            };
            let geom = StripGeometry::new(
                Rect {
                    h: height,
                    w: 640.0,
                    x: 23.0,
                    y: 17.0,
                },
                metrics,
                scale,
            )
            .unwrap();
            let mut cache = WaveStrips::default();
            let source = cache.bind(WaveBuckets::Borrowed(&buckets));
            let request = StripRequest {
                geom,
                tones,
                buckets: &buckets,
                first_bar: 0,
                norm_width: geom.step_logical / 640.0 * 0.5,
                scope: sample_scope(geom, background, source),
            };
            let key = StripKey {
                first_bar: 0,
                scope: request.scope,
                tones_rgba: tones_rgba_bytes(tones),
            };
            let reference =
                rasterise_tile(&request, key, 0..geom.strip_width_px(), 0..geom.height_px).unwrap();
            let reference_pixels = reference.rgba().unwrap();
            let reference_width = usize::try_from(reference.width()).unwrap();
            let tiles = cache.strip_images(&request).unwrap();
            assert!(tiles.len() > 1, "fixture must require upload subdivision");
            let mut covered = 0_u64;
            for tile in tiles {
                assert!(tile.image.width() <= 2046 && tile.image.height() <= 2046);
                let pixels = tile.image.rgba().unwrap();
                assert!(pixels.len() < 2 * 1024 * 1024);
                let width = usize::try_from(tile.image.width()).unwrap();
                let columns = usize::try_from(tile.core_x_px.end - tile.core_x_px.start).unwrap();
                for y in tile.core_y_px.clone() {
                    let source = (usize::try_from(y).unwrap() * reference_width
                        + usize::try_from(tile.core_x_px.start).unwrap())
                        * 4;
                    let actual = (usize::try_from(y - tile.y_px).unwrap() * width
                        + usize::try_from(tile.core_x_px.start - tile.x_px).unwrap())
                        * 4;
                    assert_eq!(
                        &pixels[actual..actual + columns * 4],
                        &reference_pixels[source..source + columns * 4]
                    );
                    covered += u64::try_from(columns).unwrap();
                }
            }
            assert_eq!(
                covered,
                u64::from(reference.width()) * u64::from(reference.height())
            );
        }
    }

    #[kithara::test]
    fn strip_places_bar_edges_on_device_pixels_with_empty_gaps() {
        let skin = builtin::skin();
        let bounds = Rect {
            h: 40.0,
            w: 320.0,
            x: 0.0,
            y: 0.0,
        };
        let bg = Rgba {
            a: 1.0,
            b: 0.0,
            g: 0.0,
            r: 0.0,
        };
        let tones = distinct_tones();
        let shape_rgba = rgba_bytes(tones[0].shape);
        let line_rgba = rgba_bytes(tones[0].line);
        let buckets = vec![
            WaveBucket {
                left: [255, 255, 255, 255],
                right: [255, 255, 255, 255],
            };
            64
        ];

        for scale in [1.0_f32, 2.0_f32, 3.0_f32] {
            let geom = StripGeometry::new(bounds, skin.wave, scale).expect("valid strip geometry");
            assert!(
                geom.strip_width_px() <= 2046,
                "strip width {} at scale {scale} must fit iced_wgpu's 2048 atlas",
                geom.strip_width_px()
            );
            let mut cache = WaveStrips::default();
            let source = cache.bind(WaveBuckets::Borrowed(&buckets));
            let req = StripRequest {
                geom,
                tones,
                buckets: &buckets,
                first_bar: 0,
                norm_width: 0.015_625,
                scope: sample_scope(geom, bg, source),
            };
            let image = cache.strip_images(&req).expect("strip must rasterise")[0]
                .image
                .clone();
            let rgba = image.rgba().expect("strip has RGBA bytes");
            let width = usize::try_from(image.width()).unwrap();
            let mid_y = usize::try_from(image.height() / 2).unwrap();
            let pitch = usize::try_from(geom.pitch_px).unwrap();
            let bar_w = usize::try_from(geom.bar_px).unwrap();
            let line_w = usize::try_from(geom.line_px).unwrap();
            let line_off = (bar_w - line_w) / 2;

            for col in 0..pitch {
                let at = (mid_y * width + col) * 4;
                assert_eq!(
                    &rgba[at..at + 4],
                    &[0, 0, 0, 255],
                    "off-track pad col={col}"
                );
            }

            for col in 0..pitch {
                let x = pitch + col;
                let at = (mid_y * width + x) * 4;
                let expected = if (line_off..line_off + line_w).contains(&col) {
                    line_rgba
                } else {
                    shape_rgba
                };
                assert_eq!(&rgba[at..at + 4], &expected, "scale={scale} col={col}");
            }
        }
    }

    #[kithara::test]
    fn strip_cache_reuses_built_strip_and_prunes_out_of_window() {
        let skin = builtin::skin();
        let bounds = Rect {
            h: 40.0,
            w: 320.0,
            x: 0.0,
            y: 0.0,
        };
        let geom = StripGeometry::new(bounds, skin.wave, 1.0).expect("valid geometry");
        let bg = Rgba {
            a: 1.0,
            b: 0.1,
            g: 0.1,
            r: 0.1,
        };
        let tones = distinct_tones();
        let buckets = vec![
            WaveBucket {
                left: [128, 128, 128, 128],
                right: [128, 128, 128, 128],
            };
            64
        ];
        let mut cache = WaveStrips::default();
        let source = cache.bind(WaveBuckets::Borrowed(&buckets));
        let scope = sample_scope(geom, bg, source);
        let req = StripRequest {
            geom,
            scope,
            tones,
            buckets: &buckets,
            first_bar: 0,
            norm_width: 0.015_625,
        };
        let first = cache.strip_images(&req).expect("first build")[0]
            .image
            .clone();
        let second = cache.strip_images(&req).expect("cache hit")[0]
            .image
            .clone();
        assert!(Arc::ptr_eq(
            first.rgba().expect("rgba"),
            second.rgba().expect("rgba")
        ));
        assert_eq!(cache.strip_count(), 1);

        cache.prune(scope, consts::STRIP_BARS, consts::STRIP_BARS * 2);
        assert_eq!(cache.strip_count(), 0);
    }

    #[kithara::test]
    fn strip_preserves_fractional_band_height() {
        let skin = builtin::skin();
        let bounds = Rect {
            h: 40.0,
            w: 320.0,
            x: 0.0,
            y: 0.0,
        };
        let geom = StripGeometry::new(bounds, skin.wave, 1.0).expect("valid geometry");
        let bg = Rgba {
            a: 1.0,
            b: 0.0,
            g: 0.0,
            r: 0.0,
        };
        let tones = distinct_tones();
        let buckets = vec![
            WaveBucket {
                left: [131, 0, 0, 0],
                right: [131, 0, 0, 0],
            };
            64
        ];
        let mut cache = WaveStrips::default();
        let source = cache.bind(WaveBuckets::Borrowed(&buckets));
        let req = StripRequest {
            geom,
            tones,
            buckets: &buckets,
            first_bar: 0,
            norm_width: 0.015_625,
            scope: sample_scope(geom, bg, source),
        };
        let image = cache.strip_images(&req).expect("strip builds")[0]
            .image
            .clone();
        let rgba = image.rgba().expect("rgba");
        let width = usize::try_from(image.width()).unwrap();
        let x = usize::try_from(geom.pitch_px + 1).unwrap();
        let has_partial = (0..usize::try_from(image.height()).unwrap()).any(|y| {
            let r = rgba[(y * width + x) * 4];
            r > 0 && r < 255
        });
        assert!(
            has_partial,
            "fractional bar height should retain sub-pixel vertical coverage"
        );
    }
}
