use crate::{
    interact::recognizers::Edge,
    render::{Carry, ControlAction, Published},
};

/// The one place a control event is built. Every publisher and widget uses
/// this, so binding rules attach at one site instead of fifteen literals.
pub(crate) fn control_event(path: &str, action: ControlAction) -> Published {
    Published::Gesture {
        action,
        path: path.to_owned(),
    }
}

pub(crate) fn carry_event(path: &str, step: Carry) -> Published {
    Published::Carry {
        step,
        path: path.to_owned(),
    }
}

/// Where one end of a two-handled interval publishes.
///
/// Both ends are host-owned scalars under the control's path. Controls need no
/// extra document node, and hosts need no index-to-name rule.
pub(crate) fn span_event(path: &str, edge: Edge, value: f32) -> Published {
    let child = match edge {
        Edge::Min => "min",
        Edge::Max => "max",
    };
    control_event(
        &format!("{path}/{child}"),
        ControlAction::SetScalar(f64::from(value)),
    )
}
