use std::ops::Range;

use num_traits::cast::AsPrimitive;

use super::{
    bars,
    paint::WavePalette,
    strips::{
        StripGeometry, StripRequest, StripScope, StripTile, WaveBuckets, WaveStrips,
        consts::{STRIP_BARS, STRIP_PAD_BARS},
        rgba_bytes,
    },
    zoom_math::{
        bar_grid, lookback_buckets, norm_to_x, visible_mark_range, visible_marks, window_bounds,
    },
};
use crate::{
    atoms::design::quad::rule,
    draw::{DrawListBuilder, Image, Pt, Rect, Rgba, Transform},
    render::{WaveBandTones, WaveBands, Zoom},
    shaping::TextContext,
    skin::WaveSkin,
};

#[derive(Clone, Copy)]
pub(crate) struct HeroPalette {
    pub(crate) background: Rgba,
    pub(crate) cue_badge: Rgba,
    pub(crate) cue_text: Rgba,
    pub(crate) base: WavePalette,
}

#[derive(Clone, Copy)]
pub(crate) struct HeroWave<'wave> {
    pub(crate) buckets: WaveBuckets<'wave>,
    pub(crate) bands: WaveBands,
    pub(crate) revision: u64,
    pub(crate) unready: &'wave [[f32; 2]],
    pub(crate) beats: &'wave [f32],
    pub(crate) cues: &'wave [f32],
    pub(crate) downbeats: &'wave [f32],
    pub(crate) loop_region: Option<[f32; 2]>,
    pub(crate) position: f32,
    pub(crate) zoom: f32,
}

pub(crate) struct HeroCanvas<'canvas> {
    pub(crate) list: &'canvas mut DrawListBuilder,
    pub(crate) text: &'canvas mut TextContext,
    pub(crate) strips: &'canvas mut WaveStrips,
    pub(crate) scale: f32,
}

pub(crate) fn draw(
    canvas: &mut HeroCanvas<'_>,
    bounds: Rect,
    data: HeroWave<'_>,
    metrics: WaveSkin,
    palette: HeroPalette,
) {
    let zoom = Zoom::from(data.zoom);
    let window = window_bounds(data.position, zoom);
    let project = FrameProjection::new(&window, bounds, canvas.scale);
    draw_bars(canvas, bounds, data, &window, metrics, palette);
    bars::draw_coverage(
        canvas.list,
        bounds,
        data.unready,
        |norm| project.coverage_x(norm),
        metrics,
        palette.base.coverage,
    );
    draw_grid(canvas, bounds, data, &window, metrics, palette.base);
    if let Some(region) = data.loop_region {
        draw_loop(canvas, bounds, region, &window, metrics, palette.base);
    }
    draw_cues(canvas, bounds, data.cues, &window, metrics, palette);
    draw_playhead(
        canvas.list,
        bounds,
        data.position,
        &window,
        metrics,
        palette.base,
    );
}

fn track_x(norm: f32, window: &Range<f32>, bounds_x: f32, window_width: f32) -> f32 {
    bounds_x + norm_to_x(norm, window, window_width)
}

/// Maps this frame's zoom window onto the wave box.
///
/// `coverage_x` is the distance from the box's left edge, which is the
/// coordinate coverage spans consume. `track_x` is the absolute canvas
/// position of the same track fraction.
#[derive(Clone)]
struct FrameProjection {
    window: Range<f32>,
    origin_x: f32,
    window_width: f32,
    scale: f64,
    bounds_left_px: f64,
    bounds_right_px: f64,
}

impl FrameProjection {
    fn new(window: &Range<f32>, bounds: Rect, scale: f32) -> Self {
        let scale = f64::from(if scale.is_finite() && scale > 0.0 {
            scale
        } else {
            1.0
        });
        let origin_x = bounds.x;
        let window_width = bounds.w.round();
        let bounds_left_px = (f64::from(origin_x) * scale).floor();
        let bounds_right_px = ((f64::from(origin_x) + f64::from(bounds.w)) * scale).ceil();
        Self {
            origin_x,
            window_width,
            scale,
            bounds_left_px,
            bounds_right_px,
            window: window.clone(),
        }
    }

