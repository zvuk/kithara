use super::{BindingRef, ControlNode, Measure};
use crate::size::SizeSpec;

impl ControlNode {
    pub(crate) const fn bindings(&self) -> (Option<&BindingRef>, Option<&BindingRef>) {
        match self {
            Self::Row { write, .. } | Self::Column { write, .. } => (None, write.as_ref()),
            Self::Adaptive {
                measure: Measure::Read(measure),
                ..
            } => (Some(measure), None),
            Self::Optional { hidden, .. } => (Some(hidden), None),
            Self::Slot { select, .. } => (select.as_ref(), None),
            Self::Popover { open, .. } => (Some(open), None),
            Self::Modal { open, close, .. } => (Some(open), Some(close)),
            Self::Pressable { press, .. } => (None, Some(press)),
            Self::Adaptive { .. }
            | Self::Include { .. }
            | Self::Object { .. }
            | Self::Reveal { .. }
            | Self::Scroll { .. }
            | Self::Stage { .. }
            | Self::WindowDrag { .. }
            | Self::TitleBar { .. }
            | Self::WindowControls { .. }
            | Self::Swatch { .. }
            | Self::DeckTag { .. }
            | Self::Custom { .. }
            | Self::Shader { .. } => (None, None),
            Self::Placed { read, write, .. }
            | Self::DeckSummary { read, write, .. }
            | Self::Brand { read, write, .. }
            | Self::Spacer { read, write, .. }
            | Self::Meter { read, write, .. }
            | Self::Divider { read, write, .. }
            | Self::PresetSelector { read, write, .. }
            | Self::SettingsButton { read, write, .. }
            | Self::Text { read, write, .. }
            | Self::Glyph { read, write, .. }
            | Self::NavItem { read, write, .. }
            | Self::TabLarge { read, write, .. }
            | Self::Button { read, write, .. }
            | Self::Bpm { read, write, .. }
            | Self::Time { read, write, .. }
            | Self::Scalar { read, write, .. }
            | Self::Crossfader { read, write, .. }
            | Self::Fader { read, write, .. }
            | Self::Wave { read, write, .. }
            | Self::Vis { read, write, .. }
            | Self::Lottie { read, write, .. }
            | Self::Sprite { read, write, .. }
            | Self::Range { read, write, .. }
            | Self::Table { read, write, .. }
            | Self::Search { read, write, .. }
            | Self::Tree { read, write, .. }
            | Self::ContextBar { read, write, .. }
            | Self::Toggle { read, write, .. }
            | Self::Checkbox { read, write, .. }
            | Self::Segmented { read, write, .. }
            | Self::Select { read, write, .. }
            | Self::StatusDot { read, write, .. }
            | Self::Cell { read, write, .. }
            | Self::Readout { read, write, .. }
            | Self::Chip { read, write, .. }
            | Self::Knob { read, write, .. }
            | Self::VuStereo { read, write, .. }
            | Self::VuVertical { read, write, .. } => (read.as_ref(), write.as_ref()),
            Self::PortalMap { read, .. } => (read.as_ref(), None),
        }
    }

    pub(crate) const fn size(&self) -> Option<&SizeSpec> {
        match self {
            Self::Include { .. }
            | Self::Object { .. }
            | Self::Optional { .. }
            | Self::Placed { .. }
            | Self::Popover { .. }
            | Self::Modal { .. }
            | Self::Pressable { .. }
            | Self::Reveal { .. } => None,
            Self::Adaptive { size, .. }
            | Self::Scroll { size, .. }
            | Self::Row { size, .. }
            | Self::Column { size, .. }
            | Self::Stage { size, .. }
            | Self::Slot { size, .. }
            | Self::DeckSummary { size, .. }
            | Self::Brand { size, .. }
            | Self::Spacer { size, .. }
            | Self::Meter { size, .. }
            | Self::Divider { size, .. }
            | Self::PresetSelector { size, .. }
            | Self::SettingsButton { size, .. }
            | Self::WindowDrag { size, .. }
            | Self::TitleBar { size, .. }
            | Self::WindowControls { size, .. }
            | Self::Text { size, .. }
            | Self::Glyph { size, .. }
            | Self::NavItem { size, .. }
            | Self::TabLarge { size, .. }
            | Self::Button { size, .. }
            | Self::Bpm { size, .. }
            | Self::Time { size, .. }
            | Self::Scalar { size, .. }
            | Self::Crossfader { size, .. }
            | Self::Fader { size, .. }
            | Self::Wave { size, .. }
            | Self::Lottie { size, .. }
            | Self::Vis { size, .. }
            | Self::Sprite { size, .. }
            | Self::Shader { size, .. }
            | Self::Custom { size, .. }
            | Self::PortalMap { size, .. }
            | Self::Range { size, .. }
            | Self::Table { size, .. }
            | Self::Search { size, .. }
            | Self::Tree { size, .. }
            | Self::ContextBar { size, .. }
            | Self::Toggle { size, .. }
            | Self::Checkbox { size, .. }
            | Self::Segmented { size, .. }
            | Self::Select { size, .. }
            | Self::StatusDot { size, .. }
            | Self::Swatch { size, .. }
            | Self::DeckTag { size, .. }
            | Self::Cell { size, .. }
            | Self::Readout { size, .. }
            | Self::Chip { size, .. }
            | Self::Knob { size, .. }
            | Self::VuStereo { size, .. }
            | Self::VuVertical { size, .. } => size.as_ref(),
        }
    }
}
