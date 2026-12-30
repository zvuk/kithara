use serde::{Deserialize, Serialize};

use super::{
    palette::ColorRole,
    primitives::TextRoleSkin,
    tones::{
        bad_metric, check_box, check_non_negative, check_positive, check_share, check_text,
        check_unit_share,
    },
};
use crate::{error::UiDocError, ids::SourceUri, size::SizeSpec};

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize, kithara_derive::SkinWalk)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct KnobSkin {
    pub body_border: ColorRole,
    pub body_fill: ColorRole,
    pub indicator_color: ColorRole,
    pub track_color: ColorRole,
    pub value_color: ColorRole,
    pub size: SizeSpec,
    pub large_size: SizeSpec,
    pub medium_size: SizeSpec,
    pub small_size: SizeSpec,
    pub label_text: TextRoleSkin,
    pub body_border_width: f32,
    pub body_ratio: f32,
    /// How opaque an inert knob is.
    pub disabled_alpha: f32,
    pub drag_range: f32,
    /// What Shift multiplies the travel of a drag by.
    pub fine_drag: f32,
    pub indicator_width: f32,
    pub label_gap: f32,
    pub label_height: f32,
    pub neutral_angle: f32,
    pub outer_inset: f32,
    /// How far short of the rim the pointer of the small face ends.
    pub small_indicator_inset: f32,
    /// Where the pointer of the small face begins, as a share of the body.
    pub small_indicator_start: f32,
    pub start_angle: f32,
    pub sweep_angle: f32,
    pub track_alpha: f32,
    pub track_width: f32,
    /// One wheel tick or one arrow key.
    pub wheel_step: f32,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(default, deny_unknown_fields)]
#[non_exhaustive]
pub struct KnobPatch {
    pub body_border: Option<ColorRole>,
    pub body_border_width: Option<f32>,
    pub body_fill: Option<ColorRole>,
    pub body_ratio: Option<f32>,
    pub disabled_alpha: Option<f32>,
    pub drag_range: Option<f32>,
    pub fine_drag: Option<f32>,
    pub indicator_color: Option<ColorRole>,
    pub indicator_width: Option<f32>,
    pub label_gap: Option<f32>,
    pub label_height: Option<f32>,
    pub label_text: Option<TextRoleSkin>,
    pub large_size: Option<SizeSpec>,
    pub medium_size: Option<SizeSpec>,
    pub neutral_angle: Option<f32>,
    pub outer_inset: Option<f32>,
    pub size: Option<SizeSpec>,
    pub small_indicator_inset: Option<f32>,
    pub small_indicator_start: Option<f32>,
    pub small_size: Option<SizeSpec>,
    pub start_angle: Option<f32>,
    pub sweep_angle: Option<f32>,
    pub track_alpha: Option<f32>,
    pub track_color: Option<ColorRole>,
    pub track_width: Option<f32>,
    pub value_color: Option<ColorRole>,
    pub wheel_step: Option<f32>,
}

impl KnobSkin {
    /// The angle two skin measurements can miss an exact touch by.
    const SLACK: f64 = 1e-4;
    /// The share of the sweep that parts it into two halves.
    const MIDDLE: f32 = 0.5;

    pub(crate) fn patch(&mut self, patch: KnobPatch) {
        super::patch::patch_field(&mut self.body_border, patch.body_border);
        super::patch::patch_field(&mut self.body_fill, patch.body_fill);
        super::patch::patch_field(&mut self.indicator_color, patch.indicator_color);
        super::patch::patch_field(&mut self.track_color, patch.track_color);
        super::patch::patch_field(&mut self.value_color, patch.value_color);
        super::patch::patch_field(&mut self.size, patch.size);
        super::patch::patch_field(&mut self.large_size, patch.large_size);
        super::patch::patch_field(&mut self.medium_size, patch.medium_size);
        super::patch::patch_field(&mut self.small_size, patch.small_size);
        super::patch::patch_field(&mut self.label_text, patch.label_text);
        super::patch::patch_field(&mut self.body_border_width, patch.body_border_width);
        super::patch::patch_field(&mut self.body_ratio, patch.body_ratio);
        super::patch::patch_field(&mut self.disabled_alpha, patch.disabled_alpha);
        super::patch::patch_field(&mut self.drag_range, patch.drag_range);
        super::patch::patch_field(&mut self.fine_drag, patch.fine_drag);
        super::patch::patch_field(&mut self.indicator_width, patch.indicator_width);
        super::patch::patch_field(&mut self.label_gap, patch.label_gap);
        super::patch::patch_field(&mut self.label_height, patch.label_height);
        super::patch::patch_field(&mut self.neutral_angle, patch.neutral_angle);
        super::patch::patch_field(&mut self.outer_inset, patch.outer_inset);
        super::patch::patch_field(&mut self.small_indicator_inset, patch.small_indicator_inset);
        super::patch::patch_field(&mut self.small_indicator_start, patch.small_indicator_start);
        super::patch::patch_field(&mut self.start_angle, patch.start_angle);
        super::patch::patch_field(&mut self.sweep_angle, patch.sweep_angle);
        super::patch::patch_field(&mut self.track_alpha, patch.track_alpha);
        super::patch::patch_field(&mut self.track_width, patch.track_width);
        super::patch::patch_field(&mut self.wheel_step, patch.wheel_step);
    }

