use serde::{Deserialize, Serialize};

use super::{
    palette::ColorRole,
    primitives::{FrameSkin, TextRoleSkin, ToneColors},
    tones::{
        bad_metric, check_box, check_non_negative, check_positive, check_share, check_text,
        check_unit_share,
    },
};
use crate::{error::UiDocError, ids::SourceUri, size::SizeSpec};

/// Menu icon sizes. Row geometry lives in the markup and menu typography in [`TextSkin`].
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize, kithara_derive::SkinWalk)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct MenuSkin {
    pub icon_color: ColorRole,
    pub burger_icon_size: f32,
    pub cell_icon_size: f32,
    pub icon_size: f32,
    pub small_icon_size: f32,
}

/// What a skin can restate of [`MenuSkin`].
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(default, deny_unknown_fields)]
#[non_exhaustive]
pub struct MenuPatch {
    pub burger_icon_size: Option<f32>,
    pub cell_icon_size: Option<f32>,
    pub icon_color: Option<ColorRole>,
    pub icon_size: Option<f32>,
    pub small_icon_size: Option<f32>,
}

impl MenuSkin {
    /// Takes every field the patch restates, keeping the rest.
    pub(crate) fn patch(&mut self, patch: MenuPatch) {
        super::patch::patch_field(&mut self.icon_color, patch.icon_color);
        super::patch::patch_field(&mut self.burger_icon_size, patch.burger_icon_size);
        super::patch::patch_field(&mut self.cell_icon_size, patch.cell_icon_size);
        super::patch::patch_field(&mut self.icon_size, patch.icon_size);
        super::patch::patch_field(&mut self.small_icon_size, patch.small_icon_size);
    }
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize, kithara_derive::SkinWalk)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct SegmentedSkin {
    pub active_background: ColorRole,
    pub active_text: ColorRole,
    pub background: ColorRole,
    pub frame: FrameSkin,
    pub size: SizeSpec,
    pub text: TextRoleSkin,
    pub padding_x: f32,
}

/// What a skin can restate of [`SegmentedSkin`].
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(default, deny_unknown_fields)]
#[non_exhaustive]
pub struct SegmentedPatch {
    pub active_background: Option<ColorRole>,
    pub active_text: Option<ColorRole>,
    pub background: Option<ColorRole>,
    pub frame: Option<FrameSkin>,
    pub padding_x: Option<f32>,
    pub size: Option<SizeSpec>,
    pub text: Option<TextRoleSkin>,
}

impl SegmentedSkin {
    /// Takes every field the patch restates, keeping the rest.
    pub(crate) fn patch(&mut self, patch: SegmentedPatch) {
        super::patch::patch_field(&mut self.active_background, patch.active_background);
        super::patch::patch_field(&mut self.active_text, patch.active_text);
        super::patch::patch_field(&mut self.background, patch.background);
        super::patch::patch_field(&mut self.text, patch.text);
        super::patch::patch_field(&mut self.frame, patch.frame);
        super::patch::patch_field(&mut self.size, patch.size);
        super::patch::patch_field(&mut self.padding_x, patch.padding_x);
    }
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize, kithara_derive::SkinWalk)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct SelectSkin {
    pub background: ColorRole,
    pub chevron_color: ColorRole,
    pub frame: FrameSkin,
    pub size: SizeSpec,
    pub text: TextRoleSkin,
    pub chevron_size: f32,
    pub padding_x: f32,
    pub padding_y: f32,
}

/// What a skin can restate of [`SelectSkin`].
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(default, deny_unknown_fields)]
#[non_exhaustive]
pub struct SelectPatch {
    pub background: Option<ColorRole>,
    pub chevron_color: Option<ColorRole>,
    pub chevron_size: Option<f32>,
    pub frame: Option<FrameSkin>,
    pub padding_x: Option<f32>,
    pub padding_y: Option<f32>,
    pub size: Option<SizeSpec>,
    pub text: Option<TextRoleSkin>,
}

