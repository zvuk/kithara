use super::{BindingRef, ContextMenu, ControlNode, Measure};
use crate::{ids::NodeId, size::SizeSpec};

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
            | Self::BipolarKnob { read, write, .. }
            | Self::DualRingKnob { read, write, .. }
            | Self::RouteBar { read, write, .. }
            | Self::VuStereo { read, write, .. }
            | Self::VuVertical { read, write, .. } => (read.as_ref(), write.as_ref()),
            Self::PortalMap { read, .. } => (read.as_ref(), None),
        }
    }

    /// Id of a leaf control that expands and validates as a single painted node.
    ///
    /// Structural hosts (row, column, stage, slot, ...) return `None`; the expand
    /// and validate walks match those hosts on their own arms.
    pub(crate) const fn leaf_id(&self) -> Option<&NodeId> {
        match self {
            Self::DeckSummary { id, .. }
            | Self::Brand { id, .. }
            | Self::Spacer { id, .. }
            | Self::Meter { id, .. }
            | Self::Divider { id, .. }
            | Self::PresetSelector { id, .. }
            | Self::SettingsButton { id, .. }
            | Self::WindowDrag { id, .. }
            | Self::TitleBar { id, .. }
            | Self::WindowControls { id, .. }
            | Self::Text { id, .. }
            | Self::Glyph { id, .. }
            | Self::NavItem { id, .. }
            | Self::TabLarge { id, .. }
            | Self::Button { id, .. }
            | Self::Bpm { id, .. }
            | Self::Time { id, .. }
            | Self::Scalar { id, .. }
            | Self::Crossfader { id, .. }
            | Self::Fader { id, .. }
            | Self::Wave { id, .. }
            | Self::Vis { id, .. }
            | Self::Lottie { id, .. }
            | Self::Sprite { id, .. }
            | Self::Shader { id, .. }
            | Self::Custom { id, .. }
            | Self::PortalMap { id, .. }
            | Self::Range { id, .. }
            | Self::Table { id, .. }
            | Self::Search { id, .. }
            | Self::Tree { id, .. }
            | Self::ContextBar { id, .. }
            | Self::Toggle { id, .. }
            | Self::Checkbox { id, .. }
            | Self::Segmented { id, .. }
            | Self::Select { id, .. }
            | Self::StatusDot { id, .. }
            | Self::Swatch { id, .. }
            | Self::DeckTag { id, .. }
            | Self::Cell { id, .. }
            | Self::Readout { id, .. }
            | Self::Chip { id, .. }
            | Self::Knob { id, .. }
            | Self::BipolarKnob { id, .. }
            | Self::DualRingKnob { id, .. }
            | Self::RouteBar { id, .. }
            | Self::VuStereo { id, .. }
            | Self::VuVertical { id, .. } => Some(id),
            Self::Row { .. }
            | Self::Column { .. }
            | Self::Reveal { .. }
            | Self::Include { .. }
            | Self::Adaptive { .. }
            | Self::Optional { .. }
            | Self::Popover { .. }
            | Self::Modal { .. }
            | Self::Pressable { .. }
            | Self::Scroll { .. }
            | Self::Object { .. }
            | Self::Stage { .. }
            | Self::Placed { .. }
            | Self::Slot { .. } => None,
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
            | Self::BipolarKnob { size, .. }
            | Self::DualRingKnob { size, .. }
            | Self::RouteBar { size, .. }
            | Self::VuStereo { size, .. }
            | Self::VuVertical { size, .. } => size.as_ref(),
        }
    }

    pub(crate) const fn context(&self) -> Option<&ContextMenu> {
        match self {
            Self::Row { context, .. }
            | Self::Column { context, .. }
            | Self::Pressable { context, .. }
            | Self::Crossfader { context, .. }
            | Self::Knob { context, .. } => context.as_ref(),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use kithara_test_utils::kithara;

    use super::ControlNode;
    use crate::ids::NodeId;

    #[kithara::test]
    fn leaf_id_names_painted_controls_only() {
        let spacer = ControlNode::Spacer {
            id: NodeId("gap".into()),
            size: None,
            read: None,
            write: None,
        };
        assert_eq!(spacer.leaf_id().map(|id| id.0.as_str()), Some("gap"));

        let stage = ControlNode::Stage {
            id: NodeId("scene".into()),
            size: None,
            children: Vec::new(),
        };
        assert!(stage.leaf_id().is_none());
    }
}