    fn coverage_x(&self, norm: f32) -> f32 {
        norm_to_x(norm, &self.window, self.window_width)
    }

    fn track_x(&self, norm: f32) -> f32 {
        self.origin_x + self.coverage_x(norm)
    }

    fn head_px(&self, position: f32) -> f64 {
        (f64::from(self.track_x(position.clamp(0.0, 1.0))) * self.scale).round()
    }

    fn strip_core(&self, strip_first: i64, step: f64, win_start_bars: f64) -> Range<f64> {
        let strip_f64: f64 = strip_first.as_();
        let start = (strip_f64 - win_start_bars).mul_add(step, f64::from(self.origin_x));
        let end = AsPrimitive::<f64>::as_(STRIP_BARS).mul_add(step, start);
        start..end
    }

    fn clip_px(&self, core: &Range<f64>) -> Range<f64> {
        let start = (core.start * self.scale).round().max(self.bounds_left_px);
        let end = (core.end * self.scale).round().min(self.bounds_right_px);
        start..end
    }
}

/// One nonempty half-open device-pixel span of a strip, and the palette that paints it.
#[derive(Clone)]
struct StripSpan {
    px: Range<f64>,
    tones: [WaveBandTones; 4],
}

/// Played then unplayed, which is the paint order across the rounded playhead.
fn strip_spans(
    clip: Range<f64>,
    head_px: f64,
    played: [WaveBandTones; 4],
    unplayed: [WaveBandTones; 4],
) -> [Option<StripSpan>; 2] {
    let played_end = clip.end.min(head_px);
    let unplayed_start = clip.start.max(head_px);
    let played_px = clip.start..played_end;
    let unplayed_px = unplayed_start..clip.end;
    [
        (played_end > clip.start).then_some(StripSpan {
            px: played_px,
            tones: played,
        }),
        (clip.end > unplayed_start).then_some(StripSpan {
            px: unplayed_px,
            tones: unplayed,
        }),
    ]
}

fn draw_bars(
    canvas: &mut HeroCanvas<'_>,
    bounds: Rect,
    data: HeroWave<'_>,
    window: &Range<f32>,
    metrics: WaveSkin,
    palette: HeroPalette,
) {
    let buckets = data.buckets.as_slice();
    if buckets.is_empty() {
        canvas.strips.clear();
        return;
    }
    let Some(geom) = StripGeometry::new(bounds, metrics, canvas.scale) else {
        return;
    };
    let project = FrameProjection::new(window, bounds, geom.scale);
    let zoom = Zoom::from(data.zoom);
    let Some(grid) = bar_grid(project.window_width, geom.step_logical, zoom, window) else {
        return;
    };
    if grid.last <= grid.first {
        return;
    }

    let unplayed_tones = palette.base.tones.bands(data.bands);
    let played_overlay = Rgba {
        a: metrics.played_alpha,
        ..palette.base.trough
    };
    let played_tones =
        unplayed_tones.map(|band| band.map(|color| bars::composite(played_overlay, color)));
    let lookback = lookback_buckets(metrics.attack_lookback_ms);

    let width_key: u32 = project.window_width.max(0.0).as_();
    let source = canvas.strips.bind(data.buckets);
    let scope = StripScope {
        source,
        width_key,
        bands: data.bands,
        bar_px: geom.bar_px,
        bg_rgba: rgba_bytes(palette.background),
        bucket_count: buckets.len(),
        gap_px: geom.gap_px,
        height_px: geom.height_px,
        inset_px_bits: geom.inset_px.to_bits(),
        line_px: geom.line_px,
        lookback_buckets: lookback,
        revision: data.revision,
        rise_bits: metrics.transient_rise.to_bits(),
        zoom_bits: f32::from(zoom).to_bits(),
    };

    let first_strip = grid.first.div_euclid(STRIP_BARS) * STRIP_BARS;
    let last_strip = (grid.last - 1).div_euclid(STRIP_BARS) * STRIP_BARS;
    let step = f64::from(geom.step_logical);
    let win_start_bars = f64::from(window.start) / f64::from(grid.norm_width);
    let head_px = project.head_px(data.position);
    let pad_offset = AsPrimitive::<f64>::as_(STRIP_PAD_BARS) * step;

    let mut strip_first = first_strip;
    while strip_first <= last_strip {
        let core = project.strip_core(strip_first, step, win_start_bars);
        let clip = project.clip_px(&core);
        if clip.end > clip.start {
            let strip_rect = Rect {
                h: geom.height_logical,
                w: geom.strip_width_logical(),
                x: (core.start - pad_offset).as_(),
                y: bounds.y,
            };
            for span in strip_spans(clip, head_px, played_tones, unplayed_tones)
                .into_iter()
                .flatten()
            {
                let req = StripRequest {
                    buckets,
                    geom,
                    scope,
                    first_bar: strip_first,
                    norm_width: grid.norm_width,
                    tones: span.tones,
                };
                if let Some(tiles) = canvas.strips.strip_images(&req) {
                    emit_clipped_tiles(
                        canvas.list,
                        region_px(span.px.start, span.px.end, project.scale, bounds),
                        tiles,
                        strip_rect,
                        geom,
                    );
                }
            }
        }
        strip_first += STRIP_BARS;
    }

    canvas
        .strips
        .prune(scope, first_strip - STRIP_BARS, last_strip + STRIP_BARS);
}