impl SelectSkin {
    /// Takes every field the patch restates, keeping the rest.
    pub(crate) fn patch(&mut self, patch: SelectPatch) {
        super::patch::patch_field(&mut self.background, patch.background);
        super::patch::patch_field(&mut self.chevron_color, patch.chevron_color);
        super::patch::patch_field(&mut self.text, patch.text);
        super::patch::patch_field(&mut self.frame, patch.frame);
        super::patch::patch_field(&mut self.size, patch.size);
        super::patch::patch_field(&mut self.chevron_size, patch.chevron_size);
        super::patch::patch_field(&mut self.padding_x, patch.padding_x);
        super::patch::patch_field(&mut self.padding_y, patch.padding_y);
    }
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize, kithara_derive::SkinWalk)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct StatusDotSkin {
    pub size: SizeSpec,
    pub text: TextRoleSkin,
    pub tones: ToneColors,
    pub dot_size: f32,
    pub gap: f32,
}

/// What a skin can restate of [`StatusDotSkin`].
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(default, deny_unknown_fields)]
#[non_exhaustive]
pub struct StatusDotPatch {
    pub dot_size: Option<f32>,
    pub gap: Option<f32>,
    pub size: Option<SizeSpec>,
    pub text: Option<TextRoleSkin>,
    pub tones: Option<ToneColors>,
}

impl StatusDotSkin {
    /// Takes every field the patch restates, keeping the rest.
    pub(crate) fn patch(&mut self, patch: StatusDotPatch) {
        super::patch::patch_field(&mut self.tones, patch.tones);
        super::patch::patch_field(&mut self.text, patch.text);
        super::patch::patch_field(&mut self.size, patch.size);
        super::patch::patch_field(&mut self.dot_size, patch.dot_size);
        super::patch::patch_field(&mut self.gap, patch.gap);
    }
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize, kithara_derive::SkinWalk)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct SwatchSkin {
    pub frame: FrameSkin,
    pub size: SizeSpec,
    pub hex: TextRoleSkin,
    pub label: TextRoleSkin,
    pub box_height: f32,
    pub box_label_gap: f32,
    pub label_hex_gap: f32,
}

/// What a skin can restate of [`SwatchSkin`].
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(default, deny_unknown_fields)]
#[non_exhaustive]
pub struct SwatchPatch {
    pub box_height: Option<f32>,
    pub box_label_gap: Option<f32>,
    pub frame: Option<FrameSkin>,
    pub hex: Option<TextRoleSkin>,
    pub label: Option<TextRoleSkin>,
    pub label_hex_gap: Option<f32>,
    pub size: Option<SizeSpec>,
}

impl SwatchSkin {
    /// Takes every field the patch restates, keeping the rest.
    pub(crate) fn patch(&mut self, patch: SwatchPatch) {
        super::patch::patch_field(&mut self.frame, patch.frame);
        super::patch::patch_field(&mut self.size, patch.size);
        super::patch::patch_field(&mut self.hex, patch.hex);
        super::patch::patch_field(&mut self.label, patch.label);
        super::patch::patch_field(&mut self.box_height, patch.box_height);
        super::patch::patch_field(&mut self.box_label_gap, patch.box_label_gap);
        super::patch::patch_field(&mut self.label_hex_gap, patch.label_hex_gap);
    }
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize, kithara_derive::SkinWalk)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct CellSkin {
    pub background: ColorRole,
    pub frame: FrameSkin,
    pub highlighted_frame: FrameSkin,
    pub size: SizeSpec,
    pub label_gap: f32,
    pub label_height: f32,
}

/// What a skin can restate of [`CellSkin`].
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(default, deny_unknown_fields)]
#[non_exhaustive]
pub struct CellPatch {
    pub background: Option<ColorRole>,
    pub frame: Option<FrameSkin>,
    pub highlighted_frame: Option<FrameSkin>,
    pub label_gap: Option<f32>,
    pub label_height: Option<f32>,
    pub size: Option<SizeSpec>,
}

