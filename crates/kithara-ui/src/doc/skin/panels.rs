use serde::{Deserialize, Serialize};

use super::{
    palette::ColorRole,
    primitives::{FrameSkin, ShadowSkin, StateColors, TextRoleSkin},
};
use crate::size::SizeSpec;

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize, kithara_derive::SkinWalk)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct WaveSkin {
    pub background: ColorRole,
    pub band_high_color: ColorRole,
    pub band_low_color: ColorRole,
    pub band_mid_color: ColorRole,
    pub band_low_mid_color: ColorRole,
    pub band_high_mid_color: ColorRole,
    /// Extent cached ahead of the playhead; the played part takes the accent.
    pub cache_strip_color: ColorRole,
    /// Rails and boundaries of a range the analysis has not covered.
    pub coverage_edge_color: ColorRole,
    /// The covered baseline and the stubs standing in for missing columns.
    pub coverage_mark_color: ColorRole,
    pub cue_badge_background: ColorRole,
    pub grid_color: ColorRole,
    pub label_color: ColorRole,
    pub played_color: ColorRole,
    pub trough_color: ColorRole,
    pub frame: FrameSkin,
    /// `WaveStyle::Default`.
    pub default_size: SizeSpec,
    /// `WaveStyle::Micro`.
    pub micro_size: SizeSpec,
    /// `WaveStyle::Hero`.
    pub size: SizeSpec,
    pub cue_badge_text: TextRoleSkin,
    pub overlay: WaveOverlaySkin,
    pub bar_gap: f32,
    /// Width of every band bar; bands nest by level, not by width.
    pub bar_width: f32,
    pub cache_strip_alpha: f32,
    pub cache_strip_height: f32,
    pub content_inset: f32,
    pub coverage_baseline_alpha: f32,
    /// Height of the covered baseline and width of a region boundary.
    pub coverage_hairline: f32,
    pub coverage_rail_height: f32,
    pub coverage_stub_alpha: f32,
    pub coverage_stub_height: f32,
    pub cue_badge_size: f32,
    pub cue_line_width: f32,
    pub downbeat_alpha: f32,
    pub grid_alpha: f32,
    pub grid_width: f32,
    pub loop_bound_width: f32,
    pub loop_fill_alpha: f32,
    /// Overview strips dim harder than the hero wave.
    pub overview_played_alpha: f32,
    pub played_alpha: f32,
    pub playhead_marker_height: f32,
    pub playhead_marker_width: f32,
    pub playhead_width: f32,
}

/// What a skin may restate of [`WaveSkin`].
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(default, deny_unknown_fields)]
#[non_exhaustive]
pub struct WavePatch {
    pub background: Option<ColorRole>,
    pub band_high_color: Option<ColorRole>,
    pub band_low_color: Option<ColorRole>,
    pub band_mid_color: Option<ColorRole>,
    pub band_low_mid_color: Option<ColorRole>,
    pub band_high_mid_color: Option<ColorRole>,
    pub bar_gap: Option<f32>,
    pub bar_width: Option<f32>,
    pub cache_strip_alpha: Option<f32>,
    pub cache_strip_color: Option<ColorRole>,
    pub cache_strip_height: Option<f32>,
    pub content_inset: Option<f32>,
    pub coverage_baseline_alpha: Option<f32>,
    pub coverage_edge_color: Option<ColorRole>,
    pub coverage_hairline: Option<f32>,
    pub coverage_mark_color: Option<ColorRole>,
    pub coverage_rail_height: Option<f32>,
    pub coverage_stub_alpha: Option<f32>,
    pub coverage_stub_height: Option<f32>,
    pub cue_badge_background: Option<ColorRole>,
    pub cue_badge_size: Option<f32>,
    pub cue_badge_text: Option<TextRoleSkin>,
    pub cue_line_width: Option<f32>,
    pub default_size: Option<SizeSpec>,
    pub downbeat_alpha: Option<f32>,
    pub frame: Option<FrameSkin>,
    pub grid_alpha: Option<f32>,
    pub grid_color: Option<ColorRole>,
    pub grid_width: Option<f32>,
    pub label_color: Option<ColorRole>,
    pub loop_bound_width: Option<f32>,
    pub loop_fill_alpha: Option<f32>,
    pub micro_size: Option<SizeSpec>,
    pub overlay: Option<WaveOverlaySkin>,
    pub overview_played_alpha: Option<f32>,
    pub played_alpha: Option<f32>,
    pub played_color: Option<ColorRole>,
    pub playhead_marker_height: Option<f32>,
    pub playhead_marker_width: Option<f32>,
    pub playhead_width: Option<f32>,
    pub size: Option<SizeSpec>,
    pub trough_color: Option<ColorRole>,
}