fn region_px(left_px: f64, right_px: f64, scale: f64, bounds: Rect) -> Rect {
    Rect {
        x: (left_px / scale).as_(),
        y: bounds.y,
        w: ((right_px - left_px) / scale).as_(),
        h: bounds.h,
    }
}

fn emit_clipped_tiles(
    list: &mut DrawListBuilder,
    region: Rect,
    tiles: &[StripTile],
    rect: Rect,
    geom: StripGeometry,
) {
    if region.w <= 0.0 || region.h <= 0.0 {
        return;
    }
    let mut clipped = list.child();
    for tile in tiles {
        emit_tile(&mut clipped, region, tile, rect, geom);
    }
    list.clip(region, clipped.finish());
}

fn emit_tile(
    clipped: &mut DrawListBuilder,
    region: Rect,
    tile: &StripTile,
    rect: Rect,
    geom: StripGeometry,
) {
    let scale = geom.scale;
    let strip_width = geom.strip_width_px();
    let strip_height = geom.height_px;
    let x = |pixel: u32| rect.x + AsPrimitive::<f32>::as_(pixel) / scale;
    let y = |pixel: u32| rect.y + AsPrimitive::<f32>::as_(pixel) / scale;
    let tile_rect = Rect {
        x: x(tile.x_px),
        y: y(tile.y_px),
        w: AsPrimitive::<f32>::as_(tile.image.width()) / scale,
        h: AsPrimitive::<f32>::as_(tile.image.height()) / scale,
    };
    let clip_left = (tile.core_x_px.start > 0).then(|| x(tile.core_x_px.start));
    let clip_top = (tile.core_y_px.start > 0).then(|| y(tile.core_y_px.start));
    let clip_right = (tile.core_x_px.end < strip_width).then(|| x(tile.core_x_px.end + 1));
    let clip_bottom = (tile.core_y_px.end < strip_height).then(|| y(tile.core_y_px.end + 1));

    let vis_left = clip_left.unwrap_or(tile_rect.x).max(region.x);
    let vis_top = clip_top.unwrap_or(tile_rect.y).max(region.y);
    let vis_right = clip_right
        .unwrap_or(tile_rect.x + tile_rect.w)
        .min(region.x + region.w);
    let vis_bottom = clip_bottom
        .unwrap_or(tile_rect.y + tile_rect.h)
        .min(region.y + region.h);
    if vis_right <= vis_left || vis_bottom <= vis_top {
        return;
    }
    if clip_left.is_none() && clip_top.is_none() && clip_right.is_none() && clip_bottom.is_none() {
        clipped.image(tile.image.clone(), tile_rect);
        return;
    }
    let pad = (2.0 / scale).max(2.0);
    let outer_left = tile_rect.x.min(region.x) - pad;
    let outer_top = tile_rect.y.min(region.y) - pad;
    let outer_right = (tile_rect.x + tile_rect.w).max(region.x + region.w) + pad;
    let outer_bottom = (tile_rect.y + tile_rect.h).max(region.y + region.h) + pad;
    let left = clip_left.unwrap_or(outer_left);
    let top = clip_top.unwrap_or(outer_top);
    let right = clip_right.unwrap_or(outer_right);
    let bottom = clip_bottom.unwrap_or(outer_bottom);
    emit_clipped_image(
        clipped,
        Rect {
            x: left,
            y: top,
            w: right - left,
            h: bottom - top,
        },
        tile.image.clone(),
        tile_rect,
    );
}

