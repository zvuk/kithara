use serde::{Deserialize, Serialize};

use super::{
    palette::ColorRole,
    primitives::{FrameSkin, TextRoleSkin, ToneColors},
};
use crate::size::SizeSpec;

/// Menu icon sizes. Row geometry lives in the markup and menu typography in [`TextSkin`].
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize, kithara_derive::SkinWalk)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
#[skin(patch = MenuPatch)]
pub struct MenuSkin {
    pub icon_color: ColorRole,
    pub burger_icon_size: f32,
    pub cell_icon_size: f32,
    pub icon_size: f32,
    pub small_icon_size: f32,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize, kithara_derive::SkinWalk)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
#[skin(patch = SegmentedPatch)]
pub struct SegmentedSkin {
    pub active_background: ColorRole,
    pub active_text: ColorRole,
    pub background: ColorRole,
    pub frame: FrameSkin,
    pub size: SizeSpec,
    pub text: TextRoleSkin,
    pub padding_x: f32,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize, kithara_derive::SkinWalk)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
#[skin(patch = SelectPatch)]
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

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize, kithara_derive::SkinWalk)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
#[skin(patch = StatusDotPatch)]
pub struct StatusDotSkin {
    pub size: SizeSpec,
    pub text: TextRoleSkin,
    pub tones: ToneColors,
    pub dot_size: f32,
    pub gap: f32,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize, kithara_derive::SkinWalk)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
#[skin(patch = SwatchPatch)]
pub struct SwatchSkin {
    pub frame: FrameSkin,
    pub size: SizeSpec,
    pub hex: TextRoleSkin,
    pub label: TextRoleSkin,
    pub box_height: f32,
    pub box_label_gap: f32,
    pub label_hex_gap: f32,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize, kithara_derive::SkinWalk)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
#[skin(patch = CellPatch)]
pub struct CellSkin {
    pub background: ColorRole,
    pub frame: FrameSkin,
    pub highlighted_frame: FrameSkin,
    pub size: SizeSpec,
    pub label_gap: f32,
    pub label_height: f32,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize, kithara_derive::SkinWalk)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
#[skin(patch = FaderPatch)]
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