impl CellSkin {
    /// Takes every field the patch restates, keeping the rest.
    pub(crate) fn patch(&mut self, patch: CellPatch) {
        super::patch::patch_field(&mut self.background, patch.background);
        super::patch::patch_field(&mut self.frame, patch.frame);
        super::patch::patch_field(&mut self.highlighted_frame, patch.highlighted_frame);
        super::patch::patch_field(&mut self.size, patch.size);
        super::patch::patch_field(&mut self.label_gap, patch.label_gap);
        super::patch::patch_field(&mut self.label_height, patch.label_height);
    }
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize, kithara_derive::SkinWalk)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct FaderSkin {
    pub handle_color: ColorRole,
    pub icon_color: ColorRole,
    pub panel_color: ColorRole,
    pub rail_empty: ColorRole,
    pub rail_filled: ColorRole,
    pub segment_dim: ColorRole,
    pub segment_lit: ColorRole,
    pub tick_color: ColorRole,
    pub handle_frame: FrameSkin,
    pub rail_frame: FrameSkin,
    pub strip_frame: FrameSkin,
    pub size: SizeSpec,
    pub label: TextRoleSkin,
    pub content_gap: f32,
    pub control_height: f32,
    pub control_padding_x: f32,
    pub control_padding_y: f32,
    pub icon_size: f32,
    pub icon_width: f32,
    pub label_width: f32,
    pub rail_width: f32,
    pub segment_gap: f32,
    pub segment_height: f32,
    pub slider_height: f32,
    pub strip_height: f32,
    pub strip_padding: f32,
    pub tick_height: f32,
    pub tick_step: f32,
    pub tick_width: f32,
    pub ticks_height: f32,
    pub step: f64,
    pub handle_width: u16,
    pub segment_count: usize,
}

/// What a skin can restate of [`FaderSkin`].
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(default, deny_unknown_fields)]
#[non_exhaustive]
pub struct FaderPatch {
    pub content_gap: Option<f32>,
    pub control_height: Option<f32>,
    pub control_padding_x: Option<f32>,
    pub control_padding_y: Option<f32>,
    pub handle_color: Option<ColorRole>,
    pub handle_frame: Option<FrameSkin>,
    pub handle_width: Option<u16>,
    pub icon_color: Option<ColorRole>,
    pub icon_size: Option<f32>,
    pub icon_width: Option<f32>,
    pub label: Option<TextRoleSkin>,
    pub label_width: Option<f32>,
    pub panel_color: Option<ColorRole>,
    pub rail_empty: Option<ColorRole>,
    pub rail_filled: Option<ColorRole>,
    pub rail_frame: Option<FrameSkin>,
    pub rail_width: Option<f32>,
    pub segment_count: Option<usize>,
    pub segment_dim: Option<ColorRole>,
    pub segment_gap: Option<f32>,
    pub segment_height: Option<f32>,
    pub segment_lit: Option<ColorRole>,
    pub size: Option<SizeSpec>,
    pub slider_height: Option<f32>,
    pub step: Option<f64>,
    pub strip_frame: Option<FrameSkin>,
    pub strip_height: Option<f32>,
    pub strip_padding: Option<f32>,
    pub tick_color: Option<ColorRole>,
    pub tick_height: Option<f32>,
    pub tick_step: Option<f32>,
    pub tick_width: Option<f32>,
    pub ticks_height: Option<f32>,
}

impl FaderSkin {
    /// Takes every field the patch restates, keeping the rest.
    pub(crate) fn patch(&mut self, patch: FaderPatch) {
        super::patch::patch_field(&mut self.handle_color, patch.handle_color);
        super::patch::patch_field(&mut self.icon_color, patch.icon_color);
        super::patch::patch_field(&mut self.panel_color, patch.panel_color);
        super::patch::patch_field(&mut self.rail_empty, patch.rail_empty);
        super::patch::patch_field(&mut self.rail_filled, patch.rail_filled);
        super::patch::patch_field(&mut self.segment_dim, patch.segment_dim);
        super::patch::patch_field(&mut self.segment_lit, patch.segment_lit);
        super::patch::patch_field(&mut self.tick_color, patch.tick_color);
        super::patch::patch_field(&mut self.label, patch.label);
        super::patch::patch_field(&mut self.handle_frame, patch.handle_frame);
        super::patch::patch_field(&mut self.rail_frame, patch.rail_frame);
        super::patch::patch_field(&mut self.strip_frame, patch.strip_frame);
        super::patch::patch_field(&mut self.size, patch.size);
        super::patch::patch_field(&mut self.content_gap, patch.content_gap);
        super::patch::patch_field(&mut self.control_height, patch.control_height);
        super::patch::patch_field(&mut self.control_padding_x, patch.control_padding_x);
        super::patch::patch_field(&mut self.control_padding_y, patch.control_padding_y);
        super::patch::patch_field(&mut self.icon_size, patch.icon_size);
        super::patch::patch_field(&mut self.icon_width, patch.icon_width);
        super::patch::patch_field(&mut self.label_width, patch.label_width);
        super::patch::patch_field(&mut self.rail_width, patch.rail_width);
        super::patch::patch_field(&mut self.segment_gap, patch.segment_gap);
        super::patch::patch_field(&mut self.segment_height, patch.segment_height);
        super::patch::patch_field(&mut self.slider_height, patch.slider_height);
        super::patch::patch_field(&mut self.strip_height, patch.strip_height);
        super::patch::patch_field(&mut self.strip_padding, patch.strip_padding);
        super::patch::patch_field(&mut self.tick_height, patch.tick_height);
        super::patch::patch_field(&mut self.tick_step, patch.tick_step);
        super::patch::patch_field(&mut self.tick_width, patch.tick_width);
        super::patch::patch_field(&mut self.ticks_height, patch.ticks_height);
        super::patch::patch_field(&mut self.step, patch.step);
        super::patch::patch_field(&mut self.handle_width, patch.handle_width);
        super::patch::patch_field(&mut self.segment_count, patch.segment_count);
    }
}