fn emit_clipped_image(list: &mut DrawListBuilder, region: Rect, image: Image, rect: Rect) {
    let mut clipped = list.child();
    clipped.image(image, rect);
    list.clip(region, clipped.finish());
}

fn draw_scrolling_mark(canvas: &mut HeroCanvas<'_>, bounds: Rect, x: f32, width: f32, color: Rgba) {
    let scale = if canvas.scale.is_finite() && canvas.scale > 0.0 {
        canvas.scale
    } else {
        1.0
    };
    let width_px: u32 = (width * scale).round().max(1.0).as_();
    let Some(image) = canvas.strips.mark_image(width_px, color) else {
        return;
    };
    let pad = 1.0 / scale;
    let total_w: f32 = AsPrimitive::<f32>::as_(image.width()) / scale;
    let rect = Rect {
        x: x - pad,
        y: bounds.y,
        w: total_w,
        h: bounds.h,
    };
    if rect.x >= bounds.x && rect.x + rect.w <= bounds.x + bounds.w {
        canvas.list.image(image, rect);
    } else {
        emit_clipped_image(canvas.list, bounds, image, rect);
    }
}

fn draw_grid(
    canvas: &mut HeroCanvas<'_>,
    bounds: Rect,
    data: HeroWave<'_>,
    window: &Range<f32>,
    metrics: WaveSkin,
    palette: WavePalette,
) {
    draw_marks(
        canvas,
        bounds,
        visible_marks(data.beats, window),
        window,
        with_alpha(palette.grid, metrics.grid_alpha),
        metrics.grid_width,
    );
    draw_marks(
        canvas,
        bounds,
        visible_marks(data.downbeats, window),
        window,
        with_alpha(palette.label, metrics.downbeat_alpha),
        metrics.grid_width,
    );
}

fn draw_marks(
    canvas: &mut HeroCanvas<'_>,
    bounds: Rect,
    marks: &[f32],
    window: &Range<f32>,
    color: Rgba,
    width: f32,
) {
    let window_width = bounds.w.round();
    for &mark in marks {
        let x = track_x(mark, window, bounds.x, window_width);
        draw_scrolling_mark(canvas, bounds, x, width, color);
    }
}

fn draw_loop(
    canvas: &mut HeroCanvas<'_>,
    bounds: Rect,
    region: [f32; 2],
    window: &Range<f32>,
    metrics: WaveSkin,
    palette: WavePalette,
) {
    let window_width = bounds.w.round();
    let start = region[0].min(region[1]).clamp(0.0, 1.0);
    let end = region[0].max(region[1]).clamp(0.0, 1.0);
    let start_x = track_x(start, window, bounds.x, window_width);
    let end_x = track_x(end, window, bounds.x, window_width);
    let visible_start = start_x.clamp(bounds.x, bounds.x + bounds.w);
    let visible_end = end_x.clamp(bounds.x, bounds.x + bounds.w);
    if visible_end > visible_start {
        canvas.list.fill_rect(
            Rect {
                h: bounds.h,
                w: visible_end - visible_start,
                x: visible_start,
                y: bounds.y,
            },
            with_alpha(palette.played, metrics.loop_fill_alpha),
        );
    }
    for x in [start_x, end_x] {
        if (bounds.x..=bounds.x + bounds.w).contains(&x) {
            draw_scrolling_mark(canvas, bounds, x, metrics.loop_bound_width, palette.played);
        }
    }
}