    /// # Errors
    /// Returns [`UiDocError::BadSkinMetric`] for a metric that no dial can have.
    pub(crate) fn validate(&self, origin: &SourceUri) -> Result<(), UiDocError> {
        self.check_ranges(origin)?;
        self.check_sweep(origin)?;
        self.check_shape(origin)
    }

    /// Refuses a metric outside the range a dial can have.
    fn check_ranges(&self, origin: &SourceUri) -> Result<(), UiDocError> {
        for (field, value) in [
            ("knob.body_border_width", self.body_border_width),
            ("knob.indicator_width", self.indicator_width),
            ("knob.label_gap", self.label_gap),
            ("knob.label_height", self.label_height),
            ("knob.neutral_angle", self.neutral_angle),
            ("knob.outer_inset", self.outer_inset),
            ("knob.small_indicator_inset", self.small_indicator_inset),
            ("knob.start_angle", self.start_angle),
            ("knob.track_width", self.track_width),
        ] {
            check_non_negative(field, value, origin)?;
        }
        for (field, value) in [
            ("knob.drag_range", self.drag_range),
            ("knob.fine_drag", self.fine_drag),
            ("knob.sweep_angle", self.sweep_angle),
            ("knob.wheel_step", self.wheel_step),
        ] {
            check_positive(field, value, origin)?;
        }
        Ok(())
    }

    /// Refuses a sweep that passes a full turn, collapses, or covers the readout window.
    fn check_sweep(&self, origin: &SourceUri) -> Result<(), UiDocError> {
        if self.sweep_angle > std::f32::consts::TAU {
            return Err(bad_metric(
                "knob.sweep_angle",
                self.sweep_angle,
                "must not pass a full turn",
                origin,
            ));
        }
        let turn = std::f64::consts::TAU;
        let cutout = std::f64::consts::FRAC_PI_2;
        let edge = std::f64::consts::FRAC_PI_4;
        for (from, to) in [(0.0, 1.0), (0.0, Self::MIDDLE), (Self::MIDDLE, 1.0)] {
            let begin = self.start_angle + self.sweep_angle * from;
            let close = self.start_angle + self.sweep_angle * to;
            let span = f64::from(close - begin);
            if span == 0.0 {
                return Err(bad_metric(
                    "knob.sweep_angle",
                    self.sweep_angle,
                    "must still span an angle at its start",
                    origin,
                ));
            }
            let end = f64::from(begin) + span;
            let free = (edge - end).rem_euclid(turn);
            let free = if free > turn - Self::SLACK {
                free - turn
            } else {
                free
            };
            if free + cutout > turn - span + Self::SLACK {
                return Err(bad_metric(
                    "knob.sweep_angle",
                    self.sweep_angle,
                    "must leave the bottom quarter turn of the dial open",
                    origin,
                ));
            }
        }
        Ok(())
    }

    /// Refuses a share, a text or a box that no dial can have.
    fn check_shape(&self, origin: &SourceUri) -> Result<(), UiDocError> {
        for (field, value) in [
            ("knob.body_ratio", self.body_ratio),
            ("knob.small_indicator_start", self.small_indicator_start),
        ] {
            check_share(field, value, 0.0, origin)?;
        }
        check_unit_share("knob.disabled_alpha", self.disabled_alpha, origin)?;
        check_unit_share("knob.track_alpha", self.track_alpha, origin)?;
        check_text("knob.label_text", self.label_text, origin)?;
        for (field, size) in [
            ("knob.size", self.size),
            ("knob.large_size", self.large_size),
            ("knob.medium_size", self.medium_size),
            ("knob.small_size", self.small_size),
        ] {
            check_box(field, size, origin)?;
        }
        Ok(())
    }
}