/// What a dial of two directions adds to [`KnobSkin`](super::controls::KnobSkin),
/// which gives it the arc, the body and the caption.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize, kithara_derive::SkinWalk)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct BipolarKnobSkin {
    /// The amount in the gap of the arc.
    pub amount_text: TextRoleSkin,
    /// The code of the side on the body.
    pub code_text: TextRoleSkin,
    /// The dot of a dial at rest. A turned dial has the colour of the arc.
    pub dot_color: ColorRole,
    /// The code and the dash at the centre.
    pub off_color: ColorRole,
    pub tick_color: ColorRole,
    /// The tick of a dial at the centre.
    pub tick_off_color: ColorRole,
    /// The dial and the caption row below it.
    pub labelled_size: SizeSpec,
    pub size: SizeSpec,
    /// How far the middle of the amount stands above the end of the radius.
    pub amount_lift: f32,
    /// Where the pointer begins beside a code, as a share of the body.
    pub coded_indicator_start: f32,
    /// The smallest dial that shows the codes and the amount.
    pub coded_side: f32,
    /// The positions this near to the centre are the centre.
    pub detent: f32,
    pub dot_gap: f32,
    pub dot_size: f32,
    /// The travel of a hand from one end to the other.
    pub drag_range: f32,
    /// Where the amount of a side starts to rise from zero.
    pub floor: f32,
    /// One wheel tick or one arrow key.
    pub step: f32,
    pub tick_length: f32,
    pub tick_width: f32,
}

/// What a skin can restate of [`BipolarKnobSkin`].
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(default, deny_unknown_fields)]
#[non_exhaustive]
pub struct BipolarKnobPatch {
    pub amount_lift: Option<f32>,
    pub amount_text: Option<TextRoleSkin>,
    pub code_text: Option<TextRoleSkin>,
    pub coded_indicator_start: Option<f32>,
    pub coded_side: Option<f32>,
    pub detent: Option<f32>,
    pub dot_color: Option<ColorRole>,
    pub dot_gap: Option<f32>,
    pub dot_size: Option<f32>,
    pub drag_range: Option<f32>,
    pub floor: Option<f32>,
    pub labelled_size: Option<SizeSpec>,
    pub off_color: Option<ColorRole>,
    pub size: Option<SizeSpec>,
    pub step: Option<f32>,
    pub tick_color: Option<ColorRole>,
    pub tick_length: Option<f32>,
    pub tick_off_color: Option<ColorRole>,
    pub tick_width: Option<f32>,
}

impl BipolarKnobSkin {
    pub(crate) fn patch(&mut self, patch: BipolarKnobPatch) {
        super::patch::patch_field(&mut self.amount_text, patch.amount_text);
        super::patch::patch_field(&mut self.code_text, patch.code_text);
        super::patch::patch_field(&mut self.dot_color, patch.dot_color);
        super::patch::patch_field(&mut self.off_color, patch.off_color);
        super::patch::patch_field(&mut self.tick_color, patch.tick_color);
        super::patch::patch_field(&mut self.tick_off_color, patch.tick_off_color);
        super::patch::patch_field(&mut self.labelled_size, patch.labelled_size);
        super::patch::patch_field(&mut self.size, patch.size);
        super::patch::patch_field(&mut self.amount_lift, patch.amount_lift);
        super::patch::patch_field(&mut self.coded_indicator_start, patch.coded_indicator_start);
        super::patch::patch_field(&mut self.coded_side, patch.coded_side);
        super::patch::patch_field(&mut self.detent, patch.detent);
        super::patch::patch_field(&mut self.dot_gap, patch.dot_gap);
        super::patch::patch_field(&mut self.dot_size, patch.dot_size);
        super::patch::patch_field(&mut self.drag_range, patch.drag_range);
        super::patch::patch_field(&mut self.floor, patch.floor);
        super::patch::patch_field(&mut self.step, patch.step);
        super::patch::patch_field(&mut self.tick_length, patch.tick_length);
        super::patch::patch_field(&mut self.tick_width, patch.tick_width);
    }