fn draw_cues(
    canvas: &mut HeroCanvas<'_>,
    bounds: Rect,
    cues: &[f32],
    window: &Range<f32>,
    metrics: WaveSkin,
    palette: HeroPalette,
) {
    let window_width = bounds.w.round();
    let range = visible_mark_range(cues, window);
    for index in range.clone() {
        let x = track_x(cues[index], window, bounds.x, window_width);
        draw_scrolling_mark(
            canvas,
            bounds,
            x,
            metrics.cue_line_width,
            palette.base.tones.high.line,
        );
    }
    for index in range {
        let x = track_x(cues[index], window, bounds.x, window_width);
        let badge = Rect {
            h: metrics.cue_badge_size,
            w: metrics.cue_badge_size,
            x: x - metrics.cue_badge_size / 2.0,
            y: bounds.y,
        };
        canvas.list.fill_rect(badge, palette.cue_badge);
        draw_cue_text(
            canvas.list,
            canvas.text,
            badge,
            index + 1,
            metrics,
            palette.cue_text,
        );
    }
}

fn draw_cue_text(
    list: &mut DrawListBuilder,
    text: &mut TextContext,
    bounds: Rect,
    index: usize,
    metrics: WaveSkin,
    color: Rgba,
) {
    let content = index.to_string();
    let run = text.shape(&content, metrics.cue_badge_text, Some(bounds.w));
    list.text(
        &run,
        &content,
        Transform::translate(Pt {
            x: bounds.x + (bounds.w - run.width()) / 2.0,
            y: bounds.y + (bounds.h - run.height()) / 2.0,
        }),
        color,
    );
}

fn draw_playhead(
    list: &mut DrawListBuilder,
    bounds: Rect,
    position: f32,
    window: &Range<f32>,
    metrics: WaveSkin,
    palette: WavePalette,
) {
    let x = track_x(position.clamp(0.0, 1.0), window, bounds.x, bounds.w.round());
    rule(list, bounds, x, metrics.playhead_width, palette.played);
    let marker_x = x - metrics.playhead_marker_width / 2.0;
    for y in [
        bounds.y,
        bounds.y + (bounds.h - metrics.playhead_marker_height).max(0.0),
    ] {
        list.fill_rect(
            Rect {
                y,
                h: metrics.playhead_marker_height,
                w: metrics.playhead_marker_width,
                x: marker_x,
            },
            palette.played,
        );
    }
}

const fn with_alpha(color: Rgba, alpha: f32) -> Rgba {
    Rgba { a: alpha, ..color }
}

#[cfg(test)]
mod tests {
    use kithara_test_fixtures::portable;
    use kithara_test_utils::kithara;

    use super::*;
    use crate::{
        builtin,
        draw::DrawCmd,
        render::{DEFAULT_ZOOM, WaveBucket},
    };

    fn palette() -> HeroPalette {
        let ink = Rgba {
            a: 1.0,
            b: 1.0,
            g: 1.0,
            r: 1.0,
        };
        HeroPalette {
            background: Rgba {
                a: 1.0,
                b: 0.0,
                g: 0.0,
                r: 0.0,
            },
            base: WavePalette {
                coverage: bars::CoveragePalette {
                    edge: ink,
                    mark: ink,
                },
                grid: ink,
                label: ink,
                played: ink,
                tones: builtin::skin().wave_tones,
                trough: ink,
            },
            cue_badge: ink,
            cue_text: ink,
        }
    }

    fn strip_images(bounds: Rect, zoom: f32, scale: f32) -> Vec<(Image, Rect)> {
        let buckets = portable::hero_wave_levels()
            .iter()
            .copied()
            .map(|level| WaveBucket {
                left: [(level * 255.0).round().as_(); 4],
                right: [(level * 255.0).round().as_(); 4],
            })
            .collect::<Vec<_>>();
        let data = HeroWave {
            bands: WaveBands::Three,
            zoom,
            buckets: WaveBuckets::Borrowed(&buckets),
            revision: 1,
            beats: &[],
            cues: &[],
            downbeats: &[],
            unready: &[],
            loop_region: None,
            position: 0.5,
        };
        let window = window_bounds(data.position, zoom);
        let mut list = DrawListBuilder::default();
        let mut text = TextContext::from(builtin::skin().text_resources.as_ref());
        let mut strips = WaveStrips::default();
        let mut canvas = HeroCanvas {
            list: &mut list,
            text: &mut text,
            strips: &mut strips,
            scale,
        };
        draw_bars(
            &mut canvas,
            bounds,
            data,
            &window,
            builtin::skin().wave,
            palette(),
        );
        let mut images = Vec::new();
        collect_images(&list.finish(), &mut images);
        images
    }

