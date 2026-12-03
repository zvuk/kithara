use num_traits::cast::AsPrimitive;

use super::{
    bars,
    bars::Played,
    hero::{self, HeroCanvas, HeroPalette, HeroWave},
    overlay::{self, Overlay},
    snapshot::WaveformData,
    strips::{WaveBuckets, WaveStrips},
    zoom_math::max_bucket,
};
use crate::{
    atoms::design::quad::rule,
    draw::{DrawListBuilder, Rect, Rgba},
    module::WaveStyle,
    render::{WaveBands, WaveBucket, WaveformView},
    shaping::TextContext,
    skin::{FrameSkin, WaveSkin},
};

#[derive(Clone, Copy, PartialEq)]
pub(crate) struct WavePalette {
    pub(crate) coverage: bars::CoveragePalette,
    pub(crate) band_high: Rgba,
    pub(crate) band_low: Rgba,
    pub(crate) band_mid: Rgba,
    pub(crate) band_low_mid: Rgba,
    pub(crate) band_high_mid: Rgba,
    pub(crate) grid: Rgba,
    pub(crate) label: Rgba,
    pub(crate) played: Rgba,
    pub(crate) trough: Rgba,
}

impl WavePalette {
    pub(crate) const fn colors(&self, bands: WaveBands) -> [Rgba; 4] {
        match bands {
            WaveBands::Three => [self.band_low, self.band_mid, self.band_high, self.band_high],
            WaveBands::Four => [
                self.band_low,
                self.band_low_mid,
                self.band_high_mid,
                self.band_high,
            ],
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) struct WaveView<'a> {
    pub(crate) buckets: WaveBuckets<'a>,
    pub(crate) bands: WaveBands,
    pub(crate) unready: &'a [[f32; 2]],
    pub(crate) beats: &'a [f32],
    pub(crate) cues: &'a [f32],
    pub(crate) downbeats: &'a [f32],
    pub(crate) r#loop: Option<[f32; 2]>,
    pub(crate) revision: u64,
}

impl<'a> From<&'a WaveformData> for WaveView<'a> {
    fn from(data: &'a WaveformData) -> Self {
        Self {
            buckets: WaveBuckets::Shared(&data.buckets),
            bands: data.bands,
            unready: &data.unready,
            beats: &data.beats,
            cues: &data.cues,
            downbeats: &data.downbeats,
            r#loop: data.loop_region,
            revision: data.revision,
        }
    }
}

impl<'a> From<WaveformView<'a>> for WaveView<'a> {
    fn from(view: WaveformView<'a>) -> Self {
        Self {
            buckets: WaveBuckets::Borrowed(view.buckets),
            bands: view.bands,
            unready: view.unready,
            beats: view.beats,
            cues: view.cues,
            downbeats: view.downbeats,
            r#loop: view.r#loop,
            revision: view.revision,
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) struct WavePaint<'a> {
    pub(crate) overlay: Option<Overlay<'a>>,
    pub(crate) waveform: Option<WaveView<'a>>,
    pub(crate) background: Rgba,
    pub(crate) border: Rgba,
    pub(crate) cache_strip: Rgba,
    pub(crate) cue_badge: Rgba,
    pub(crate) cue_text: Rgba,
    pub(crate) palette: WavePalette,
    pub(crate) metrics: WaveSkin,
    pub(crate) style: WaveStyle,
    /// How far the host says the track is held, as a share of its length.
    pub(crate) cached: f32,
    pub(crate) progress: f32,
    pub(crate) zoom: f32,
}

