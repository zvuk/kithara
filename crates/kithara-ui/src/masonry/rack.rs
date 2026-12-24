use std::rc::Rc;

use masonry::{app::RenderRoot, core::WidgetId};

use super::widgets::built::{NodeBox, PopoverRegistration};
use crate::draw::Pt;

/// The racks of a document, and the one that holds the keys.
///
/// The keys are not the focus of the tree. The focused control hears a key
/// first, and the rack takes the key which that control leaves.
pub(crate) struct Racks {
    /// Every rack. A rack inside another one stands before it.
    racks: Vec<Rc<NodeBox>>,
    holder: Option<Rc<NodeBox>>,
}

impl Racks {
    pub(crate) const fn new(racks: Vec<Rc<NodeBox>>) -> Self {
        Self {
            racks,
            holder: None,
        }
    }

    /// The rack that holds the keys. A rack that its windows hide has none.
    pub(crate) fn holder(&self) -> Option<WidgetId> {
        self.holder
            .as_ref()
            .filter(|rack| !rack.shown().is_zero_area())
            .map(|rack| rack.node)
    }

    /// Gives the keys to the innermost rack under a primary press, or takes
    /// them from all racks when there is none.
    ///
    /// `over` is the surface that covers the point. A press on it reaches only
    /// the racks inside it, and no press on it takes the keys from the page
    /// below: the page has them again after the surface closes.
    pub(crate) fn press(&mut self, root: &RenderRoot, at: Pt, over: Option<&PopoverRegistration>) {
        let pressed = self.racks.iter().find(|rack| {
            rack.shows(at) && over.is_none_or(|surface| surface.holds(root, rack.node))
        });
        if pressed.is_some() || over.is_none() {
            self.holder = pressed.cloned();
        }
    }
}
