use kithara_ui::{
    registry::{EndpointCategory, EndpointDesc, MapEndpoints, ValueKind},
    render::ReadValue,
};

mod consts {
    use super::{super::consts as demo_consts, StaticValue};

    /// Unscoped model endpoints whose values do not depend on gallery state.
    pub(super) const READS: &[(&str, StaticValue)] = &[
        (
            "gallery.label.knobs",
            StaticValue::Text("KNOB · 26 / 28 / 34 / 38"),
        ),
        (
            "gallery.label.meters",
            StaticValue::Text("VU · STEREO / VERTICAL"),
        ),
        (
            "gallery.label.toggles",
            StaticValue::Text("TOGGLE / CHECKBOX"),
        ),
        ("gallery.label.readouts", StaticValue::Text("READOUT")),
        ("gallery.label.chips", StaticValue::Text("CHIP")),
        (
            "gallery.label.transport",
            StaticValue::Text("TRANSPORT BUTTONS"),
        ),
        ("gallery.label.regular", StaticValue::Text("BUTTON STYLES")),
        ("gallery.label.text", StaticValue::Text("TEXT STYLES")),
        (
            "gallery.label.faders",
            StaticValue::Text("HORIZONTAL FADERS"),
        ),
        (
            "gallery.label.scalar",
            StaticValue::Text("SCALAR TELEMETRY"),
        ),
        ("gallery.footer.deck", StaticValue::Text("48kHz / 24bit")),
        ("gallery.footer.deck_micro", StaticValue::Text("READY")),
        (
            "gallery.footer.global_bar",
            StaticValue::Text("MASTER READY"),
        ),
        ("gallery.footer.telemetry", StaticValue::Text("LIVE")),
        ("gallery.footer.layout", StaticValue::Text("5 MODULES")),
        ("demo.bpm", StaticValue::Text(demo_consts::BPM)),
        ("demo.key", StaticValue::Text(demo_consts::KEY)),
        ("demo.remain", StaticValue::Text(demo_consts::REMAIN)),
        ("ui.preset", StaticValue::Text("player")),
        ("shader.energy", StaticValue::Scalar(0.62)),
        ("shader.level", StaticValue::Scalar(0.28)),
        ("vis.badge", StaticValue::Bool(true)),
    ];
}

#[derive(Clone, Copy)]
enum StaticValue {
    Bool(bool),
    Scalar(f64),
    Text(&'static str),
}

impl From<StaticValue> for ValueKind {
    fn from(value: StaticValue) -> Self {
        match value {
            StaticValue::Bool(_) => Self::Bool,
            StaticValue::Scalar(_) => Self::Scalar,
            StaticValue::Text(_) => Self::Text,
        }
    }
}

impl From<StaticValue> for ReadValue<'static> {
    fn from(value: StaticValue) -> Self {
        match value {
            StaticValue::Bool(flag) => Self::Bool(flag),
            StaticValue::Scalar(number) => Self::Scalar(number),
            StaticValue::Text(text) => Self::Text(text),
        }
    }
}

pub(super) fn insert(registry: &mut MapEndpoints) {
    for (id, value) in consts::READS {
        registry.insert(
            EndpointCategory::Model,
            id,
            EndpointDesc::new((*value).into()),
        );
    }
}

pub(super) fn read(id: &str) -> Option<ReadValue<'static>> {
    consts::READS
        .iter()
        .find(|(key, _)| *key == id)
        .map(|(_, value)| (*value).into())
}