impl WavePaint<'_> {
    pub(crate) const fn hero(&self) -> bool {
        matches!(self.style, WaveStyle::Hero)
    }

    pub(crate) fn paint_with_strips(
        &self,
        list: &mut DrawListBuilder,
        text: &mut TextContext,
        bounds: Rect,
        show_overlay: bool,
        scale: f32,
        strips: &mut WaveStrips,
    ) {
        self.paint_wave_with_strips(list, text, bounds, scale, strips);
        self.paint_foreground(list, text, bounds, show_overlay);
    }

    #[cfg(test)]
    pub(crate) fn paint(
        &self,
        list: &mut DrawListBuilder,
        text: &mut TextContext,
        bounds: Rect,
        show_overlay: bool,
    ) {
        let mut strips = WaveStrips::default();
        self.paint_with_strips(list, text, bounds, show_overlay, 1.0, &mut strips);
    }

    /// The bottom strip the micro wave draws: played to the playhead, held
    /// ahead of it, and the plain background wherever the host answers
    /// nothing.
    fn paint_cache_strip(&self, list: &mut DrawListBuilder, bounds: Rect, head_x: f32) {
        let h = self.metrics.cache_strip_height;
        let y = bounds.y + (bounds.h - h).max(0.0);
        let cached_x = bounds.x + self.cached.clamp(0.0, 1.0) * bounds.w;
        let mut fill = |x: f32, w: f32, color| {
            if w > 0.0 {
                list.fill_rect(Rect { h, w, x, y }, color);
            }
        };
        fill(bounds.x, bounds.w, self.background);
        fill(bounds.x, head_x - bounds.x, self.palette.played);
        fill(head_x, cached_x - head_x, self.cache_strip);
    }

    pub(crate) fn paint_foreground(
        &self,
        list: &mut DrawListBuilder,
        text: &mut TextContext,
        bounds: Rect,
        show_overlay: bool,
    ) {
        if !self.hero() {
            let head_x = bounds.x + self.progress.clamp(0.0, 1.0) * bounds.w;
            rule(
                list,
                bounds,
                head_x,
                self.metrics.playhead_width,
                self.palette.played,
            );
            list.fill_rect(
                Rect {
                    x: head_x - self.metrics.playhead_marker_width / 2.0,
                    y: bounds.y,
                    w: self.metrics.playhead_marker_width,
                    h: self.metrics.playhead_marker_height,
                },
                self.palette.played,
            );
            if self.style == WaveStyle::Micro {
                self.paint_cache_strip(list, bounds, head_x);
            }
        }
        if show_overlay && let Some(data) = self.overlay {
            overlay::paint(list, text, bounds, data, self.metrics.overlay);
        }
    }

    pub(crate) fn paint_wave_with_strips(
        &self,
        list: &mut DrawListBuilder,
        text: &mut TextContext,
        bounds: Rect,
        scale: f32,
        strips: &mut WaveStrips,
    ) {
        list.fill_rect(bounds, self.background);
        if let Some(waveform) = self.waveform {
            if self.hero() {
                let mut canvas = HeroCanvas {
                    list,
                    text,
                    strips,
                    scale,
                };
                hero::draw(
                    &mut canvas,
                    bounds,
                    HeroWave {
                        beats: waveform.beats,
                        buckets: waveform.buckets,
                        bands: waveform.bands,
                        revision: waveform.revision,
                        cues: waveform.cues,
                        downbeats: waveform.downbeats,
                        unready: waveform.unready,
                        loop_region: waveform.r#loop,
                        position: self.progress,
                        zoom: self.zoom,
                    },
                    self.metrics,
                    HeroPalette {
                        background: self.background,
                        base: self.palette,
                        cue_badge: self.cue_badge,
                        cue_text: self.cue_text,
                    },
                );
            } else {
                let played = (self.style == WaveStyle::Default).then(|| {
                    Played::new(
                        bounds.x + self.progress.clamp(0.0, 1.0) * bounds.w,
                        self.metrics.overview_played_alpha,
                        self.palette.trough,
                    )
                });
                draw_bars(
                    list,
                    bounds,
                    waveform.buckets.as_slice(),
                    waveform.bands,
                    self.metrics,
                    self.palette,
                    played,
                );
                bars::draw_coverage(
                    list,
                    bounds,
                    waveform.unready,
                    |norm| norm * bounds.w,
                    self.metrics,
                    self.palette.coverage,
                );
            }
        } else if self.hero() {
            strips.clear();
        }
        draw_border(list, bounds, self.metrics.frame, self.border);
    }
}

