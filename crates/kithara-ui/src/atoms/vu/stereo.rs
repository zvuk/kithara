use num_traits::cast::AsPrimitive;

use super::vertical::{lit_segments, segment_color, segment_count};
use crate::{
    draw::{DrawListBuilder, Rect},
    render::{Skin, StereoLevels, theme::RenderPalette},
    skin::VuStereoSkin,
};

#[derive(Clone, PartialEq, kithara_derive::ControlPainter)]
#[control_painter(
    data = StereoLevels,
    draw = self.paint(list, *data, bounds)
)]
pub(crate) struct StereoMeter {
    carriage: bool,
    palette: RenderPalette,
    metrics: VuStereoSkin,
}

impl StereoMeter {
    pub(crate) fn new(skin: &Skin) -> Self {
        Self::build(skin, true)
    }

    pub(crate) fn recorder(skin: &Skin) -> Self {
        const WIDTH: f32 = 3.0;
        const HEIGHT: f32 = 8.0;
        let mut meter = Self::build(skin, false);
        meter.metrics.segment_width = WIDTH;
        meter.metrics.segment_height = HEIGHT;
        meter
    }

    fn build(skin: &Skin, carriage: bool) -> Self {
        Self {
            carriage,
            metrics: skin.vu_stereo,
            palette: *skin.palette,
        }
    }

    pub(crate) fn paint(&self, list: &mut DrawListBuilder, levels: StereoLevels, bounds: Rect) {
        list.fill_rect(bounds, self.palette.bg_deep);
        self.paint_rows(list, &[levels.l, levels.r], bounds);

        if self.carriage {
            list.fill_rect(
                Rect {
                    h: bounds.h,
                    w: self.metrics.carriage_width,
                    x: bounds.x + levels.volume.clamp(0.0, 1.0) * bounds.w,
                    y: bounds.y,
                },
                self.palette.accent,
            );
        }
    }

    pub(crate) fn paint_rows(&self, list: &mut DrawListBuilder, rows: &[f32], bounds: Rect) {
        const MAX_ROWS: usize = 2;
        let row_count = rows.len().min(MAX_ROWS);
        if row_count == 0 {
            return;
        }
        let row_count_f: f32 = row_count.as_();
        let stack_h = row_count_f * self.metrics.segment_height
            + (row_count_f - 1.0) * self.metrics.segment_gap;
        let top = bounds.y + ((bounds.h - stack_h) * 0.5).max(0.0);
        let row_step = self.metrics.segment_height + self.metrics.segment_gap;
        for (row_idx, &level) in rows.iter().take(MAX_ROWS).enumerate() {
            let row_idx_f: f32 = row_idx.as_();
            let row = Rect {
                h: self.metrics.segment_height,
                w: bounds.w,
                x: bounds.x,
                y: top + row_idx_f * row_step,
            };
            self.paint_channel(list, row, level);
        }
    }

    fn paint_channel(&self, list: &mut DrawListBuilder, row: Rect, level: f32) {
        const RECORDER_SEGMENTS: usize = 20;
        let count_usize = if self.carriage {
            segment_count(row.w, self.metrics.segment_width, self.metrics.segment_gap)
        } else {
            RECORDER_SEGMENTS
        };
        if count_usize == 0 {
            return;
        }
        let count: f32 = count_usize.as_();
        let thresholds = (
            self.metrics.danger_threshold,
            self.metrics.warning_threshold,
        );
        let lit = if self.carriage {
            lit_segments(level, count, thresholds)
        } else {
            (level.clamp(0.0, 1.0) * count).round()
        };
        let step = self.metrics.segment_width + self.metrics.segment_gap;
        for index in 0..count_usize {
            let index: f32 = index.as_();
            let ratio = (index + 1.0) / count;
            let color = segment_color(&self.palette, index >= lit, ratio, thresholds);
            list.fill_rect(
                Rect {
                    h: self.metrics.segment_height,
                    w: self.metrics.segment_width,
                    x: row.x + index * step,
                    y: row.y,
                },
                color,
            );
        }
    }
}