impl WaveSkin {
    /// Takes every field the patch restates, keeping the rest.
    pub(crate) fn patch(&mut self, patch: WavePatch) {
        super::patch::patch_field(&mut self.background, patch.background);
        super::patch::patch_field(&mut self.band_low_color, patch.band_low_color);
        super::patch::patch_field(&mut self.band_mid_color, patch.band_mid_color);
        super::patch::patch_field(&mut self.band_low_mid_color, patch.band_low_mid_color);
        super::patch::patch_field(&mut self.band_high_mid_color, patch.band_high_mid_color);
        super::patch::patch_field(&mut self.band_high_color, patch.band_high_color);
        super::patch::patch_field(&mut self.trough_color, patch.trough_color);
        super::patch::patch_field(&mut self.grid_color, patch.grid_color);
        super::patch::patch_field(&mut self.label_color, patch.label_color);
        super::patch::patch_field(&mut self.played_color, patch.played_color);
        super::patch::patch_field(&mut self.cache_strip_color, patch.cache_strip_color);
        super::patch::patch_field(&mut self.coverage_edge_color, patch.coverage_edge_color);
        super::patch::patch_field(&mut self.coverage_mark_color, patch.coverage_mark_color);
        super::patch::patch_field(&mut self.cue_badge_background, patch.cue_badge_background);
        super::patch::patch_field(&mut self.cue_badge_text, patch.cue_badge_text);
        super::patch::patch_field(&mut self.frame, patch.frame);
        super::patch::patch_field(&mut self.default_size, patch.default_size);
        super::patch::patch_field(&mut self.micro_size, patch.micro_size);
        super::patch::patch_field(&mut self.size, patch.size);
        super::patch::patch_field(&mut self.overlay, patch.overlay);
        super::patch::patch_field(&mut self.bar_gap, patch.bar_gap);
        super::patch::patch_field(&mut self.bar_width, patch.bar_width);
        super::patch::patch_field(&mut self.cache_strip_alpha, patch.cache_strip_alpha);
        super::patch::patch_field(&mut self.cache_strip_height, patch.cache_strip_height);
        super::patch::patch_field(&mut self.content_inset, patch.content_inset);
        super::patch::patch_field(
            &mut self.coverage_baseline_alpha,
            patch.coverage_baseline_alpha,
        );
        super::patch::patch_field(&mut self.coverage_hairline, patch.coverage_hairline);
        super::patch::patch_field(&mut self.coverage_rail_height, patch.coverage_rail_height);
        super::patch::patch_field(&mut self.coverage_stub_alpha, patch.coverage_stub_alpha);
        super::patch::patch_field(&mut self.coverage_stub_height, patch.coverage_stub_height);
        super::patch::patch_field(&mut self.cue_badge_size, patch.cue_badge_size);
        super::patch::patch_field(&mut self.cue_line_width, patch.cue_line_width);
        super::patch::patch_field(&mut self.downbeat_alpha, patch.downbeat_alpha);
        super::patch::patch_field(&mut self.grid_alpha, patch.grid_alpha);
        super::patch::patch_field(&mut self.grid_width, patch.grid_width);
        super::patch::patch_field(&mut self.loop_bound_width, patch.loop_bound_width);
        super::patch::patch_field(&mut self.loop_fill_alpha, patch.loop_fill_alpha);
        super::patch::patch_field(&mut self.overview_played_alpha, patch.overview_played_alpha);
        super::patch::patch_field(&mut self.played_alpha, patch.played_alpha);
        super::patch::patch_field(
            &mut self.playhead_marker_height,
            patch.playhead_marker_height,
        );
        super::patch::patch_field(&mut self.playhead_marker_width, patch.playhead_marker_width);
        super::patch::patch_field(&mut self.playhead_width, patch.playhead_width);
    }
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize, kithara_derive::SkinWalk)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct WaveOverlaySkin {
    pub art_background: ColorRole,
    pub background: ColorRole,
    pub badge_background: ColorRole,
    pub bpm_color: ColorRole,
    pub key_color: ColorRole,
    pub readout_background: ColorRole,
    pub remain_color: ColorRole,
    pub art_frame: FrameSkin,
    pub badge_frame: FrameSkin,
    pub readout_frame: FrameSkin,
    pub art_label: TextRoleSkin,
    pub artist: TextRoleSkin,
    pub badge_text: TextRoleSkin,
    pub readout_label: TextRoleSkin,
    pub readout_value: TextRoleSkin,
    pub title: TextRoleSkin,
    pub art_size: f32,
    pub background_alpha: f32,
    pub badge_size: f32,
    pub bpm_width: f32,
    pub gap: f32,
    pub height: f32,
    pub key_width: f32,
    pub padding_x: f32,
    pub padding_y: f32,
    pub readout_gap: f32,
    pub readout_height: f32,
    pub readout_padding_x: f32,
    pub readout_padding_y: f32,
    pub remain_width: f32,
    pub summary_gap: f32,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize, kithara_derive::SkinWalk)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