    /// # Errors
    /// Returns [`UiDocError::BadSkinMetric`] for a metric that no dial can have.
    pub(crate) fn validate(&self, origin: &SourceUri) -> Result<(), UiDocError> {
        for (field, value) in [
            ("bipolar_knob.amount_lift", self.amount_lift),
            ("bipolar_knob.coded_side", self.coded_side),
            ("bipolar_knob.dot_gap", self.dot_gap),
            ("bipolar_knob.dot_size", self.dot_size),
            ("bipolar_knob.tick_length", self.tick_length),
            ("bipolar_knob.tick_width", self.tick_width),
        ] {
            check_non_negative(field, value, origin)?;
        }
        for (field, value, least) in [
            ("bipolar_knob.detent", self.detent, 0.0),
            ("bipolar_knob.floor", self.floor, self.detent),
            ("bipolar_knob.step", self.step, self.detent),
            (
                "bipolar_knob.coded_indicator_start",
                self.coded_indicator_start,
                0.0,
            ),
        ] {
            check_share(field, value, least, origin)?;
        }
        check_positive("bipolar_knob.drag_range", self.drag_range, origin)?;
        check_text("bipolar_knob.code_text", self.code_text, origin)?;
        check_text("bipolar_knob.amount_text", self.amount_text, origin)?;
        check_box("bipolar_knob.size", self.size, origin)?;
        check_box("bipolar_knob.labelled_size", self.labelled_size, origin)
    }
}

/// A mode selector and amount ring. [`KnobSkin`](super::controls::KnobSkin)
/// sets the arc angles. [`TreeSkin`](super::panels::TreeSkin) sets the menu colours.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize, kithara_derive::SkinWalk)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct DualRingKnobSkin {
    /// The amount in the gap of the ring.
    pub amount_text: TextRoleSkin,
    /// The mode on the disc.
    pub code_text: TextRoleSkin,
    /// A mode in the list.
    pub menu_text: TextRoleSkin,
    /// The title over the list.
    pub menu_title_text: TextRoleSkin,
    pub disc_border: ColorRole,
    pub disc_fill: ColorRole,
    /// The rim of the disc while the amount cannot change.
    pub idle_border: ColorRole,
    /// The words while the amount cannot change.
    pub idle_color: ColorRole,
    /// The disc while the amount cannot change.
    pub idle_fill: ColorRole,
    /// The mark of a mode that is not selected.
    pub mark_color: ColorRole,
    /// The mark of the selected mode.
    pub mark_on_color: ColorRole,
    /// The line under the title.
    pub menu_rule: ColorRole,
    pub size: SizeSpec,
    /// The dial and the row of marks above it.
    pub step_size: SizeSpec,
    /// How far the middle of the amount stands above the end of the radius.
    pub amount_lift: f32,
    /// The travel of a hand from nothing to all.
    pub drag_range: f32,
    /// The disc as a share of the ring.
    pub inner_disc_ratio: f32,
    pub mark_size: f32,
    /// Between a mark and its mode in the list.
    pub menu_gap: f32,
    pub menu_item_height: f32,
    pub menu_padding: f32,
    pub menu_title_padding: f32,
    pub menu_width: f32,
    /// Between two marks above the dial.
    pub pip_gap: f32,
    /// Between the marks and the dial.
    pub pip_lift: f32,
    pub ring_width: f32,
    /// One arrow key.
    pub step: f32,
    /// The vertical tap limit must be four logical pixels.
    pub touch_slop: f32,
    /// One wheel tick.
    pub wheel_step: f32,
}

