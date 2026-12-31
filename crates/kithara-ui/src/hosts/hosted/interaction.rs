use std::{cell::Cell, rc::Rc};

use super::plan::{HostedControlPlan, HostedState};
use crate::expand::Binding;

#[derive(Clone)]
pub(crate) struct PressArt {
    pub(super) pressed: Rc<Cell<bool>>,
    pub(super) disabled: Option<Binding>,
    pub(super) inert: Cell<bool>,
    pub(super) transform: crate::draw::Transform,
}

impl<S: HostedState> HostedControlPlan<S> {
    pub(crate) fn illustrated(
        path: &str,
        policy: crate::module::BoundPress,
        frame: &crate::render::ArtFrame,
        painter: &mut crate::atoms::picture::illustrated::Illustrated,
        transform: crate::draw::Transform,
    ) -> Self {
        let pressed = Rc::new(Cell::new(false));
        painter.pressed = Some(Rc::clone(&pressed));
        Self::Activation {
            path: path.to_owned(),
            policy: Some(policy),
            presses: frame.control.presses,
            art: Some(Box::new(PressArt {
                pressed,
                disabled: frame.control.disabled.clone(),
                inert: Cell::new(frame.disabled),
                transform,
            })),
        }
    }

    pub(crate) fn project_press(&self, engine: &crate::engine::Engine) -> Option<bool> {
        if let Self::Activation {
            path,
            art: Some(art),
            ..
        } = self
        {
            let pressed = engine.captures(path);
            art.pressed.set(pressed);
            Some(pressed)
        } else {
            None
        }
    }
}
