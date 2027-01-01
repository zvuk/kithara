use kithara::ui::{
    ids::EndpointId,
    registry::{EndpointCategory, EndpointDesc, EndpointRegistry, ValueKind},
};

use super::endpoints::ENDPOINTS;
use crate::document::preferences::{KEYS, Shape};

struct Registration {
    category: EndpointCategory,
    id: EndpointId,
    desc: EndpointDesc,
}

/// Registry over the static endpoint table; built once at compile time.
pub(crate) struct Registry {
    endpoints: Vec<Registration>,
}

impl Default for Registry {
    fn default() -> Self {
        let endpoints = ENDPOINTS
            .iter()
            .map(|endpoint| Registration {
                category: endpoint.category,
                id: EndpointId(endpoint.id.to_owned()),
                desc: endpoint.desc(),
            })
            .chain(settings_endpoints())
            .collect();
        Self { endpoints }
    }
}

/// What a row of this key's shape reads.
const fn read_kind(shape: Shape) -> ValueKind {
    match shape {
        Shape::Switch => ValueKind::Bool,
        #[cfg(feature = "broadcast")]
        Shape::Text => ValueKind::Text,
        Shape::Choice(_) | Shape::Integer => ValueKind::Scalar,
    }
}

/// What a row of this key's shape writes.
const fn write_kind(shape: Shape) -> ValueKind {
    match shape {
        Shape::Switch => ValueKind::Trigger,
        #[cfg(feature = "broadcast")]
        Shape::Text => ValueKind::Text,
        Shape::Choice(_) => ValueKind::Index,
        Shape::Integer => ValueKind::Scalar,
    }
}

/// The keyed endpoints every settings row binds to. One pair per admitted
/// document key, so a row bound to a key of another kind does not compile.
fn settings_endpoints() -> Vec<Registration> {
    let keyed = |category, id: String, value| Registration {
        category,
        id: EndpointId(id),
        desc: EndpointDesc::new(value).with_scope("key"),
    };
    let mut endpoints = vec![
        keyed(
            EndpointCategory::Model,
            "settings.refusal".to_owned(),
            ValueKind::Text,
        ),
        keyed(
            EndpointCategory::Model,
            "settings.restart_pending_hidden".to_owned(),
            ValueKind::Bool,
        ),
        keyed(
            EndpointCategory::Model,
            "settings.plugin_label_hidden".to_owned(),
            ValueKind::Bool,
        ),
    ];
    endpoints.push(Registration {
        category: EndpointCategory::Model,
        id: EndpointId("settings.reset_enabled".to_owned()),
        desc: EndpointDesc::new(ValueKind::Bool),
    });
    endpoints.push(Registration {
        category: EndpointCategory::Command,
        id: EndpointId("settings.reset".to_owned()),
        desc: EndpointDesc::new(ValueKind::Trigger),
    });
    for admitted in KEYS {
        endpoints.push(keyed(
            EndpointCategory::Model,
            format!("settings.value.{}", admitted.key),
            read_kind(admitted.shape),
        ));
        endpoints.push(keyed(
            EndpointCategory::Telemetry,
            format!("settings.text.{}", admitted.key),
            ValueKind::Text,
        ));
        endpoints.push(keyed(
            EndpointCategory::Command,
            format!("settings.set.{}", admitted.key),
            write_kind(admitted.shape),
        ));
    }
    endpoints
}

impl Registry {
    pub(in crate::gui) fn with_endpoints(
        mut self,
        endpoints: impl IntoIterator<Item = (EndpointCategory, EndpointId, EndpointDesc)>,
    ) -> Self {
        self.endpoints.extend(
            endpoints
                .into_iter()
                .map(|(category, id, desc)| Registration { category, id, desc }),
        );
        self
    }
}

impl EndpointRegistry for Registry {
    fn endpoint(&self, category: EndpointCategory, id: &EndpointId) -> Option<&EndpointDesc> {
        self.endpoints
            .iter()
            .find(|entry| entry.category == category && entry.id == *id)
            .map(|entry| &entry.desc)
    }
}
