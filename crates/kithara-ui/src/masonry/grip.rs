use crate::{
    hosts::controls::grip::{IndexPress, Span},
    interact::recognizers::Edge,
    render::ScalarRange,
};

impl Span {
    /// The same drag measured against the interval the control now draws.
    pub(crate) const fn at(self, value: ScalarRange) -> Self {
        Self { value, ..self }
    }

    /// The interval that results from moving one of its ends.
    ///
    /// Leaves the other end unchanged and unordered. Snapping and minimum gaps
    /// belong to the host; clamping here would fight incoming values.
    pub(crate) const fn moved(self, edge: Edge, value: f32) -> ScalarRange {
        match edge {
            Edge::Min => ScalarRange {
                min: value,
                max: self.value.max,
            },
            Edge::Max => ScalarRange {
                min: self.value.min,
                max: value,
            },
        }
    }
}

impl IndexPress {
    pub(crate) fn hover(&mut self, hovered: bool) -> bool {
        if hovered || self.hovered.is_none() {
            return false;
        }
        self.hovered = None;
        true
    }
}