#[skin(patch = DeckPatch)]
pub struct DeckSkin {
    pub clock_background: ColorRole,
    pub panel_color: ColorRole,
    pub bpm_size: SizeSpec,
    pub summary_size: SizeSpec,
    pub time_size: SizeSpec,
    pub artist: TextRoleSkin,
    pub bpm_text: TextRoleSkin,
    pub micro_source: TextRoleSkin,
    pub micro_title: TextRoleSkin,
    pub readout_label: TextRoleSkin,
    pub time_text: TextRoleSkin,
    pub title: TextRoleSkin,
    pub micro_summary_gap: f32,
    pub readout_gap: f32,
    pub summary_padding_x: f32,
    pub summary_padding_y: f32,
    pub time_padding_x: f32,
    pub time_padding_y: f32,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize, kithara_derive::SkinWalk)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
#[skin(patch = GlobalBarPatch)]
pub struct GlobalBarSkin {
    pub chip_active_text_color: ColorRole,
    pub panel_fill: ColorRole,
    pub selector_fill: ColorRole,
    pub settings_icon_color: ColorRole,
    pub chip_frame: FrameSkin,
    pub selector_frame: FrameSkin,
    pub settings_frame: FrameSkin,
    pub brand_size: SizeSpec,
    pub preset_size: SizeSpec,
    pub settings_size: SizeSpec,
    pub spacer_size: SizeSpec,
    pub chip_active_fill: StateColors,
    /// What a preset chip fills with when it is not the one in use, and
    /// when it is.
    pub chip_fill: StateColors,
    pub settings_fill: StateColors,
    pub brand_text: TextRoleSkin,
    pub chip_text: TextRoleSkin,
    pub brand_gap: f32,
    pub brand_padding_x: f32,
    pub brand_padding_y: f32,
    pub brand_width: f32,
    pub chip_gap: f32,
    pub chip_padding_x: f32,
    pub chip_padding_y: f32,
    pub gear_size: f32,
    pub height: f32,
    pub selector_padding_x: f32,
    pub selector_padding_y: f32,
    pub selector_width: f32,
    pub settings_padding: f32,
}

/// Horizontal fill bar reporting one scalar, as the design's CPU cell draws it:
/// an inset track with a hairline frame, filled from the left.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize, kithara_derive::SkinWalk)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
#[skin(patch = MeterPatch)]
pub struct MeterSkin {
    pub background: ColorRole,
    pub fill: ColorRole,
    pub frame: FrameSkin,
    pub size: SizeSpec,
}

/// Hairline between adjacent cells or control sections.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize, kithara_derive::SkinWalk)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
#[skin(patch = DividerPatch)]
pub struct DividerSkin {
    pub color: ColorRole,
    pub width: f32,
}

