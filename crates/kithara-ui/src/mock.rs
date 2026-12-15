pub use crate::registry::MapEndpoints;
use crate::registry::{EndpointCategory, EndpointDesc, ValueKind};

/// The endpoints the built-in player document names, each with the kind and scope it declares.
#[must_use]
pub fn player_registry() -> MapEndpoints {
    let mut registry = MapEndpoints::default();
    registry.insert(
        EndpointCategory::Command,
        "deck.transport.jump_back",
        EndpointDesc::new(ValueKind::Trigger).with_scope("deck"),
    );
    registry.insert(
        EndpointCategory::Command,
        "deck.transport.jump_forward",
        EndpointDesc::new(ValueKind::Trigger).with_scope("deck"),
    );
    registry.insert(
        EndpointCategory::Command,
        "deck.transport.set_cue",
        EndpointDesc::new(ValueKind::Trigger).with_scope("deck"),
    );
    for id in [
        "deck.key.toggle_lock",
        "deck.key.transpose_down",
        "deck.key.transpose_reset",
        "deck.key.transpose_up",
        "deck.transport.toggle_loop",
        "deck.transport.toggle_play",
        "deck.transport.toggle_reverse",
        "deck.transport.toggle_sync",
        "deck.view.zoom_in",
        "deck.view.zoom_out",
    ] {
        registry.insert(
            EndpointCategory::Command,
            id,
            EndpointDesc::new(ValueKind::Trigger).with_scope("deck"),
        );
    }
    for id in [
        "deck.transport.loop_end",
        "deck.transport.loop_start",
        "deck.transport.seek_normalized",
    ] {
        registry.insert(
            EndpointCategory::Command,
            id,
            EndpointDesc::new(ValueKind::Scalar).with_scope("deck"),
        );
    }
    registry.insert(
        EndpointCategory::Telemetry,
        "deck.playback.playing",
        EndpointDesc::new(ValueKind::Bool).with_scope("deck"),
    );
    registry.insert(
        EndpointCategory::Telemetry,
        "deck.playback.position_normalized",
        EndpointDesc::new(ValueKind::Scalar).with_scope("deck"),
    );
    registry.insert(
        EndpointCategory::Telemetry,
        "deck.playback.cached_normalized",
        EndpointDesc::new(ValueKind::Scalar).with_scope("deck"),
    );
    for id in [
        "deck.key.lock_hidden",
        "deck.key.locked",
        "deck.playback.looping",
        "deck.playback.reverse",
        "deck.playback.synced",
    ] {
        registry.insert(
            EndpointCategory::Telemetry,
            id,
            EndpointDesc::new(ValueKind::Bool).with_scope("deck"),
        );
    }
    registry.insert(
        EndpointCategory::Telemetry,
        "deck.key.transpose",
        EndpointDesc::new(ValueKind::Text).with_scope("deck"),
    );
    registry.insert(
        EndpointCategory::Telemetry,
        "deck.playback.tempo",
        EndpointDesc::new(ValueKind::Text).with_scope("deck"),
    );
    registry.insert(
        EndpointCategory::Telemetry,
        "deck.playback.waveform",
        EndpointDesc::new(ValueKind::Waveform).with_scope("deck"),
    );
    registry.insert(
        EndpointCategory::Telemetry,
        "deck.track.title",
        EndpointDesc::new(ValueKind::Text).with_scope("deck"),
    );
    registry.insert(
        EndpointCategory::Telemetry,
        "deck.track.key",
        EndpointDesc::new(ValueKind::Text).with_scope("deck"),
    );
    for (id, kind) in [
        ("deck.key.color", ValueKind::Color),
        ("deck.track.key_color", ValueKind::Color),
        ("deck.key.sounding_hidden", ValueKind::Bool),
        ("deck.key.transpose_hidden", ValueKind::Bool),
    ] {
        registry.insert(
            EndpointCategory::Telemetry,
            id,
            EndpointDesc::new(kind).with_scope("deck"),
        );
    }
    registry.insert(
        EndpointCategory::Telemetry,
        "deck.key.sounding",
        EndpointDesc::new(ValueKind::Text).with_scope("deck"),
    );
    registry.insert(
        EndpointCategory::Telemetry,
        "player.output.levels",
        EndpointDesc::new(ValueKind::Stereo),
    );
    registry.insert(
        EndpointCategory::Parameter,
        "player.output.volume",
        EndpointDesc::new(ValueKind::Scalar),
    );
    registry.insert(
        EndpointCategory::Model,
        "deck.view.zoom",
        EndpointDesc::new(ValueKind::Scalar),
    );
    registry.insert(
        EndpointCategory::Model,
        "library.visible_tracks",
        EndpointDesc::new(ValueKind::Table),
    );
    registry.insert(
        EndpointCategory::Command,
        "library.select_track",
        EndpointDesc::new(ValueKind::Index),
    );
    registry.insert(
        EndpointCategory::Parameter,
        "ui.preset",
        EndpointDesc::new(ValueKind::Text),
    );
    insert_stream_endpoints(&mut registry);
    insert_bar_endpoints(&mut registry);
    insert_menu_endpoints(&mut registry);
    insert_clock_endpoints(&mut registry);
    registry
}