/// What a skin can restate of [`DualRingKnobSkin`].
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(default, deny_unknown_fields)]
#[non_exhaustive]
pub struct DualRingKnobPatch {
    pub amount_lift: Option<f32>,
    pub amount_text: Option<TextRoleSkin>,
    pub code_text: Option<TextRoleSkin>,
    pub disc_border: Option<ColorRole>,
    pub disc_fill: Option<ColorRole>,
    pub drag_range: Option<f32>,
    pub idle_border: Option<ColorRole>,
    pub idle_color: Option<ColorRole>,
    pub idle_fill: Option<ColorRole>,
    pub inner_disc_ratio: Option<f32>,
    pub mark_color: Option<ColorRole>,
    pub mark_on_color: Option<ColorRole>,
    pub mark_size: Option<f32>,
    pub menu_gap: Option<f32>,
    pub menu_item_height: Option<f32>,
    pub menu_padding: Option<f32>,
    pub menu_rule: Option<ColorRole>,
    pub menu_text: Option<TextRoleSkin>,
    pub menu_title_padding: Option<f32>,
    pub menu_title_text: Option<TextRoleSkin>,
    pub menu_width: Option<f32>,
    pub pip_gap: Option<f32>,
    pub pip_lift: Option<f32>,
    pub ring_width: Option<f32>,
    pub size: Option<SizeSpec>,
    pub step: Option<f32>,
    pub step_size: Option<SizeSpec>,
    pub touch_slop: Option<f32>,
    pub wheel_step: Option<f32>,
}

impl DualRingKnobSkin {
    pub(crate) const TOUCH_SLOP: f32 = 4.0;

    pub(crate) fn patch(&mut self, patch: DualRingKnobPatch) {
        super::patch::patch_field(&mut self.amount_text, patch.amount_text);
        super::patch::patch_field(&mut self.code_text, patch.code_text);
        super::patch::patch_field(&mut self.menu_text, patch.menu_text);
        super::patch::patch_field(&mut self.menu_title_text, patch.menu_title_text);
        super::patch::patch_field(&mut self.disc_border, patch.disc_border);
        super::patch::patch_field(&mut self.disc_fill, patch.disc_fill);
        super::patch::patch_field(&mut self.idle_border, patch.idle_border);
        super::patch::patch_field(&mut self.idle_color, patch.idle_color);
        super::patch::patch_field(&mut self.idle_fill, patch.idle_fill);
        super::patch::patch_field(&mut self.mark_color, patch.mark_color);
        super::patch::patch_field(&mut self.mark_on_color, patch.mark_on_color);
        super::patch::patch_field(&mut self.menu_rule, patch.menu_rule);
        super::patch::patch_field(&mut self.size, patch.size);
        super::patch::patch_field(&mut self.step_size, patch.step_size);
        super::patch::patch_field(&mut self.amount_lift, patch.amount_lift);
        super::patch::patch_field(&mut self.drag_range, patch.drag_range);
        super::patch::patch_field(&mut self.inner_disc_ratio, patch.inner_disc_ratio);
        super::patch::patch_field(&mut self.mark_size, patch.mark_size);
        super::patch::patch_field(&mut self.menu_gap, patch.menu_gap);
        super::patch::patch_field(&mut self.menu_item_height, patch.menu_item_height);
        super::patch::patch_field(&mut self.menu_padding, patch.menu_padding);
        super::patch::patch_field(&mut self.menu_title_padding, patch.menu_title_padding);
        super::patch::patch_field(&mut self.menu_width, patch.menu_width);
        super::patch::patch_field(&mut self.pip_gap, patch.pip_gap);
        super::patch::patch_field(&mut self.pip_lift, patch.pip_lift);
        super::patch::patch_field(&mut self.ring_width, patch.ring_width);
        super::patch::patch_field(&mut self.step, patch.step);
        super::patch::patch_field(&mut self.touch_slop, patch.touch_slop);
        super::patch::patch_field(&mut self.wheel_step, patch.wheel_step);
    }

