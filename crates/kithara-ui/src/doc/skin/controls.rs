use serde::{Deserialize, Serialize};

pub use super::controls_secondary::*;
use super::{
    palette::ColorRole,
    primitives::{FaceSkin, FrameSkin, StateColors, TextRoleSkin, TickSkin, ToneColors},
};
use crate::{layout::FrameSides, module::text_roles, size::SizeSpec};

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize, kithara_derive::SkinWalk)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
#[skin(patch = KnobPatch)]
pub struct KnobSkin {
    pub body_border: ColorRole,
    pub body_fill: ColorRole,
    pub indicator_color: ColorRole,
    pub track_color: ColorRole,
    pub value_color: ColorRole,
    pub size: SizeSpec,
    pub label_text: TextRoleSkin,
    pub body_border_width: f32,
    pub body_ratio: f32,
    pub drag_range: f32,
    pub indicator_width: f32,
    pub label_gap: f32,
    pub label_height: f32,
    pub neutral_angle: f32,
    pub outer_inset: f32,
    pub start_angle: f32,
    pub sweep_angle: f32,
    pub track_alpha: f32,
    pub track_width: f32,
    pub wheel_step: f32,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize, kithara_derive::SkinWalk)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
#[skin(patch = CrossfaderPatch)]
pub struct CrossfaderSkin {
    pub arrow_color: ColorRole,
    pub rail_background: ColorRole,
    pub thumb_color: ColorRole,
    pub thumb_notch_color: ColorRole,
    pub rail_frame: FrameSkin,
    pub size: SizeSpec,
    pub label_text: TextRoleSkin,
    pub letter_text: TextRoleSkin,
    pub ticks: TickSkin,
    pub arrow_gap: f32,
    pub arrow_size: f32,
    pub label_gap: f32,
    pub padding_bottom: f32,
    pub padding_top: f32,
    pub padding_x: f32,
    pub rail_height: f32,
    pub thumb_height: f32,
    pub thumb_notch_height: f32,
    pub thumb_notch_width: f32,
    pub thumb_width: f32,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize, kithara_derive::SkinWalk)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
#[skin(patch = VuStereoPatch)]
pub struct VuStereoSkin {
    pub size: SizeSpec,
    pub carriage_width: f32,
    pub channel_l_y: f32,
    pub channel_r_y: f32,
    pub danger_threshold: f32,
    pub segment_gap: f32,
    pub segment_height: f32,
    pub segment_width: f32,
    pub warning_threshold: f32,
    pub segment_count: usize,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize, kithara_derive::SkinWalk)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
#[skin(patch = VuVerticalPatch)]
pub struct VuVerticalSkin {
    pub thumb_color: ColorRole,
    pub thumb_notch_color: ColorRole,
    pub size: SizeSpec,
    pub ticks: TickSkin,
    pub danger_threshold: f32,
    pub fader_width: f32,
    pub segment_gap: f32,
    pub segment_height: f32,
    pub segment_inset_x: f32,
    pub thumb_height: f32,
    pub thumb_notch_height: f32,
    pub thumb_notch_offset: f32,
    pub warning_threshold: f32,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize, kithara_derive::SkinWalk)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
#[skin(patch = VisPatch)]
pub struct VisSkin {
    pub icon_color: ColorRole,
    pub nav_frame: FrameSkin,
    pub size: SizeSpec,
    pub nav_fill: StateColors,
    pub nav_text: TextRoleSkin,
    pub footer_height: f32,
    pub footer_padding_x: f32,
    pub header_height: f32,
    pub icon_size: f32,
    pub index_padding_x: f32,
    pub name_padding_x: f32,
    pub nav_cell_size: f32,
    pub nav_padding_x: f32,
    pub nav_padding_y: f32,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize, kithara_derive::SkinWalk)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
#[skin(patch = PortalMapPatch)]
pub struct PortalMapSkin {
    pub arc_color: ColorRole,
    pub arc_selected_color: ColorRole,
    pub axis_color: ColorRole,
    pub background_color: ColorRole,
    pub master_color: ColorRole,
    pub target_color: ColorRole,
    pub tick_color: ColorRole,
    pub size: SizeSpec,
    pub label: TextRoleSkin,
    pub arc_height_scale: f32,
    pub arc_top_inset: f32,
    pub axis_inset_x: f32,
    pub axis_offset_bottom: f32,
    pub label_offset_x: f32,
    pub label_offset_y: f32,
    pub line_width: f32,
    pub marker_size: f32,
    pub selected_line_width: f32,
    pub tick_height: f32,
    pub tick_step: f32,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize, kithara_derive::SkinWalk)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
#[skin(patch = RangePatch)]
pub struct RangeSkin {
    pub rail_background: ColorRole,
    pub selection_color: ColorRole,
    pub thumb_color: ColorRole,
    pub size: SizeSpec,
    pub rail_height: f32,
    pub thumb_height: f32,
    pub thumb_width: f32,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize, kithara_derive::SkinWalk)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