    fn collect_images(list: &crate::draw::DrawList, images: &mut Vec<(Image, Rect)>) {
        for command in list.commands() {
            match command {
                DrawCmd::Clip { list, .. } => collect_images(list, images),
                DrawCmd::Image { image, rect, .. } => images.push((image.clone(), *rect)),
                _ => {}
            }
        }
    }

    /// Every bar in a strip shares the exact device-pixel pitch derived from
    /// the skin and display scale, regardless of the wave box width.
    #[kithara::test(timeout(Long))]
    fn retina_hero_images_fit_synchronous_upload_and_atlas_limits() {
        for scale in [2.0, 3.0] {
            for height in [253.0, 320.0, 720.0, 1100.0] {
                let images = strip_images(
                    Rect {
                        x: 23.0,
                        y: 17.0,
                        w: 640.0,
                        h: height,
                    },
                    DEFAULT_ZOOM,
                    scale,
                );
                assert!(!images.is_empty());
                for (image, _) in images {
                    assert!(
                        image.width() < 2048 && image.height() < 2048,
                        "{scale}x h={height}: {}x{} exceeds atlas",
                        image.width(),
                        image.height()
                    );
                    assert!(
                        image.rgba().expect("raster strip").len() < 2 * 1024 * 1024,
                        "{scale}x h={height}: {}x{} requires asynchronous upload",
                        image.width(),
                        image.height()
                    );
                }
            }
        }
    }

    #[kithara::test]
    fn the_hero_comb_keeps_one_pitch_across_the_box() {
        let metrics = builtin::skin().wave;
        for width in [400.0, 517.0, 663.0] {
            let bounds = Rect {
                h: 96.0,
                w: width,
                x: 0.0,
                y: 0.0,
            };
            let images = strip_images(bounds, DEFAULT_ZOOM, 1.0);
            assert!(!images.is_empty(), "a box {width} wide must emit strips");
            let expected_w = StripGeometry::new(bounds, metrics, 1.0)
                .expect("valid geometry")
                .strip_width_logical();
            for (image, rect) in images {
                assert_eq!(rect.w, expected_w, "strip logical width matches 1:1 texels");
                assert_eq!(
                    image.width(),
                    StripGeometry::new(bounds, metrics, 1.0)
                        .unwrap()
                        .strip_width_px()
                );
            }
        }
    }

