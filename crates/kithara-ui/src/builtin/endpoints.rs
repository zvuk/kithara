use crate::registry::{EndpointCategory, EndpointDesc, MapEndpoints, ValueKind};

/// Inserts the bar, menu, clock, and stream endpoints shared by built-in documents.
pub fn insert_builtin_endpoints(endpoints: &mut MapEndpoints) {
    insert_stream_endpoints(endpoints);
    insert_bar_endpoints(endpoints);
    insert_menu_endpoints(endpoints);
    insert_clock_endpoints(endpoints);
}

/// Inserts shared engine bar and set-recording endpoints into `MapEndpoints`.
fn insert_bar_endpoints(registry: &mut MapEndpoints) {
    registry.insert(
        EndpointCategory::Telemetry,
        "engine.load",
        EndpointDesc::new(ValueKind::Scalar),
    );
    registry.insert(
        EndpointCategory::Telemetry,
        "engine.latency",
        EndpointDesc::new(ValueKind::Text),
    );
    registry.insert(
        EndpointCategory::Model,
        "ui.set.recording",
        EndpointDesc::new(ValueKind::Bool),
    );
    for id in ["ui.set.record_hint", "ui.set.record_time"] {
        registry.insert(
            EndpointCategory::Model,
            id,
            EndpointDesc::new(ValueKind::Text),
        );
    }
    registry.insert(
        EndpointCategory::Command,
        "ui.set.toggle_record",
        EndpointDesc::new(ValueKind::Trigger),
    );
}

/// Inserts shared window, prefs, and menu endpoints into `MapEndpoints`.
fn insert_menu_endpoints(registry: &mut MapEndpoints) {
    for (id, kind) in [
        ("ui.window.can_open", ValueKind::Bool),
        ("ui.prefs.wave_follow", ValueKind::Bool),
        ("ui.prefs.autogain", ValueKind::Bool),
        ("ui.prefs.mono", ValueKind::Bool),
        ("ui.set.casting", ValueKind::Bool),
        ("ui.set.cast_hint", ValueKind::Text),
        ("ui.window.count", ValueKind::Text),
        ("ui.modules.title", ValueKind::Text),
        ("ui.modules.count", ValueKind::Text),
        ("ui.layouts.active", ValueKind::Text),
    ] {
        registry.insert(EndpointCategory::Model, id, EndpointDesc::new(kind));
    }
    for (id, kind, scope) in [
        ("ui.window.active", ValueKind::Bool, "window"),
        ("ui.window.hidden", ValueKind::Bool, "window"),
        ("ui.window.close_hidden", ValueKind::Bool, "window"),
        ("ui.window.title", ValueKind::Text, "window"),
        ("ui.window.caption", ValueKind::Text, "window"),
        ("ui.module.on", ValueKind::Bool, "module"),
        ("ui.layout.selected", ValueKind::Bool, "layout"),
    ] {
        registry.insert(
            EndpointCategory::Model,
            id,
            EndpointDesc::new(kind).with_scope(scope),
        );
    }
    for id in [
        "ui.window.open",
        "ui.window.toggle_full_screen",
        "ui.prefs.toggle_wave_follow",
        "ui.prefs.toggle_autogain",
        "ui.prefs.toggle_mono",
        "ui.set.toggle_cast",
        "ui.library.add_folder",
        "ui.settings.open",
    ] {
        registry.insert(
            EndpointCategory::Command,
            id,
            EndpointDesc::new(ValueKind::Trigger),
        );
    }
    for (id, scope) in [
        ("ui.window.focus", "window"),
        ("ui.window.cycle_display", "window"),
        ("ui.window.close", "window"),
        ("ui.module.toggle", "module"),
        ("ui.layout.apply", "layout"),
    ] {
        registry.insert(
            EndpointCategory::Command,
            id,
            EndpointDesc::new(ValueKind::Trigger).with_scope(scope),
        );
    }
}