/// The label the pointer carries while it drags an item.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize, kithara_derive::SkinWalk)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
#[skin(patch = DragPatch)]
pub struct DragSkin {
    pub background: ColorRole,
    pub frame: FrameSkin,
    pub text: TextRoleSkin,
    pub height: f32,
    pub pad_x: f32,
    pub width: f32,
}

/// Pop-over chrome; the frame and the cap draw outward of the content column.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize, kithara_derive::SkinWalk)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
#[skin(patch = PopPatch)]
pub struct PopSkin {
    pub background: ColorRole,
    pub cap_color: ColorRole,
    pub frame: FrameSkin,
    pub shadow: ShadowSkin,
    pub cap_height: f32,
}

/// A modal: the scrim over the whole window and the chrome of the surface
/// centred on it. Its corner ticks are the module chrome's.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize, kithara_derive::SkinWalk)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
#[skin(patch = ModalPatch)]
pub struct ModalSkin {
    pub background: ColorRole,
    pub scrim: ColorRole,
    pub frame: FrameSkin,
    pub shadow: ShadowSkin,
    pub scrim_alpha: f32,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize, kithara_derive::SkinWalk)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
#[skin(patch = TelemetryPatch)]
pub struct TelemetrySkin {
    pub inset_color: ColorRole,
    pub frame: FrameSkin,
    pub size: SizeSpec,
    pub text: TextRoleSkin,
    pub padding_x: f32,
    pub padding_y: f32,
    pub percent_scale: f64,
    pub percent_precision: usize,
    pub percent_width: usize,
    pub scalar_precision: usize,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize, kithara_derive::SkinWalk)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
#[skin(patch = TreePatch)]
pub struct TreeSkin {
    pub chevron_color: ColorRole,
    pub context_background: ColorRole,
    pub context_divider: ColorRole,
    pub context_icon_color: ColorRole,
    pub panel_background: ColorRole,
    pub row_hovered_fill: ColorRole,
    pub row_idle_text_color: ColorRole,
    pub row_marker_color: ColorRole,
    pub row_muted_text_color: ColorRole,
    /// What a row lays down behind itself, and the bar it carries on its
    /// edge while it is the row in use. A row nobody is on lays nothing.
    pub row_selected_fill: ColorRole,
    pub row_text_color: ColorRole,
    pub scope_background: ColorRole,
    pub scope_chevron_color: ColorRole,
    pub scope_menu_background: ColorRole,
    pub scope_menu_text: ColorRole,
    pub scope_selected_background: ColorRole,
    pub scope_selected_text: ColorRole,
    pub scope_text_color: ColorRole,
    pub scrollbar_background: ColorRole,
    pub scroller_color: ColorRole,
    pub search_background: ColorRole,
    pub search_caret_color: ColorRole,
    pub search_divider: ColorRole,
    pub search_icon_color: ColorRole,
    pub search_placeholder_color: ColorRole,
    pub search_selection_fill: ColorRole,
    pub scope_frame: FrameSkin,
    pub scope_menu_frame: FrameSkin,
    pub size: SizeSpec,
    pub context_text: TextRoleSkin,
    pub count_text: TextRoleSkin,
    pub label_text: TextRoleSkin,
    pub scope_text: TextRoleSkin,
    pub search_text: TextRoleSkin,
    pub chevron_size: f32,
    pub chevron_width: f32,
    pub content_gap: f32,
    pub context_divider_width: f32,
    pub context_gap: f32,
    pub context_height: f32,
    pub context_icon_size: f32,
    pub context_padding_x: f32,
    pub icon_size: f32,
    pub indent_base: f32,
    pub indent_step: f32,
    pub marker_width: f32,
    pub panel_padding_bottom: f32,
    pub panel_padding_top: f32,
    pub row_height: f32,
    pub row_padding_right: f32,
    pub scope_chevron_size: f32,
    pub scope_gap: f32,
    pub scope_item_height: f32,
    pub scope_padding_x: f32,
    pub scrollbar_margin: f32,
    pub scrollbar_width: f32,
    pub search_height: f32,
    pub search_icon_size: f32,
    pub search_icon_width: f32,
    pub search_padding_x: f32,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize, kithara_derive::SkinWalk)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct TableSkin {
    pub badge_fill: ColorRole,
    /// The handle a resizable column shows at its border in the header.
    pub divider_color: ColorRole,
    pub footer_fill: ColorRole,
    /// The ground the grid, the header strip and the footer strip lay down
    /// before any row is drawn.
    pub grid_color: ColorRole,
    pub header_fill: ColorRole,
    pub meter_bar_background: ColorRole,
    pub meter_bar_fill: ColorRole,
    pub row_selected_fill: ColorRole,
    pub scrollbar_background: ColorRole,
    pub scroller_color: ColorRole,
    /// An active badge letter, filled with `badge_fill`.
    pub badge_frame: FrameSkin,
    /// An idle badge letter, drawn unfilled.
    pub idle_badge_frame: FrameSkin,
    pub row_frame: FrameSkin,
    pub size: SizeSpec,
    pub row_fill: StateColors,
    pub badge_text: TextRoleSkin,
    pub idle_badge_text: TextRoleSkin,
    pub footer_text: TextRoleSkin,
    pub header_text: TextRoleSkin,
    pub index_text: TextRoleSkin,
    pub meter_text: TextRoleSkin,
    pub metric_text: TextRoleSkin,
    pub mono_text: TextRoleSkin,
    pub primary_text: TextRoleSkin,
    pub secondary_text: TextRoleSkin,
    pub time_text: TextRoleSkin,
    pub transition_text: TextRoleSkin,
    pub badge_height: f32,
    pub badge_width: f32,
    pub cell_padding_x: f32,
    pub divider_hit_width: f32,
    pub divider_width: f32,
    pub footer_height: f32,
    pub footer_padding_x: f32,
    pub grid_gap: f32,
    pub header_height: f32,
    pub meter_bar_gap: f32,
    pub meter_bar_height: f32,
    pub meter_bar_width: f32,
    pub min_column_width: f32,
    pub row_height: f32,
    pub scrollbar_margin: f32,
    pub scrollbar_width: f32,
}