    #[cfg(feature = "masonry")]
    fn reference_bars(
        list: &mut DrawListBuilder,
        bounds: Rect,
        data: HeroWave<'_>,
        metrics: WaveSkin,
        palette: HeroPalette,
        scale: f32,
    ) {
        use crate::atoms::wave::strips::rasterise_unsplit;

        let geom = StripGeometry::new(bounds, metrics, scale).expect("valid geometry");
        let window_width = bounds.w.round();
        let zoom = Zoom::from(data.zoom);
        let window = window_bounds(data.position, zoom);
        let grid = bar_grid(window_width, geom.step_logical, zoom, &window).expect("valid grid");
        let unplayed_tones = palette.base.tones.bands(data.bands);
        let played_overlay = Rgba {
            a: metrics.played_alpha,
            ..palette.base.trough
        };
        let played_tones =
            unplayed_tones.map(|band| band.map(|color| bars::composite(played_overlay, color)));
        let lookback = lookback_buckets(metrics.attack_lookback_ms);
        let buckets = data.buckets.as_slice();
        let width_key: u32 = window_width.max(0.0).as_();
        let mut strips = WaveStrips::default();
        let source = strips.bind(data.buckets);
        let scope = StripScope {
            source,
            width_key,
            bands: data.bands,
            bar_px: geom.bar_px,
            bg_rgba: rgba_bytes(palette.background),
            bucket_count: buckets.len(),
            gap_px: geom.gap_px,
            height_px: geom.height_px,
            inset_px_bits: geom.inset_px.to_bits(),
            line_px: geom.line_px,
            lookback_buckets: lookback,
            revision: data.revision,
            rise_bits: metrics.transient_rise.to_bits(),
            zoom_bits: f32::from(zoom).to_bits(),
        };
        let first_strip = grid.first.div_euclid(STRIP_BARS) * STRIP_BARS;
        let last_strip = (grid.last - 1).div_euclid(STRIP_BARS) * STRIP_BARS;
        let scale_f64 = f64::from(geom.scale);
        let step_f64 = f64::from(geom.step_logical);
        let norm_width_f64 = f64::from(grid.norm_width);
        let win_start_bars = f64::from(window.start) / norm_width_f64;
        let head_x = track_x(
            data.position.clamp(0.0, 1.0),
            &window,
            bounds.x,
            window_width,
        );
        let head_px = (f64::from(head_x) * scale_f64).round();
        let bounds_left_px = (f64::from(bounds.x) * scale_f64).floor();
        let bounds_right_px = ((f64::from(bounds.x) + f64::from(bounds.w)) * scale_f64).ceil();

        let mut strip_first = first_strip;
        while strip_first <= last_strip {
            let strip_f64: f64 = strip_first.as_();
            let core_left = (strip_f64 - win_start_bars).mul_add(step_f64, f64::from(bounds.x));
            let core_right = AsPrimitive::<f64>::as_(STRIP_BARS).mul_add(step_f64, core_left);
            let clip_left_px = (core_left * scale_f64).round().max(bounds_left_px);
            let clip_right_px = (core_right * scale_f64).round().min(bounds_right_px);
            if clip_right_px > clip_left_px {
                let pad_offset = AsPrimitive::<f64>::as_(STRIP_PAD_BARS) * step_f64;
                let strip_rect = Rect {
                    h: geom.height_logical,
                    w: geom.strip_width_logical(),
                    x: (core_left - pad_offset).as_(),
                    y: bounds.y,
                };
                if clip_left_px < head_px {
                    let left_end_px = clip_right_px.min(head_px);
                    if left_end_px > clip_left_px {
                        let req = StripRequest {
                            buckets,
                            geom,
                            scope,
                            first_bar: strip_first,
                            norm_width: grid.norm_width,
                            tones: played_tones,
                        };
                        let image = rasterise_unsplit(&req).unwrap();
                        emit_clipped_image(
                            list,
                            region_px(clip_left_px, left_end_px, scale_f64, bounds),
                            image,
                            strip_rect,
                        );
                    }
                }
                if clip_right_px > head_px {
                    let right_start_px = clip_left_px.max(head_px);
                    if clip_right_px > right_start_px {
                        let req = StripRequest {
                            buckets,
                            geom,
                            scope,
                            first_bar: strip_first,
                            norm_width: grid.norm_width,
                            tones: unplayed_tones,
                        };
                        let image = rasterise_unsplit(&req).unwrap();
                        emit_clipped_image(
                            list,
                            region_px(right_start_px, clip_right_px, scale_f64, bounds),
                            image,
                            strip_rect,
                        );
                    }
                }
            }
            strip_first += STRIP_BARS;
        }
    }