#[skin(patch = TogglePatch)]
pub struct ToggleSkin {
    pub active: FaceSkin,
    pub idle: FaceSkin,
    pub active_frame: FrameSkin,
    pub inactive_frame: FrameSkin,
    pub size: SizeSpec,
    pub thumb_inset: f32,
    pub thumb_radius: f32,
    pub thumb_size: f32,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize, kithara_derive::SkinWalk)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
#[skin(patch = CheckboxPatch)]
pub struct CheckboxSkin {
    pub active: FaceSkin,
    pub idle: FaceSkin,
    pub active_frame: FrameSkin,
    pub inactive_frame: FrameSkin,
    pub size: SizeSpec,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize, kithara_derive::SkinWalk)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
#[skin(patch = ReadoutPatch)]
pub struct ReadoutSkin {
    pub frame: FrameSkin,
    pub size: SizeSpec,
    pub label: TextRoleSkin,
    pub value: TextRoleSkin,
    pub tones: ToneColors,
    pub padding_x: f32,
    pub padding_y: f32,
    pub spacing: f32,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize, kithara_derive::SkinWalk)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
#[skin(patch = ChipPatch)]
pub struct ChipSkin {
    /// What a pivot chip outlines itself with, whichever face it wears.
    pub pivot_border: ColorRole,
    pub active: FaceSkin,
    pub idle: FaceSkin,
    pub active_frame: FrameSkin,
    pub inactive_frame: FrameSkin,
    pub pivot_frame: FrameSkin,
    pub size: SizeSpec,
    pub deck_text: TextRoleSkin,
    pub pivot_family_text: TextRoleSkin,
    pub pivot_multiplier_text: TextRoleSkin,
    pub routing_text: TextRoleSkin,
    pub padding_x: f32,
    pub padding_y: f32,
    pub pivot_family_padding_x: f32,
    pub pivot_family_padding_y: f32,
    pub pivot_multiplier_padding_x: f32,
    pub pivot_multiplier_padding_y: f32,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize, kithara_derive::SkinWalk)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
#[skin(patch = ButtonPatch)]
pub struct ButtonSkin {
    /// What a button that is present but not asking to be read draws its
    /// word and its mark in.
    pub dim_text_color: ColorRole,
    /// A transport cell draws no border of its own; these sides say where the
    /// seam between neighbouring cells goes.
    pub transport_sides: FrameSides,
    pub frame: FrameSkin,
    pub primary_frame: FrameSkin,
    pub size: SizeSpec,
    pub fill: StateColors,
    pub primary_fill: StateColors,
    pub transport_fill: StateColors,
    pub primary_text: TextRoleSkin,
    pub text: TextRoleSkin,
    pub icon_gap: f32,
    pub icon_size: f32,
    pub micro_icon_size: f32,
    pub micro_size: f32,
    pub padding_x: f32,
    pub padding_y: f32,
    pub transport_icon_size: f32,
    pub primary_portion: u16,
    pub transport_portion: u16,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize, kithara_derive::SkinWalk)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
#[skin(patch = NavPatch)]
pub struct NavSkin {
    pub header_icon_color: ColorRole,
    pub idle_icon_color: ColorRole,
    pub idle_text_color: ColorRole,
    pub marker_color: ColorRole,
    /// What the row the reader is on paints behind itself, and the bar it
    /// carries on its edge.
    pub selected_fill: ColorRole,
    pub text: TextRoleSkin,
    pub header_height: f32,
    pub header_icon_size: f32,
    pub header_text_size: f32,
    /// The square the icon is centred in, ahead of the gap to the label.
    pub icon_box: f32,
    pub icon_gap: f32,
    pub icon_size: f32,
    pub item_height: f32,
    pub marker_width: f32,
    pub pad_y: f32,
    pub text_pad_x: f32,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize, kithara_derive::SkinWalk)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
#[skin(patch = TabLargePatch)]
pub struct TabLargeSkin {
    pub idle_text_color: ColorRole,
    pub underline_color: ColorRole,
    pub text: TextRoleSkin,
    pub height: f32,
    pub pad_x: f32,
    pub pad_y: f32,
    pub underline_width: f32,
}

macro_rules! define_text_skin {
    ($($(#[$attr:meta])* $field:ident => $role:ident),* $(,)?) => {
        #[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize, kithara_derive::SkinWalk)]
        #[serde(deny_unknown_fields)]
        #[non_exhaustive]
        pub struct TextSkin {
            pub deck_letter_active: ColorRole,
            pub size: SizeSpec,
            $(pub $field: TextRoleSkin,)*
        }

        /// What a skin may restate of [`TextSkin`].
        #[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Serialize)]
        #[serde(default, deny_unknown_fields)]
        #[non_exhaustive]
        pub struct TextPatch {
            pub deck_letter_active: Option<ColorRole>,
            pub size: Option<SizeSpec>,
            $(pub $field: Option<TextRoleSkin>,)*
        }

        impl TextSkin {

            /// Takes every field the patch restates, keeping the rest.
            pub(crate) fn patch(&mut self, patch: TextPatch) {
                if let Some(value) = patch.deck_letter_active {
                    self.deck_letter_active = value;
                }
                if let Some(value) = patch.size {
                    self.size = value;
                }
                $(if let Some(value) = patch.$field {
                    self.$field = value;
                })*
            }
        }
    };
}

text_roles!(define_text_skin);