fn draw_bars(
    list: &mut DrawListBuilder,
    bounds: Rect,
    buckets: &[WaveBucket],
    bands: WaveBands,
    metrics: WaveSkin,
    palette: WavePalette,
    played: Option<Played>,
) {
    let step = bars::step(metrics);
    let columns = bars::columns(bounds, metrics).min(buckets.len());
    if columns == 0 {
        return;
    }

    let colors = palette.colors(bands);
    for column in 0..columns {
        let start = column * buckets.len() / columns;
        let end = ((column + 1) * buckets.len() / columns)
            .max(start + 1)
            .min(buckets.len());
        let Some(peak) = max_bucket(buckets, start..end) else {
            continue;
        };
        let column_x: f32 = column.as_();
        let center_x = bounds.x + metrics.content_inset + column_x * step + metrics.bar_width / 2.0;
        bars::draw_column(
            list,
            bounds,
            center_x,
            peak,
            metrics,
            bands,
            played.map_or(colors, |played| played.colors(center_x, colors)),
        );
    }
}

fn draw_border(list: &mut DrawListBuilder, bounds: Rect, skin: FrameSkin, color: Rgba) {
    if skin.border_width <= 0.0 {
        return;
    }
    let inset = skin.border_width / 2.0;
    list.stroke_rounded_rect(
        Rect {
            h: (bounds.h - skin.border_width).max(0.0),
            w: (bounds.w - skin.border_width).max(0.0),
            x: bounds.x + inset,
            y: bounds.y + inset,
        },
        skin.radius,
        color,
        skin.border_width,
    );
}

#[cfg(test)]
mod tests {
    use kithara_test_utils::kithara;

    use super::*;
    use crate::{
        atoms::wave::overlay::OverlayPalette,
        builtin,
        draw::{DrawCmd, DrawList, Geom, Paint, Pt},
        render::WaveBucket,
    };