/// What a skin may restate of [`TableSkin`].
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(default, deny_unknown_fields)]
#[non_exhaustive]
pub struct TablePatch {
    pub badge_fill: Option<ColorRole>,
    pub divider_color: Option<ColorRole>,
    pub badge_frame: Option<FrameSkin>,
    pub badge_height: Option<f32>,
    pub badge_text: Option<TextRoleSkin>,
    pub badge_width: Option<f32>,
    pub cell_padding_x: Option<f32>,
    pub divider_hit_width: Option<f32>,
    pub divider_width: Option<f32>,
    pub footer_fill: Option<ColorRole>,
    pub footer_height: Option<f32>,
    pub footer_padding_x: Option<f32>,
    pub footer_text: Option<TextRoleSkin>,
    pub grid_color: Option<ColorRole>,
    pub grid_gap: Option<f32>,
    pub header_fill: Option<ColorRole>,
    pub header_height: Option<f32>,
    pub header_text: Option<TextRoleSkin>,
    pub idle_badge_frame: Option<FrameSkin>,
    pub idle_badge_text: Option<TextRoleSkin>,
    pub index_text: Option<TextRoleSkin>,
    pub meter_bar_background: Option<ColorRole>,
    pub meter_bar_fill: Option<ColorRole>,
    pub meter_bar_gap: Option<f32>,
    pub meter_bar_height: Option<f32>,
    pub meter_bar_width: Option<f32>,
    pub meter_text: Option<TextRoleSkin>,
    pub metric_text: Option<TextRoleSkin>,
    pub min_column_width: Option<f32>,
    pub mono_text: Option<TextRoleSkin>,
    pub primary_text: Option<TextRoleSkin>,
    pub row_fill: Option<StateColors>,
    pub row_frame: Option<FrameSkin>,
    pub row_height: Option<f32>,
    pub row_selected_fill: Option<ColorRole>,
    pub scrollbar_background: Option<ColorRole>,
    pub scrollbar_margin: Option<f32>,
    pub scrollbar_width: Option<f32>,
    pub scroller_color: Option<ColorRole>,
    pub secondary_text: Option<TextRoleSkin>,
    pub size: Option<SizeSpec>,
    pub time_text: Option<TextRoleSkin>,
    pub transition_text: Option<TextRoleSkin>,
}

