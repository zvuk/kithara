use std::ops::Range;

use num_traits::cast::AsPrimitive;

use super::{
    bars,
    paint::WavePalette,
    strips::{
        StripGeometry, StripRequest, StripScope, StripTile, WaveStrips,
        consts::{STRIP_BARS, STRIP_PAD_BARS},
        rgba_bytes,
    },
    zoom_math::{bar_grid, norm_to_x, visible_mark_range, visible_marks, window_bounds},
};
use crate::{
    atoms::design::quad::rule,
    draw::{DrawListBuilder, Image, Pt, Rect, Rgba, Transform},
    render::{WaveBands, WaveBucket, Zoom},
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
    pub(crate) buckets: &'wave [WaveBucket],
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
    let window_width = bounds.w.round();
    draw_bars(canvas, bounds, data, &window, metrics, palette);
    bars::draw_coverage(
        canvas.list,
        bounds,
        data.unready,
        |norm| track_x(norm, &window, 0.0, window_width),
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

fn draw_bars(
    canvas: &mut HeroCanvas<'_>,
    bounds: Rect,
    data: HeroWave<'_>,
    window: &Range<f32>,
    metrics: WaveSkin,
    palette: HeroPalette,
) {
    if data.buckets.is_empty() {
        return;
    }
    let Some(geom) = StripGeometry::new(bounds, metrics, canvas.scale) else {
        return;
    };
    let window_width = bounds.w.round();
    let zoom = Zoom::from(data.zoom);
    let Some(grid) = bar_grid(window_width, geom.step_logical, zoom, window) else {
        return;
    };
    if grid.last <= grid.first {
        return;
    }

    let unplayed_colors = palette.base.colors(data.bands);
    let played_overlay = Rgba {
        a: metrics.played_alpha,
        ..palette.base.trough
    };
    let played_colors = unplayed_colors.map(|color| bars::composite(played_overlay, color));

    let width_key: u32 = window_width.max(0.0).as_();
    let scope = StripScope {
        bands: data.bands,
        revision: data.revision,
        bucket_count: data.buckets.len(),
        zoom_bits: f32::from(zoom).to_bits(),
        width_key,
        height_px: geom.height_px,
        bar_px: geom.bar_px,
        gap_px: geom.gap_px,
        inset_px_bits: geom.inset_px.to_bits(),
        bg_rgba: rgba_bytes(palette.background),
    };

    let first_strip = grid.first.div_euclid(STRIP_BARS) * STRIP_BARS;
    let last_strip = (grid.last - 1).div_euclid(STRIP_BARS) * STRIP_BARS;
    let scale_f64 = f64::from(geom.scale);
    let step_f64 = f64::from(geom.step_logical);
    let norm_width_f64 = f64::from(grid.norm_width);
    let win_start_bars = f64::from(window.start) / norm_width_f64;

    let head_x = track_x(
        data.position.clamp(0.0, 1.0),
        window,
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
                x: (core_left - pad_offset).as_(),
                y: bounds.y,
                w: geom.strip_width_logical(),
                h: geom.height_logical,
            };

            if clip_left_px < head_px {
                let left_end_px = clip_right_px.min(head_px);
                if left_end_px > clip_left_px {
                    let req = StripRequest {
                        buckets: data.buckets,
                        scope,
                        geom,
                        norm_width: grid.norm_width,
                        first_bar: strip_first,
                        colors: played_colors,
                    };
                    if let Some(tiles) = canvas.strips.strip_images(&req) {
                        emit_clipped_tiles(
                            canvas.list,
                            region_px(clip_left_px, left_end_px, scale_f64, bounds),
                            tiles,
                            strip_rect,
                            geom.scale,
                        );
                    }
                }
            }

            if clip_right_px > head_px {
                let right_start_px = clip_left_px.max(head_px);
                if clip_right_px > right_start_px {
                    let req = StripRequest {
                        buckets: data.buckets,
                        scope,
                        geom,
                        norm_width: grid.norm_width,
                        first_bar: strip_first,
                        colors: unplayed_colors,
                    };
                    if let Some(tiles) = canvas.strips.strip_images(&req) {
                        emit_clipped_tiles(
                            canvas.list,
                            region_px(right_start_px, clip_right_px, scale_f64, bounds),
                            tiles,
                            strip_rect,
                            geom.scale,
                        );
                    }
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
    scale: f32,
) {
    for tile in tiles {
        let x = |pixel: u32| rect.x + AsPrimitive::<f32>::as_(pixel) / scale;
        let y = |pixel: u32| rect.y + AsPrimitive::<f32>::as_(pixel) / scale;
        let left = ((x(tile.core_x_px.start) * scale).round() / scale).max(region.x);
        let right = ((x(tile.core_x_px.end) * scale).round() / scale).min(region.x + region.w);
        let top = y(tile.core_y_px.start).max(region.y);
        let bottom = y(tile.core_y_px.end).min(region.y + region.h);
        if right <= left || bottom <= top {
            continue;
        }
        emit_clipped_image(
            list,
            Rect {
                x: left,
                y: top,
                w: right - left,
                h: bottom - top,
            },
            tile.image.clone(),
            Rect {
                x: x(tile.x_px),
                y: y(tile.y_px),
                w: AsPrimitive::<f32>::as_(tile.image.width()) / scale,
                h: AsPrimitive::<f32>::as_(tile.image.height()) / scale,
            },
        );
    }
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
            palette.base.band_high,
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
    use crate::{builtin, draw::DrawCmd, render::DEFAULT_ZOOM};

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
            cue_badge: ink,
            cue_text: ink,
            base: WavePalette {
                coverage: bars::CoveragePalette {
                    edge: ink,
                    mark: ink,
                },
                trough: ink,
                grid: ink,
                label: ink,
                played: ink,
                band_low: ink,
                band_mid: ink,
                band_high: ink,
                band_low_mid: ink,
                band_high_mid: ink,
            },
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
            buckets: &buckets,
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
        for command in list.finish().commands() {
            if let DrawCmd::Clip { list, .. } = command {
                for nested in list.commands() {
                    if let DrawCmd::Image { image, rect, .. } = nested {
                        images.push((image.clone(), *rect));
                    }
                }
            }
        }
        images
    }

    /// Every bar in a strip shares the exact device-pixel pitch derived from
    /// the skin and display scale, regardless of the wave box width.
    #[kithara::test]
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
}