    #[kithara::test]
    fn hero_wave_records_waveform_semantics_and_overlay() {
        let buckets = [WaveBucket {
            left: [204, 153, 153, 102],
            right: [204, 153, 153, 102],
        }];
        let beats = [0.25];
        let downbeats = [0.5];
        let cues = [0.75];
        let palette = WavePalette {
            coverage: coverage_palette(),
            trough: color(0.1),
            grid: color(0.2),
            label: color(0.3),
            played: color(0.4),
            band_low: color(0.6),
            band_mid: color(0.7),
            band_high: color(0.8),
            band_low_mid: color(0.65),
            band_high_mid: color(0.75),
        };
        let cue_badge = color(0.9);
        let overlay_palette = overlay_palette();
        let mut metrics = builtin::skin().wave;
        metrics.frame.border_width = 1.0;
        let paint = WavePaint {
            cue_badge,
            metrics,
            palette,
            background: color(0.01),
            border: color(0.02),
            cache_strip: color(0.04),
            cached: 0.5,
            cue_text: color(0.03),
            overlay: Some(Overlay {
                art: None,
                title: "Track",
                artist: "Artist",
                bpm: "120.00",
                key: "Am",
                remain: "-03:20",
                badge: "A",
                palette: overlay_palette,
            }),
            progress: 0.5,
            style: WaveStyle::Hero,
            waveform: Some(
                WaveformView {
                    bands: WaveBands::Three,
                    buckets: &buckets,
                    revision: 0,
                    beats: &beats,
                    downbeats: &downbeats,
                    unready: &[],
                    bpm: Some(120.0),
                    r#loop: Some([0.3, 0.7]),
                    cues: &cues,
                }
                .into(),
            ),
            zoom: 1.0,
        };
        let bounds = Rect {
            h: 200.0,
            w: 800.0,
            x: 11.0,
            y: 17.0,
        };
        let mut text = TextContext::from(builtin::skin().text_resources.as_ref());
        let mut list = DrawListBuilder::default();
        let mut strips = WaveStrips::default();

        paint.paint_wave_with_strips(&mut list, &mut text, bounds, 1.0, &mut strips);
        paint.paint_foreground(&mut list, &mut text, bounds, true);

        let list = list.finish();
        let commands = list.commands();
        assert_eq!(fill_rect(commands, paint.background), Some(bounds));
        assert_eq!(
            fill_rect(commands, cue_badge).map(|rect| rect.y),
            Some(bounds.y)
        );
        assert!(has_fill(commands, palette.played));
        assert!(has_fill(commands, overlay_palette.background));
        assert!(has_stroke(commands, paint.border));
        assert!(has_fill(commands, cue_badge));
        for expected in [palette.band_low, palette.band_mid, palette.band_high] {
            assert!(has_image_color(commands, expected));
        }
        assert!(has_fill(
            commands,
            Rgba {
                a: paint.metrics.loop_fill_alpha,
                ..palette.played
            }
        ));
        assert!(!has_fill(
            commands,
            Rgba {
                a: paint.metrics.played_alpha,
                ..palette.trough
            }
        ));
        assert!(has_image_color(
            commands,
            Rgba {
                a: paint.metrics.grid_alpha,
                ..palette.grid
            }
        ));
        assert!(has_image_color(
            commands,
            Rgba {
                a: paint.metrics.downbeat_alpha,
                ..palette.label
            }
        ));
        assert!(has_rule(commands, palette.played));
        assert!(has_image_color(commands, palette.band_high));
        assert!(
            commands
                .iter()
                .any(|command| matches!(command, DrawCmd::Text { content, .. } if content == "1"))
        );
        assert!(commands.iter().any(|command| {
            matches!(command, DrawCmd::Clip { list, .. } if list.commands().iter().any(
                |nested| matches!(nested, DrawCmd::Text { content, .. } if content == "Track")
            ))
        }));
        let overlay = paint.metrics.overlay;
        let header = overlay::strip(bounds, overlay);
        assert_eq!(
            fill_rect(commands, overlay_palette.background),
            Some(header)
        );
        let title = text_bounds(commands, "Track").expect("the overlay paints the title");
        let artist = text_bounds(commands, "Artist").expect("the overlay paints the artist");
        let summary_x = bounds.x + overlay.padding_x + overlay.art_size + overlay.gap;
        assert_eq!(title.x, summary_x);
        assert_eq!(artist.x, summary_x);
        assert_eq!(artist.y, title.y + title.h + overlay.summary_gap);
        assert!(title.y >= header.y + overlay.padding_y);
        assert!(artist.y + artist.h <= header.y + header.h - overlay.padding_y);
        let above = title.y - header.y;
        let below = header.y + header.h - (artist.y + artist.h);
        assert!((above - below).abs() <= f32::EPSILON * header.h * 4.0);
    }

