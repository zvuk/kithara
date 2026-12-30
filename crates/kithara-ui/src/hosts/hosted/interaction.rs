use std::{cell::Cell, rc::Rc};

use num_traits::cast::AsPrimitive;

use super::plan::{HostedControlPlan, HostedState, Resolving};
use crate::{
    expand::Binding,
    interact::{CurvedScalar, PressPolicy, recognizers::WheelStep},
    module::FaderStyle,
    render::ReadValue,
};

#[derive(Clone)]
pub(crate) struct PressArt {
    pub(super) pressed: Rc<Cell<bool>>,
    pub(super) disabled: Option<Binding>,
    pub(super) inert: Cell<bool>,
    pub(super) transform: crate::draw::Transform,
}

#[derive(Clone)]
pub(crate) struct CurvePlan {
    pub(super) spec: CurvedScalar,
    pub(super) mask: crate::module::HitRegion,
    pub(super) read: Option<Binding>,
    pub(super) current: Cell<Option<f32>>,
}

impl CurvePlan {
    pub(super) fn sample(value: Option<ReadValue<'_>>) -> Option<f32> {
        match value {
            Some(ReadValue::Scalar(v)) if v.is_finite() => Some(v.clamp(0., 1.).as_()),
            _ => None,
        }
    }
}

impl<S: HostedState> HostedControlPlan<S> {
    pub(super) fn fader(
        path: &str,
        style: FaderStyle,
        labelled: bool,
        value: f64,
        read: Option<&Binding>,
        cx: Resolving<'_>,
    ) -> Self {
        let Resolving { skin, ctx } = cx;
        let (drag_step, wheel) = match style {
            FaderStyle::Default => (Some(skin.fader.step), None),
            FaderStyle::Volume => (
                None,
                Some(WheelStep {
                    value: value.clamp(0.0, 1.0).as_(),
                    step: skin.fader.step.as_(),
                }),
            ),
        };
        Self::Fader {
            curve: ctx.ui.curve(path).map(|(spec, mask)| {
                Box::new(CurvePlan {
                    spec,
                    mask: mask.clone(),
                    read: read.cloned(),
                    current: Cell::new(CurvePlan::sample(Some(ReadValue::Scalar(value)))),
                })
            }),
            drag_step,
            wheel,
            path: path.to_owned(),
            style,
            labelled,
            metrics: skin.fader,
        }
    }

    pub(crate) fn illustrated(
        path: &str,
        policy: PressPolicy,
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