    /// # Errors
    /// Returns [`UiDocError::BadSkinMetric`] for a metric that no dial can have.
    pub(crate) fn validate(&self, origin: &SourceUri) -> Result<(), UiDocError> {
        if self.touch_slop.to_bits() != Self::TOUCH_SLOP.to_bits() {
            return Err(bad_metric(
                "dual_ring_knob.touch_slop",
                self.touch_slop,
                "must be four logical pixels",
                origin,
            ));
        }
        for (field, value) in [
            ("dual_ring_knob.amount_lift", self.amount_lift),
            ("dual_ring_knob.mark_size", self.mark_size),
            ("dual_ring_knob.menu_gap", self.menu_gap),
            ("dual_ring_knob.menu_padding", self.menu_padding),
            ("dual_ring_knob.menu_title_padding", self.menu_title_padding),
            ("dual_ring_knob.pip_gap", self.pip_gap),
            ("dual_ring_knob.pip_lift", self.pip_lift),
        ] {
            check_non_negative(field, value, origin)?;
        }
        for (field, value) in [
            ("dual_ring_knob.drag_range", self.drag_range),
            ("dual_ring_knob.menu_item_height", self.menu_item_height),
            ("dual_ring_knob.menu_width", self.menu_width),
            ("dual_ring_knob.ring_width", self.ring_width),
        ] {
            check_positive(field, value, origin)?;
        }
        for (field, value) in [
            ("dual_ring_knob.inner_disc_ratio", self.inner_disc_ratio),
            ("dual_ring_knob.step", self.step),
            ("dual_ring_knob.wheel_step", self.wheel_step),
        ] {
            check_share(field, value, 0.0, origin)?;
        }
        check_text("dual_ring_knob.amount_text", self.amount_text, origin)?;
        check_text("dual_ring_knob.code_text", self.code_text, origin)?;
        check_text("dual_ring_knob.menu_text", self.menu_text, origin)?;
        check_text(
            "dual_ring_knob.menu_title_text",
            self.menu_title_text,
            origin,
        )?;
        check_box("dual_ring_knob.size", self.size, origin)?;
        check_box("dual_ring_knob.step_size", self.step_size, origin)
    }
}

/// What a bar of an amount and a mode adds to
/// [`SegmentedSkin`](super::controls::SegmentedSkin), which gives it the
/// frame and the colours of the selected mode.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize, kithara_derive::SkinWalk)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct RouteBarSkin {
    /// A mode that is not selected.
    pub mode_text: TextRoleSkin,
    /// The amount on the empty bar.
    pub value_text: TextRoleSkin,
    pub fill_color: ColorRole,
    /// The amount while it cannot change.
    pub idle_color: ColorRole,
    pub size: SizeSpec,
    /// On each side of the name of a mode.
    pub mode_padding: f32,
    /// One arrow key.
    pub step: f32,
    /// Between the amount and the end of the bar.
    pub value_inset: f32,
    /// One wheel tick.
    pub wheel_step: f32,
}

/// What a skin can restate of [`RouteBarSkin`].
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(default, deny_unknown_fields)]
#[non_exhaustive]
pub struct RouteBarPatch {
    pub fill_color: Option<ColorRole>,
    pub idle_color: Option<ColorRole>,
    pub mode_padding: Option<f32>,
    pub mode_text: Option<TextRoleSkin>,
    pub size: Option<SizeSpec>,
    pub step: Option<f32>,
    pub value_inset: Option<f32>,
    pub value_text: Option<TextRoleSkin>,
    pub wheel_step: Option<f32>,
}

impl RouteBarSkin {
    pub(crate) fn patch(&mut self, patch: RouteBarPatch) {
        super::patch::patch_field(&mut self.mode_text, patch.mode_text);
        super::patch::patch_field(&mut self.value_text, patch.value_text);
        super::patch::patch_field(&mut self.fill_color, patch.fill_color);
        super::patch::patch_field(&mut self.idle_color, patch.idle_color);
        super::patch::patch_field(&mut self.size, patch.size);
        super::patch::patch_field(&mut self.mode_padding, patch.mode_padding);
        super::patch::patch_field(&mut self.step, patch.step);
        super::patch::patch_field(&mut self.value_inset, patch.value_inset);
        super::patch::patch_field(&mut self.wheel_step, patch.wheel_step);
    }

    /// # Errors
    /// Returns [`UiDocError::BadSkinMetric`] for a metric that no bar can have.
    pub(crate) fn validate(&self, origin: &SourceUri) -> Result<(), UiDocError> {
        check_non_negative("route_bar.mode_padding", self.mode_padding, origin)?;
        check_non_negative("route_bar.value_inset", self.value_inset, origin)?;
        check_share("route_bar.step", self.step, 0.0, origin)?;
        check_share("route_bar.wheel_step", self.wheel_step, 0.0, origin)?;
        check_text("route_bar.mode_text", self.mode_text, origin)?;
        check_text("route_bar.value_text", self.value_text, origin)?;
        check_box("route_bar.size", self.size, origin)
    }
}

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