impl TableSkin {
    /// Takes every field the patch restates, keeping the rest.
    pub(crate) fn patch(&mut self, patch: TablePatch) {
        super::patch::patch_field(&mut self.grid_color, patch.grid_color);
        super::patch::patch_field(&mut self.header_fill, patch.header_fill);
        super::patch::patch_field(&mut self.footer_fill, patch.footer_fill);
        super::patch::patch_field(&mut self.badge_fill, patch.badge_fill);
        super::patch::patch_field(&mut self.divider_color, patch.divider_color);
        super::patch::patch_field(&mut self.meter_bar_fill, patch.meter_bar_fill);
        super::patch::patch_field(&mut self.row_fill, patch.row_fill);
        super::patch::patch_field(&mut self.row_selected_fill, patch.row_selected_fill);
        super::patch::patch_field(&mut self.meter_bar_background, patch.meter_bar_background);
        super::patch::patch_field(&mut self.scrollbar_background, patch.scrollbar_background);
        super::patch::patch_field(&mut self.scroller_color, patch.scroller_color);
        super::patch::patch_field(&mut self.secondary_text, patch.secondary_text);
        super::patch::patch_field(&mut self.metric_text, patch.metric_text);
        super::patch::patch_field(&mut self.badge_text, patch.badge_text);
        super::patch::patch_field(&mut self.idle_badge_text, patch.idle_badge_text);
        super::patch::patch_field(&mut self.meter_text, patch.meter_text);
        super::patch::patch_field(&mut self.footer_text, patch.footer_text);
        super::patch::patch_field(&mut self.header_text, patch.header_text);
        super::patch::patch_field(&mut self.index_text, patch.index_text);
        super::patch::patch_field(&mut self.mono_text, patch.mono_text);
        super::patch::patch_field(&mut self.time_text, patch.time_text);
        super::patch::patch_field(&mut self.primary_text, patch.primary_text);
        super::patch::patch_field(&mut self.transition_text, patch.transition_text);
        super::patch::patch_field(&mut self.badge_frame, patch.badge_frame);
        super::patch::patch_field(&mut self.idle_badge_frame, patch.idle_badge_frame);
        super::patch::patch_field(&mut self.row_frame, patch.row_frame);
        super::patch::patch_field(&mut self.size, patch.size);
        super::patch::patch_field(&mut self.cell_padding_x, patch.cell_padding_x);
        super::patch::patch_field(&mut self.badge_height, patch.badge_height);
        super::patch::patch_field(&mut self.badge_width, patch.badge_width);
        super::patch::patch_field(&mut self.divider_hit_width, patch.divider_hit_width);
        super::patch::patch_field(&mut self.divider_width, patch.divider_width);
        super::patch::patch_field(&mut self.meter_bar_gap, patch.meter_bar_gap);
        super::patch::patch_field(&mut self.meter_bar_height, patch.meter_bar_height);
        super::patch::patch_field(&mut self.meter_bar_width, patch.meter_bar_width);
        super::patch::patch_field(&mut self.footer_height, patch.footer_height);
        super::patch::patch_field(&mut self.footer_padding_x, patch.footer_padding_x);
        super::patch::patch_field(&mut self.grid_gap, patch.grid_gap);
        super::patch::patch_field(&mut self.header_height, patch.header_height);
        super::patch::patch_field(&mut self.min_column_width, patch.min_column_width);
        super::patch::patch_field(&mut self.row_height, patch.row_height);
        super::patch::patch_field(&mut self.scrollbar_margin, patch.scrollbar_margin);
        super::patch::patch_field(&mut self.scrollbar_width, patch.scrollbar_width);
    }
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize, kithara_derive::SkinWalk)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
#[skin(patch = LayoutPreviewPatch)]
pub struct LayoutPreviewSkin {
    pub height: f32,
    pub line_width: f32,
    pub module_inset: f32,
}
