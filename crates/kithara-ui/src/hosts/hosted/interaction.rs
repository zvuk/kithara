use std::{cell::Cell, rc::Rc};

use super::plan::{HostedControlPlan, HostedState};
use crate::{engine::Presses, expand::Binding, ids::InternId, render::Ctx};

#[derive(Clone)]
pub(crate) struct PressArt {
    pub(super) pressed: Rc<Cell<bool>>,
    pub(super) disabled: Option<Binding>,
    pub(super) inert: Cell<bool>,
}

impl<S: HostedState> HostedControlPlan<S> {
    pub(crate) fn pressable(ctx: Ctx<'_, '_>, path: InternId, presses: Presses) -> Self {
        let path = ctx.ui.route(path);
        Self::Activation {
            path: path.to_owned(),
            art: None,
            policy: ctx.ui.press_policy(path),
            presses,
        }
    }

    pub(crate) fn illustrated(
        path: &str,
        policy: crate::module::BoundPress,
        frame: &crate::render::ArtFrame,
        painter: &mut crate::atoms::picture::illustrated::Illustrated,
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
            })),
        }
    }

    pub(crate) fn project_press(&self, engine: &crate::engine::Engine) -> Option<bool> {
        let Self::Activation {
            path,
            art: Some(art),
            ..
        } = self
        else {
            return None;
        };
        let pressed = engine.captures(path);
        art.pressed.set(pressed);
        Some(pressed)
    }
}
