use kithara_ui::{
    registry::{EndpointCategory, EndpointDesc, MapEndpoints, ValueKind},
    render::ReadValue,
};

mod consts {
    use kithara_ui::render::ReadValue;

    use super::super::consts as demo_consts;

    /// Unscoped model endpoints whose values do not depend on gallery state.
    pub(super) const READS: &[(&str, ReadValue<'static>)] = &[
        (
            "gallery.label.knobs",
            ReadValue::Text("KNOB · 26 / 28 / 34 / 38"),
        ),
        ("gallery.label.rail", ReadValue::Text("LEFT RAIL TABS")),
        ("gallery.label.fx", ReadValue::Text("FX SLOT · LIST")),
        (
            "gallery.label.meters",
            ReadValue::Text("VU · STEREO / VERTICAL"),
        ),
        (
            "gallery.label.toggles",
            ReadValue::Text("TOGGLE / CHECKBOX"),
        ),
        ("gallery.label.readouts", ReadValue::Text("READOUT")),
        ("gallery.label.chips", ReadValue::Text("CHIP")),
        ("gallery.label.deck_tags", ReadValue::Text("DECK TAG")),
        (
            "gallery.label.transport",
            ReadValue::Text("TRANSPORT BUTTONS"),
        ),
        ("gallery.label.regular", ReadValue::Text("BUTTON STYLES")),
        ("gallery.label.text", ReadValue::Text("TEXT STYLES")),
        ("gallery.label.faders", ReadValue::Text("HORIZONTAL FADERS")),
        ("gallery.label.scalar", ReadValue::Text("SCALAR TELEMETRY")),
        ("gallery.footer.deck", ReadValue::Text("48kHz / 24bit")),
        ("gallery.footer.deck_micro", ReadValue::Text("READY")),
        ("gallery.footer.global_bar", ReadValue::Text("MASTER READY")),
        ("gallery.footer.telemetry", ReadValue::Text("LIVE")),
        ("gallery.footer.layout", ReadValue::Text("5 MODULES")),
        ("demo.bpm", ReadValue::Text(demo_consts::BPM)),
        ("demo.key", ReadValue::Text(demo_consts::KEY)),
        ("demo.remain", ReadValue::Text(demo_consts::REMAIN)),
        ("ui.preset", ReadValue::Text("player")),
        ("shader.energy", ReadValue::Scalar(0.62)),
        ("shader.level", ReadValue::Scalar(0.28)),
        ("vis.badge", ReadValue::Bool(true)),
    ];
}

fn value_kind(value: &ReadValue<'_>) -> ValueKind {
    match value {
        ReadValue::Bool(_) => ValueKind::Bool,
        ReadValue::Scalar(_) => ValueKind::Scalar,
        ReadValue::Text(_) => ValueKind::Text,
        _ => unreachable!("static demo reads only hold bool, scalar, or text"),
    }
}

pub(super) fn insert(registry: &mut MapEndpoints) {
    for (id, value) in consts::READS {
        registry.insert(
            EndpointCategory::Model,
            id,
            EndpointDesc::new(value_kind(value)),
        );
    }
}

/// Returns the fixed value of a constant gallery endpoint.
#[must_use]
pub fn read(id: &str) -> Option<ReadValue<'static>> {
    consts::READS
        .iter()
        .find(|(key, _)| *key == id)
        .map(|(_, value)| *value)
}