    #[kithara::test]
    fn overview_styles_paint_bars_and_playhead_through_the_draw_seam() {
        let buckets = [WaveBucket {
            left: [204, 153, 153, 102],
            right: [204, 153, 153, 102],
        }];
        let palette = WavePalette {
            coverage: coverage_palette(),
            trough: color(0.1),
            grid: color(0.2),
            label: color(0.3),
            played: color(0.4),
            band_low: color(0.6),
            band_mid: color(0.7),
            band_high: color(0.8),
            band_low_mid: color(0.65),
            band_high_mid: color(0.75),
        };
        let metrics = builtin::skin().wave;
        let bounds = Rect {
            h: 60.0,
            w: 320.0,
            x: 13.0,
            y: 19.0,
        };

        for style in [WaveStyle::Default, WaveStyle::Micro] {
            let paint = WavePaint {
                metrics,
                palette,
                style,
                background: color(0.01),
                border: color(0.02),
                cache_strip: color(0.05),
                cached: 0.8,
                cue_badge: color(0.03),
                cue_text: color(0.04),
                overlay: None,
                progress: 0.5,
                waveform: Some(
                    WaveformView {
                        bands: WaveBands::Three,
                        buckets: &buckets,
                        revision: 0,
                        beats: &[],
                        downbeats: &[],
                        unready: &[],
                        bpm: None,
                        r#loop: None,
                        cues: &[],
                    }
                    .into(),
                ),
                zoom: 1.0,
            };
            let mut text = TextContext::from(builtin::skin().text_resources.as_ref());
            let mut list = DrawListBuilder::default();

            paint.paint(&mut list, &mut text, bounds, false);

            let list = list.finish();
            let commands = list.commands();
            let colors = [palette.band_low, palette.band_mid, palette.band_high];
            let expected = if style == WaveStyle::Default {
                let center_x = bounds.x + metrics.content_inset + metrics.bar_width / 2.0;
                Played::new(
                    bounds.x + paint.progress * bounds.w,
                    metrics.overview_played_alpha,
                    palette.trough,
                )
                .colors(center_x, colors)
            } else {
                colors
            };
            for color in expected {
                assert!(has_fill(commands, color));
            }
            assert!(has_rule(commands, palette.played));
            assert!(!has_fill(
                commands,
                Rgba {
                    a: metrics.overview_played_alpha,
                    ..palette.trough
                }
            ));
        }
    }

    /// The wave the held-strip tests paint, named once so the box and the
    /// colour the assertions read cannot drift apart.
    mod consts {
        use super::{Rect, Rgba, color};

        pub(super) const BOUNDS: Rect = Rect {
            h: 60.0,
            w: 320.0,
            x: 13.0,
            y: 19.0,
        };

        /// The held strip's own colour, distinct from every other colour the
        /// fixture paints, so `fill_rect` finds the strip and nothing else.
        pub(super) const COLOR: Rgba = color(0.05);
    }

    fn strip_face(style: WaveStyle, cached: f32) -> DrawList {
        let paint = WavePaint {
            cached,
            style,
            background: color(0.01),
            border: color(0.02),
            cache_strip: consts::COLOR,
            cue_badge: color(0.03),
            cue_text: color(0.04),
            metrics: builtin::skin().wave,
            overlay: None,
            palette: WavePalette {
                coverage: coverage_palette(),
                trough: color(0.1),
                grid: color(0.2),
                label: color(0.3),
                played: color(0.4),
                band_low: color(0.6),
                band_mid: color(0.7),
                band_high: color(0.8),
                band_low_mid: color(0.65),
                band_high_mid: color(0.75),
            },
            progress: 0.5,
            waveform: None,
            zoom: 1.0,
        };
        let mut text = TextContext::from(builtin::skin().text_resources.as_ref());
        let mut list = DrawListBuilder::default();

        paint.paint(&mut list, &mut text, consts::BOUNDS, false);

        list.finish()
    }

    #[kithara::test]
    fn the_micro_strip_runs_from_the_playhead_to_what_the_host_holds() {
        let list = strip_face(WaveStyle::Micro, 0.8);
        let strip = fill_rect(list.commands(), consts::COLOR).expect("held strip");

        assert_eq!(strip.x, consts::BOUNDS.x + 0.5 * consts::BOUNDS.w);
        assert_eq!(strip.w, 0.3 * consts::BOUNDS.w);
    }

    #[kithara::test]
    fn the_micro_strip_sits_along_the_bottom_of_the_wave() {
        let height = builtin::skin().wave.cache_strip_height;
        let list = strip_face(WaveStyle::Micro, 0.8);
        let strip = fill_rect(list.commands(), consts::COLOR).expect("held strip");

        assert_eq!(strip.h, height);
    }

    #[kithara::test]
    fn the_micro_strip_ends_where_the_wave_ends() {
        let list = strip_face(WaveStyle::Micro, 0.8);
        let strip = fill_rect(list.commands(), consts::COLOR).expect("held strip");

        assert_eq!(strip.y + strip.h, consts::BOUNDS.y + consts::BOUNDS.h);
    }

