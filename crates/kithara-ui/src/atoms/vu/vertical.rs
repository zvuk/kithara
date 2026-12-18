use num_traits::cast::AsPrimitive;

use crate::{
    atoms::design::crossfader::{TickAxis, TickRail},
    draw::{DrawListBuilder, Rect, Rgba},
    render::{Skin, StereoLevels, theme::RenderPalette},
    skin::VuVerticalSkin,
};

/// Colour of one VU segment from its unlit state and band thresholds.
pub(super) fn segment_color(
    palette: &RenderPalette,
    unlit: bool,
    ratio: f32,
    thresholds: (f32, f32),
) -> Rgba {
    let (danger, warning) = thresholds;
    if unlit {
        palette.bg_inset
    } else if ratio > danger {
        palette.danger
    } else if ratio > warning {
        palette.warning
    } else {
        palette.success
    }
}

/// Number of lit segments for `level`, keeping zone transitions aligned across
/// meter lengths.
pub(super) fn lit_segments(level: f32, count: f32, thresholds: (f32, f32)) -> f32 {
    let (danger, warning) = thresholds;
    let level = level.clamp(0.0, 1.0);
    if level <= 0.0 || count <= 0.0 {
        return 0.0;
    }
    let ok_end = (warning * count).floor().min(count);
    let warn_end = (danger * count).floor().clamp(ok_end, count);
    let raw = (level * count).round();
    if level > danger {
        raw.clamp((warn_end + 1.0).min(count), count)
    } else if level > warning {
        raw.clamp((ok_end + 1.0).min(warn_end), warn_end)
    } else {
        raw.min(ok_end)
    }
}

/// Number of whole segments of `size` separated by `gap` that fit in `length`.
pub(super) fn segment_count(length: f32, size: f32, gap: f32) -> usize {
    let step = size + gap;
    if step <= 0.0 || length < size {
        return 0;
    }
    let count = ((length + gap) / step).floor();
    count.max(0.0).as_()
}

#[derive(Clone, PartialEq, kithara_derive::ControlPainter)]
#[control_painter(
    data = StereoLevels,
    draw = self.paint(list, *data, bounds)
)]
pub(crate) struct VerticalVu {
    ticks: Option<TickRail>,
    palette: RenderPalette,
    thumb_color: Rgba,
    thumb_notch_color: Rgba,
    metrics: VuVerticalSkin,
}

impl VerticalVu {
    pub(crate) fn new(ticks: bool, skin: &Skin) -> Self {
        Self {
            metrics: skin.vu_vertical,
            palette: *skin.palette,
            thumb_color: skin.rgba(skin.vu_vertical.thumb_color),
            thumb_notch_color: skin.rgba(skin.vu_vertical.thumb_notch_color),
            ticks: ticks.then(|| TickRail::new(TickAxis::Vertical, skin.vu_vertical.ticks, skin)),
        }
    }

    pub(crate) fn paint(&self, list: &mut DrawListBuilder, levels: StereoLevels, bounds: Rect) {
        let fader = if self.ticks.is_some() {
            fader_bounds(bounds, self.metrics.fader_width)
        } else {
            bounds
        };
        if let Some(rail) = &self.ticks {
            rail.paint(
                list,
                tick_rail_bounds(bounds, fader.x, self.metrics.ticks.gap),
            );
        }
        self.paint_segments(list, fader, levels);
        self.paint_thumb(list, fader, levels.volume);
    }

    fn paint_segments(&self, list: &mut DrawListBuilder, bounds: Rect, levels: StereoLevels) {
        let count_usize = segment_count(
            bounds.h,
            self.metrics.segment_height,
            self.metrics.segment_gap,
        );
        if count_usize == 0 {
            return;
        }
        let count: f32 = count_usize.as_();

        let step = self.metrics.segment_height + self.metrics.segment_gap;
        let level = (levels.l.max(levels.r) * levels.volume).clamp(0.0, 1.0);
        let thresholds = (
            self.metrics.danger_threshold,
            self.metrics.warning_threshold,
        );
        let lit = lit_segments(level, count, thresholds);
        let width = (bounds.w - self.metrics.segment_inset_x * 2.0).max(0.0);
        for index in 0..count_usize {
            let index: f32 = index.as_();
            let ratio = (index + 1.0) / count;
            let color = segment_color(&self.palette, index >= lit, ratio, thresholds);
            list.fill_rect(
                Rect {
                    h: self.metrics.segment_height,
                    w: width,
                    x: bounds.x + self.metrics.segment_inset_x,
                    y: bounds.y + bounds.h - self.metrics.segment_height - index * step,
                },
                color,
            );
        }
    }

    fn paint_thumb(&self, list: &mut DrawListBuilder, bounds: Rect, volume: f32) {
        let travel = (bounds.h - self.metrics.thumb_height).max(0.0);
        let y = bounds.y + ((1.0 - volume.clamp(0.0, 1.0)) * travel).round();
        list.fill_rect(
            Rect {
                y,
                h: self.metrics.thumb_height,
                w: bounds.w,
                x: bounds.x,
            },
            self.thumb_color,
        );
        if self.metrics.thumb_notch_offset < self.metrics.thumb_height {
            list.fill_rect(
                Rect {
                    h: self.metrics.thumb_notch_height,
                    w: bounds.w,
                    x: bounds.x,
                    y: y + self.metrics.thumb_notch_offset,
                },
                self.thumb_notch_color,
            );
        }
    }
}

fn fader_bounds(bounds: Rect, width: f32) -> Rect {
    let width = width.clamp(0.0, bounds.w);
    Rect {
        w: width,
        x: bounds.x + bounds.w - width,
        ..bounds
    }
}

fn tick_rail_bounds(bounds: Rect, fader_x: f32, gap: f32) -> Rect {
    let right = (fader_x - gap).max(bounds.x);
    Rect {
        w: right - bounds.x,
        ..bounds
    }
}

#[cfg(test)]
mod tests {
    use kithara_test_utils::kithara;

    use super::*;
    use crate::builtin;

    #[kithara::test]
    fn the_fader_keeps_its_width_and_yields_the_rest_to_the_ticks() {
        let bare = fader_bounds(
            Rect {
                h: 0.0,
                w: 18.0,
                x: 3.0,
                y: 0.0,
            },
            18.0,
        );
        let with_ticks = fader_bounds(
            Rect {
                h: 0.0,
                w: 38.0,
                x: 3.0,
                y: 0.0,
            },
            18.0,
        );

        assert_eq!(bare.x, 3.0);
        assert_eq!(bare.w, 18.0);
        assert_eq!(with_ticks.x, 23.0);
        assert_eq!(with_ticks.w, 18.0);
    }

    #[kithara::test]
    fn segment_color_follows_lit_then_warning_then_danger() {
        let palette = *builtin::skin().palette;

        assert_eq!(
            segment_color(&palette, true, 0.9, (0.8, 0.6)),
            palette.bg_inset
        );
        assert_eq!(
            segment_color(&palette, false, 0.5, (0.8, 0.6)),
            palette.success
        );
        assert_eq!(
            segment_color(&palette, false, 0.7, (0.8, 0.6)),
            palette.warning
        );
        assert_eq!(
            segment_color(&palette, false, 0.9, (0.8, 0.6)),
            palette.danger
        );
    }
}
