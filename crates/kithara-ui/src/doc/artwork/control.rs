use crate::{
    draw::Pt,
    expand::Binding,
    module::{ArtRef, ArtState, Segment, SegmentHit, StateArt},
    render::document::Presses,
};

/// Resolved labels, stable item keys and images for one control.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub struct ControlArt {
    pub(crate) items: Vec<Segment>,
    pub(crate) active_label: Option<String>,
    pub(crate) disabled: Option<Binding>,
    pub(crate) read: Option<Binding>,
    pub(crate) keyed: bool,
    pub(crate) mixed: bool,
    pub(crate) presses: Presses,
}

impl ControlArt {
    pub(crate) fn index_of(&self, key: &str) -> Option<usize> {
        self.items.iter().position(|item| item.key == key)
    }

    /// Items in paint order. A single control uses its path as the key.
    #[must_use]
    pub fn items(&self) -> &[Segment] {
        &self.items
    }
}

impl StateArt {
    pub(super) fn states(&self) -> impl Iterator<Item = (ArtState, &ArtRef)> {
        [
            (ArtState::Disabled, self.disabled.as_ref()),
            (ArtState::Pressed, self.pressed.as_ref()),
            (ArtState::Active, self.active.as_ref()),
            (ArtState::Normal, Some(&self.normal)),
        ]
        .into_iter()
        .filter_map(|(state, image)| Some((state, image?)))
    }
}

mod consts {
    pub(super) const TURN: f32 = 360.0;
}

impl SegmentHit {
    /// The start edge and inner rim belong to the sector.
    #[must_use]
    pub fn contains(self, local: Pt) -> bool {
        let Self::AnnularSector {
            center: (x, y),
            inner,
            outer,
            start,
            sweep,
        } = self;
        let (dx, dy) = (local.x - x, local.y - y);
        let radius = dx.hypot(dy);
        let angle = dy.atan2(dx).to_degrees();
        (inner..outer).contains(&radius) && (angle - start).rem_euclid(consts::TURN) < sweep
    }

    pub(super) fn valid(self) -> bool {
        let Self::AnnularSector {
            center: (x, y),
            inner,
            outer,
            start,
            sweep,
        } = self;
        [x, y, inner, outer, start, sweep]
            .into_iter()
            .all(f32::is_finite)
            && inner >= 0.0
            && outer > inner
            && sweep > 0.0
            && sweep <= consts::TURN
    }
}