    #[kithara::test]
    fn a_deck_holding_nothing_ahead_of_the_playhead_draws_no_strip() {
        let list = strip_face(WaveStyle::Micro, 0.5);

        assert!(fill_rect(list.commands(), consts::COLOR).is_none());
    }

    #[kithara::test]
    fn only_the_micro_style_draws_the_held_strip() {
        for style in [WaveStyle::Default, WaveStyle::Hero] {
            let list = strip_face(style, 0.8);

            assert!(
                fill_rect(list.commands(), consts::COLOR).is_none(),
                "{style:?} drew the held strip"
            );
        }
    }

    fn has_image_color(commands: &[DrawCmd], color: Rgba) -> bool {
        let target = super::super::strips::rgba_bytes(color);
        commands.iter().any(|command| match command {
            DrawCmd::Image { image, .. } => image
                .rgba()
                .is_some_and(|rgba| rgba.as_chunks::<4>().0.contains(&target)),
            DrawCmd::Clip { list, .. } => has_image_color(list.commands(), color),
            _ => false,
        })
    }

    fn has_fill(commands: &[DrawCmd], color: Rgba) -> bool {
        commands
            .iter()
            .any(|command| matches!(command, DrawCmd::Fill { paint: Paint::Solid(found), .. } if *found == color))
    }

    /// A rule the painter drew in `color`: a mark down the wave is filled on
    /// the columns it covers rather than stroked astride them, so it reads as a
    /// rectangle taller than it is wide.
    fn has_rule(commands: &[DrawCmd], color: Rgba) -> bool {
        commands.iter().any(|command| {
            matches!(
                command,
                DrawCmd::Fill {
                    geom: Geom::Rect(rect),
                    paint: Paint::Solid(found),
                } if *found == color && rect.h > rect.w
            )
        })
    }

    fn has_stroke(commands: &[DrawCmd], color: Rgba) -> bool {
        commands.iter().any(
            |command| matches!(command, DrawCmd::Stroke { color: found, .. } if *found == color),
        )
    }

    fn fill_rect(commands: &[DrawCmd], color: Rgba) -> Option<Rect> {
        commands.iter().find_map(|command| match command {
            DrawCmd::Fill {
                geom: Geom::Rect(rect),
                paint: Paint::Solid(found),
            } if *found == color => Some(*rect),
            _ => None,
        })
    }

    fn text_bounds(commands: &[DrawCmd], expected: &str) -> Option<Rect> {
        commands.iter().find_map(|command| match command {
            DrawCmd::Text {
                content,
                run,
                transform,
                ..
            } if content == expected => {
                let origin = transform.apply(Pt { x: 0.0, y: 0.0 });
                Some(Rect {
                    x: origin.x,
                    y: origin.y,
                    w: run.width(),
                    h: run.height(),
                })
            }
            DrawCmd::Clip { list, .. } => text_bounds(list.commands(), expected),
            _ => None,
        })
    }

    fn overlay_palette() -> OverlayPalette {
        OverlayPalette {
            background: color(0.11),
            art_background: color(0.12),
            art_border: color(0.13),
            art_label: color(0.14),
            title: color(0.15),
            artist: color(0.16),
            readout_background: color(0.17),
            readout_border: color(0.18),
            readout_label: color(0.19),
            bpm: color(0.21),
            key: color(0.22),
            remain: color(0.23),
            badge_background: color(0.24),
            badge_border: color(0.25),
            badge_text: color(0.26),
        }
    }

    const fn coverage_palette() -> bars::CoveragePalette {
        bars::CoveragePalette {
            edge: color(0.11),
            mark: color(0.12),
        }
    }

    const fn color(r: f32) -> Rgba {
        Rgba {
            r,
            a: 1.0,
            b: 0.0,
            g: 0.0,
        }
    }
}
