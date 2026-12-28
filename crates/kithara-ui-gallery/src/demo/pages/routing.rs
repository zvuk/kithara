use kithara_ui::{
    registry::{EndpointCategory, EndpointDesc, ValueKind},
    render::{ReadValue, Scope, WriteValue},
};

use crate::demo::MapEndpoints;

struct Dial {
    name: &'static str,
    position: f64,
}

/// Each specimen of the routing page keeps a position of its own.
pub(crate) struct RoutingState {
    dials: [Dial; 7],
    pressed: &'static str,
}

impl Default for RoutingState {
    fn default() -> Self {
        let dial = |(name, position)| Dial { name, position };
        Self {
            dials: [
                ("live", -0.65),
                ("off", 0.0),
                ("send-zero", -0.07),
                ("insert-zero", 0.07),
                ("send-full", -1.0),
                ("insert-full", 1.0),
                ("disabled", 0.4),
            ]
            .map(dial),
            pressed: "NONE",
        }
    }
}

impl RoutingState {
    pub(crate) fn get(&self, endpoint: &str) -> Option<ReadValue<'_>> {
        let (id, scope) = Scope::split(endpoint);
        let field = id.strip_prefix("gallery.routing.")?;
        if field == "pressed" {
            return Some(ReadValue::Text(self.pressed));
        }
        let name = scope.get("specimen")?;
        let dial = self.dials.iter().find(|dial| dial.name == name)?;
        (field == "position").then_some(ReadValue::Scalar(dial.position))
    }

    pub(crate) fn write(&mut self, id: &str, scope: Scope<'_>, value: &WriteValue) {
        let (Some(field), Some(name)) =
            (id.strip_prefix("gallery.routing."), scope.get("specimen"))
        else {
            return;
        };
        let Some(dial) = self.dials.iter_mut().find(|dial| dial.name == name) else {
            return;
        };
        match (field, value) {
            ("press", WriteValue::Trigger) => self.pressed = dial.name,
            ("position", WriteValue::Scalar(position)) => {
                dial.position = position.clamp(-1.0, 1.0);
            }
            _ => {}
        }
    }
}

pub(crate) fn insert_endpoints(registry: &mut MapEndpoints) {
    let mut specimen = |category, field: &str, kind| {
        registry.insert(
            category,
            &format!("gallery.routing.{field}"),
            EndpointDesc::new(kind).with_scope("specimen"),
        );
    };
    specimen(EndpointCategory::Parameter, "position", ValueKind::Scalar);
    specimen(EndpointCategory::Command, "press", ValueKind::Trigger);
    registry.insert(
        EndpointCategory::Model,
        "gallery.routing.pressed",
        EndpointDesc::new(ValueKind::Text),
    );
}

#[cfg(test)]
mod tests {
    use kithara_test_utils::kithara;

    use super::*;

    /// A write keeps the sign, and it moves its own specimen and no other.
    #[kithara::test]
    #[case::position("live", WriteValue::Scalar(-0.4), -0.4)]
    #[case::past_the_end("off", WriteValue::Scalar(-3.0), -1.0)]
    fn a_specimen_keeps_what_a_hand_writes(
        #[case] name: &str,
        #[case] value: WriteValue,
        #[case] expected: f64,
    ) {
        let mut state = RoutingState::default();
        let key = format!("gallery.routing.position@specimen={name}");
        let (id, scope) = Scope::split(&key);
        let other = "gallery.routing.position@specimen=insert-full";

        state.write(id, scope, &value);

        assert_eq!(state.get(&key), Some(ReadValue::Scalar(expected)));
        assert_eq!(state.get(other), Some(ReadValue::Scalar(1.0)));
    }
}