/// Inserts clock model, parameter, and command endpoints into `MapEndpoints`.
fn insert_clock_endpoints(registry: &mut MapEndpoints) {
    for (id, kind) in [
        ("clock.bpm", ValueKind::Text),
        ("clock.source", ValueKind::Text),
        ("clock.warning", ValueKind::Text),
        ("clock.family.step", ValueKind::Bool),
        ("clock.family.leap", ValueKind::Bool),
        ("clock.limit", ValueKind::Scalar),
        ("clock.tolerance", ValueKind::Scalar),
        ("clock.grid.quantize", ValueKind::Bool),
        ("clock.grid.division", ValueKind::Text),
        ("clock.grid.snap", ValueKind::Bool),
        ("clock.grid.click", ValueKind::Bool),
        ("clock.link.enabled", ValueKind::Bool),
        ("clock.link.peers", ValueKind::Text),
        ("clock.midi.input", ValueKind::Text),
        ("clock.midi.output", ValueKind::Text),
        ("clock.midi.send", ValueKind::Bool),
    ] {
        registry.insert(EndpointCategory::Model, id, EndpointDesc::new(kind));
    }
    registry.insert(
        EndpointCategory::Parameter,
        "clock.tempo",
        EndpointDesc::new(ValueKind::Scalar),
    );
    for (id, kind) in [
        ("clock.source.active", ValueKind::Bool),
        ("clock.source.name", ValueKind::Text),
        ("clock.source.tempo", ValueKind::Text),
        ("clock.source.mode", ValueKind::Text),
        ("clock.source.pulse", ValueKind::Text),
        ("clock.source.stretch", ValueKind::Text),
        ("clock.source.synced", ValueKind::Bool),
    ] {
        registry.insert(
            EndpointCategory::Model,
            id,
            EndpointDesc::new(kind).with_scope("source"),
        );
    }
    for id in [
        "clock.nudge_up",
        "clock.nudge_down",
        "clock.family.step",
        "clock.family.leap",
        "clock.grid.toggle_quantize",
        "clock.grid.toggle_snap",
        "clock.grid.toggle_click",
        "clock.link.toggle",
        "clock.midi.toggle_send",
        "clock.tap",
        "clock.half",
        "clock.double",
        "clock.reset",
    ] {
        registry.insert(
            EndpointCategory::Command,
            id,
            EndpointDesc::new(ValueKind::Trigger),
        );
    }
    registry.insert(
        EndpointCategory::Command,
        "clock.source.select",
        EndpointDesc::new(ValueKind::Trigger).with_scope("source"),
    );
}

/// Inserts deck stream quality and variant endpoints into `MapEndpoints`.
fn insert_stream_endpoints(registry: &mut MapEndpoints) {
    for id in [
        "deck.stream.quality_hidden",
        "deck.stream.quality_ready",
        "deck.stream.error_hidden",
        "deck.stream.auto_hidden",
    ] {
        registry.insert(
            EndpointCategory::Telemetry,
            id,
            EndpointDesc::new(ValueKind::Bool).with_scope("deck"),
        );
    }
    registry.insert(
        EndpointCategory::Model,
        "deck.stream.quality",
        EndpointDesc::new(ValueKind::Text).with_scope("deck"),
    );
    registry.insert(
        EndpointCategory::Model,
        "deck.stream.variant_active",
        EndpointDesc::new(ValueKind::Bool)
            .with_scope("deck")
            .with_scope("variant"),
    );
    registry.insert(
        EndpointCategory::Telemetry,
        "deck.stream.variant_hidden",
        EndpointDesc::new(ValueKind::Bool)
            .with_scope("deck")
            .with_scope("variant"),
    );
    for id in ["deck.stream.variant_label", "deck.stream.variant_sub"] {
        registry.insert(
            EndpointCategory::Telemetry,
            id,
            EndpointDesc::new(ValueKind::Text)
                .with_scope("deck")
                .with_scope("variant"),
        );
    }
    registry.insert(
        EndpointCategory::Command,
        "deck.stream.select_variant",
        EndpointDesc::new(ValueKind::Trigger)
            .with_scope("deck")
            .with_scope("variant"),
    );
}