    #[cfg(feature = "masonry")]
    #[kithara::test(timeout(Long))]
    fn tiled_hero_matches_unsplit_strip_under_fractional_translation() {
        use vello::{Scene, kurbo::Affine, peniko::color::palette::css::BLACK};

        use crate::{
            backends::{VelloBackend, conformance::Rasteriser},
            draw::replay,
        };

        let skin = builtin::skin();
        let buckets = vec![
            WaveBucket {
                left: [255, 166, 166, 89],
                right: [255, 166, 166, 89],
            };
            4_000
        ];
        let bounds = Rect {
            x: 23.0,
            y: 17.0,
            w: 640.0,
            h: 320.0,
        };
        let surf_w = 700_u32;
        let surf_h = 360_u32;
        let palette = palette();
        let mut rasteriser = Rasteriser::new().expect("Vello rasteriser");

        let cases = [
            (2.0_f32, 3.0_f32, 0.0_f32, 0.25_f32),
            (2.0_f32, 3.0_f32, 0.25_f32, 0.25_f32),
            (2.0_f32, 3.0_f32, 0.0_f32, -0.25_f32),
            (3.0_f32, 6.0_f32, 0.17_f32, 0.17_f32),
        ];

        for (scale, bar_width, dx, dy) in cases {
            let metrics = WaveSkin {
                bar_width,
                ..skin.wave
            };
            let data = HeroWave {
                bands: WaveBands::Three,
                zoom: 0.12,
                buckets: WaveBuckets::Borrowed(&buckets),
                revision: 1,
                beats: &[],
                cues: &[],
                downbeats: &[],
                unready: &[],
                loop_region: None,
                position: 0.48,
            };
            let window = window_bounds(data.position, data.zoom);
            let mut text = TextContext::from(skin.text_resources.as_ref());
            let mut strips = WaveStrips::default();

            let mut tiled_builder = DrawListBuilder::default();
            tiled_builder.fill_rect(
                Rect {
                    x: 0.0,
                    y: 0.0,
                    w: surf_w.as_(),
                    h: surf_h.as_(),
                },
                palette.background,
            );
            tiled_builder.transformed(Transform::translate(Pt { x: dx, y: dy }), |list| {
                let mut canvas = HeroCanvas {
                    list,
                    text: &mut text,
                    strips: &mut strips,
                    scale,
                };
                draw_bars(&mut canvas, bounds, data, &window, metrics, palette);
            });
            let tiled_list = tiled_builder.finish();

            let mut ref_builder = DrawListBuilder::default();
            ref_builder.fill_rect(
                Rect {
                    x: 0.0,
                    y: 0.0,
                    w: surf_w.as_(),
                    h: surf_h.as_(),
                },
                palette.background,
            );
            ref_builder.transformed(Transform::translate(Pt { x: dx, y: dy }), |list| {
                reference_bars(list, bounds, data, metrics, palette, scale);
            });
            let ref_list = ref_builder.finish();

            let render = |list: &crate::draw::DrawList, raster: &mut Rasteriser| {
                let mut inner = Scene::new();
                replay(list, &mut VelloBackend::new(&mut inner));
                let mut scene = Scene::new();
                scene.append(&inner, Some(Affine::scale(f64::from(scale))));
                let phys_w: u32 = (f32::from(u16::try_from(surf_w).unwrap()) * scale)
                    .round()
                    .as_();
                let phys_h: u32 = (f32::from(u16::try_from(surf_h).unwrap()) * scale)
                    .round()
                    .as_();
                (
                    phys_w,
                    phys_h,
                    raster
                        .rasterise_at(&scene, (phys_w, phys_h), BLACK)
                        .expect("Vello render"),
                )
            };

            let (phys_w, phys_h, tiled_px) = render(&tiled_list, &mut rasteriser);
            let (_, _, ref_px) = render(&ref_list, &mut rasteriser);
            let mut max_diff = 0_u8;
            let mut worst = (0_u32, 0_u32, [0_u8; 4], [0_u8; 4]);
            for y in 0..phys_h {
                for x in 0..phys_w {
                    let at = usize::try_from((y * phys_w + x) * 4).unwrap();
                    let a = [
                        tiled_px[at],
                        tiled_px[at + 1],
                        tiled_px[at + 2],
                        tiled_px[at + 3],
                    ];
                    let b = [ref_px[at], ref_px[at + 1], ref_px[at + 2], ref_px[at + 3]];
                    let diff = a
                        .into_iter()
                        .zip(b)
                        .map(|(l, r)| l.abs_diff(r))
                        .max()
                        .unwrap_or(0);
                    if diff > max_diff {
                        max_diff = diff;
                        worst = (x, y, a, b);
                    }
                }
            }
            assert!(
                max_diff <= 1,
                "scale={scale} bar_width={bar_width} translate=({dx}, {dy}): max_diff={max_diff} at ({}, {}), tiled={:?} ref={:?}",
                worst.0,
                worst.1,
                worst.2,
                worst.3,
            );
        }
    }
}