/// Inserts shared engine bar and set-recording endpoints into `MapEndpoints`.
pub fn insert_bar_endpoints(registry: &mut MapEndpoints) {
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
pub fn insert_menu_endpoints(registry: &mut MapEndpoints) {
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
pub fn insert_clock_endpoints(registry: &mut MapEndpoints) {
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
pub fn insert_stream_endpoints(registry: &mut MapEndpoints) {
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

#[cfg(test)]
mod tests {
    use kithara_test_utils::kithara;

    use super::{
        insert_bar_endpoints, insert_clock_endpoints, insert_menu_endpoints,
        insert_stream_endpoints, player_registry,
    };
    use crate::{
        ids::EndpointId,
        registry::{EndpointCategory, EndpointRegistry, MapEndpoints},
    };

    #[kithara::test]
    fn player_registry_and_insert_helpers_populate_expected_keys() {
        let registry = player_registry();
        assert!(
            registry
                .endpoint(EndpointCategory::Model, &EndpointId("clock.bpm".into()))
                .is_some()
        );
        assert!(
            registry
                .endpoint(
                    EndpointCategory::Model,
                    &EndpointId("deck.stream.quality".into()),
                )
                .is_some()
        );
        assert!(
            registry
                .endpoint(
                    EndpointCategory::Command,
                    &EndpointId("ui.window.open".into()),
                )
                .is_some()
        );

        let mut clock = MapEndpoints::default();
        insert_clock_endpoints(&mut clock);
        assert!(
            clock
                .endpoint(EndpointCategory::Model, &EndpointId("clock.bpm".into()))
                .is_some()
        );

        let mut stream = MapEndpoints::default();
        insert_stream_endpoints(&mut stream);
        assert!(
            stream
                .endpoint(
                    EndpointCategory::Model,
                    &EndpointId("deck.stream.quality".into()),
                )
                .is_some()
        );

        let mut menu = MapEndpoints::default();
        insert_menu_endpoints(&mut menu);
        assert!(
            menu.endpoint(
                EndpointCategory::Command,
                &EndpointId("ui.window.open".into()),
            )
            .is_some()
        );

        let mut bar = MapEndpoints::default();
        insert_bar_endpoints(&mut bar);
        assert!(
            bar.endpoint(
                EndpointCategory::Telemetry,
                &EndpointId("engine.load".into()),
            )
            .is_some()
        );
        assert!(
            bar.endpoint(
                EndpointCategory::Command,
                &EndpointId("ui.set.toggle_record".into()),
            )
            .is_some()
        );
    }
}
