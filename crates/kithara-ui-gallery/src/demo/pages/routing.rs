use kithara_ui::{
    registry::{EndpointCategory, EndpointDesc, ValueKind},
    render::{ReadValue, Scope, WriteValue},
};
use num_traits::cast::AsPrimitive;

use crate::demo::MapEndpoints;

struct Dial {
    name: &'static str,
    position: f64,
}

struct Route {
    name: &'static str,
    amount: f64,
    mode: usize,
}

/// Each specimen of the routing page keeps a position or a route of its own.
pub(crate) struct RoutingState {
    dials: [Dial; 7],
    routes: [Route; 7],
    pressed: &'static str,
}

impl Default for RoutingState {
    fn default() -> Self {
        let dial = |(name, position)| Dial { name, position };
        let route = |(name, mode, amount)| Route { name, amount, mode };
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
            routes: [
                ("send", 1, 0.45),
                ("off", 0, 0.55),
                ("insert", 2, 0.8),
                ("send-zero", 1, 0.0),
                ("insert-zero", 2, 0.0),
                ("insert-full", 2, 1.0),
                ("disabled", 1, 0.4),
            ]
            .map(route),
        }
    }
}

impl RoutingState {
    const MODES: usize = 3;

    pub(crate) fn get(&self, endpoint: &str) -> Option<ReadValue<'_>> {
        let (id, scope) = Scope::split(endpoint);
        let field = id.strip_prefix("gallery.routing.")?;
        if field == "pressed" {
            return Some(ReadValue::Text(self.pressed));
        }
        let name = scope.get("specimen")?;
        let value = if field == "position" {
            self.dials.iter().find(|dial| dial.name == name)?.position
        } else {
            let route = self.routes.iter().find(|route| route.name == name)?;
            match field {
                "mode" => route.mode.as_(),
                "amount" => route.amount,
                _ => return None,
            }
        };
        Some(ReadValue::Scalar(value))
    }

    pub(crate) fn write(&mut self, id: &str, scope: Scope<'_>, value: &WriteValue) {
        let (Some(field), Some(name)) =
            (id.strip_prefix("gallery.routing."), scope.get("specimen"))
        else {
            return;
        };
        let dial = self.dials.iter_mut().find(|dial| dial.name == name);
        let route = self.routes.iter_mut().find(|route| route.name == name);
        match (field, value, dial, route) {
            ("press", WriteValue::Trigger, Some(dial), _) => self.pressed = dial.name,
            ("position", WriteValue::Scalar(position), Some(dial), _) => {
                dial.position = position.clamp(-1.0, 1.0);
            }
            ("mode", WriteValue::Index(mode), _, Some(route)) if *mode < Self::MODES => {
                route.mode = *mode;
            }
            ("amount", WriteValue::Scalar(amount), _, Some(route)) => {
                route.amount = amount.clamp(0.0, 1.0);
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
    for field in ["position", "amount"] {
        specimen(EndpointCategory::Parameter, field, ValueKind::Scalar);
    }
    specimen(EndpointCategory::Model, "mode", ValueKind::Scalar);
    specimen(EndpointCategory::Command, "mode", ValueKind::Index);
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
    #[case::position("position", "live", WriteValue::Scalar(-0.4), -0.4)]
    #[case::past_the_end("position", "off", WriteValue::Scalar(-3.0), -1.0)]
    #[case::amount("amount", "off", WriteValue::Scalar(0.25), 0.25)]
    #[case::mode("mode", "insert", WriteValue::Index(1), 1.0)]
    #[case::no_such_mode("mode", "insert", WriteValue::Index(3), 2.0)]
    fn a_specimen_keeps_what_a_hand_writes(
        #[case] field: &str,
        #[case] name: &str,
        #[case] value: WriteValue,
        #[case] expected: f64,
    ) {
        let mut state = RoutingState::default();
        let key = format!("gallery.routing.{field}@specimen={name}");
        let (id, scope) = Scope::split(&key);
        let other = "gallery.routing.position@specimen=insert-full";

        state.write(id, scope, &value);

        assert_eq!(state.get(&key), Some(ReadValue::Scalar(expected)));
        assert_eq!(state.get(other), Some(ReadValue::Scalar(1.0)));
    }
}
