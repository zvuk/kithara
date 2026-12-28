use kithara_platform::sync::Arc;
use num_traits::cast::AsPrimitive;

use super::{ArtLibrary, ControlArt};
use crate::{
    draw::{Pt, Rect},
    interact::Key,
    module::{ArtRef, ArtState},
    render::ControlAction,
};

/// A control as read for one frame. Images and actions use the same selection.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct ArtFrame {
    pub(crate) library: Arc<ArtLibrary>,
    pub(crate) occurrence: Option<usize>,
    pub(crate) control: Arc<ControlArt>,
    pub(crate) active: Option<usize>,
    pub(crate) disabled: bool,
    pub(crate) seconds: f64,
}

impl PartialEq for ArtFrame {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.library, &other.library)
            && Arc::ptr_eq(&self.control, &other.control)
            && self.occurrence == other.occurrence
            && self.active == other.active
            && self.disabled == other.disabled
            && self.seconds == other.seconds
    }
}

impl ArtFrame {
    /// The action emitted by a pointer or a keyboard activation.
    #[must_use]
    pub fn activate(&self, index: usize) -> Option<ControlAction> {
        let item = self.control.items.get(index)?;
        if self.disabled {
            return None;
        }
        Some(if self.control.keyed {
            ControlAction::Text(item.key.clone())
        } else {
            ControlAction::Activate
        })
    }

    pub(crate) fn bounds(&self, bounds: Rect, index: usize) -> Rect {
        if self.control.items[index].hit.is_some() {
            return bounds;
        }
        let count: f32 = self.control.items.len().as_();
        let offset: f32 = index.as_();
        let w = bounds.w / count;
        Rect {
            x: bounds.x + w * offset,
            w,
            ..bounds
        }
    }

    /// The first declared image that matches this item.
    #[must_use]
    pub fn image(&self, index: usize, pressed: bool) -> Option<(ArtState, &ArtRef)> {
        self.control
            .items
            .get(index)?
            .art
            .states()
            .find(|(state, _)| match state {
                ArtState::Disabled => self.disabled,
                ArtState::Pressed => pressed,
                ArtState::Active => self.active == Some(index),
                ArtState::Normal => true,
            })
    }

    /// The topmost local item under a point in the host coordinate system.
    #[must_use]
    pub fn index_at(&self, bounds: Rect, at: Pt) -> Option<usize> {
        let local = Pt {
            x: at.x - bounds.x,
            y: at.y - bounds.y,
        };
        if self.disabled
            || !(0.0..bounds.w).contains(&local.x)
            || !(0.0..bounds.h).contains(&local.y)
        {
            return None;
        }
        self.control
            .items
            .iter()
            .enumerate()
            .rev()
            .find_map(|(index, item)| {
                let inside = item.hit.map_or_else(
                    || {
                        let cell = self.bounds(bounds, index);
                        (cell.x..cell.x + cell.w).contains(&at.x)
                    },
                    |region| region.contains(local),
                );
                inside.then_some(index)
            })
    }

    /// Activates the focused key or its neighbour. Without focus, use the selection.
    #[must_use]
    pub fn key_action(&self, key: Key<'_>, focus: Option<&str>) -> Option<ControlAction> {
        if !self.control.presses.keys {
            return None;
        }
        let active = match focus {
            Some(name) => Some(self.control.index_of(name)?),
            None => self.active,
        };
        let count = self.control.items.len();
        let index = match key {
            Key::Enter | Key::Space => active.unwrap_or(0),
            Key::ArrowDown | Key::ArrowRight if self.control.keyed => {
                active.map_or(0, |i| (i + 1) % count)
            }
            Key::ArrowUp | Key::ArrowLeft if self.control.keyed => {
                active.unwrap_or(0).checked_sub(1).unwrap_or(count - 1)
            }
            _ => return None,
        };
        self.activate(index)
    }

    /// Accessible name in the current state.
    #[must_use]
    pub fn label(&self, index: usize) -> Option<&str> {
        let item = self.control.items.get(index)?;
        if self.active == Some(index)
            && let Some(label) = &self.control.active_label
        {
            return Some(label);
        }
        Some(&item.label)
    }
}
