use kithara_ui::{
    builtin,
    registry::{EndpointCategory, EndpointDesc, EndpointRegistry, MapEndpoints, ValueKind},
};

use super::{
    consts,
    pages::{mixer, stress},
    reads::FONT_FAMILIES,
};

fn insert_engine_endpoints(registry: &mut MapEndpoints) {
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
}

fn insert_output_levels(registry: &mut MapEndpoints) {
    registry.insert(
        EndpointCategory::Telemetry,
        "player.output.levels",
        EndpointDesc::new(ValueKind::Stereo),
    );
}

fn insert_deck_endpoints(registry: &mut MapEndpoints) {
    for (id, kind) in [
        ("deck.transport.jump_back", ValueKind::Trigger),
        ("deck.transport.jump_forward", ValueKind::Trigger),
        ("deck.transport.set_cue", ValueKind::Trigger),
        ("deck.transport.toggle_loop", ValueKind::Trigger),
        ("deck.transport.toggle_play", ValueKind::Trigger),
        ("deck.transport.toggle_reverse", ValueKind::Trigger),
        ("deck.transport.toggle_sync", ValueKind::Trigger),
        ("deck.transport.seek_normalized", ValueKind::Scalar),
        ("deck.transport.loop_start", ValueKind::Scalar),
        ("deck.transport.loop_end", ValueKind::Scalar),
        ("deck.key.transpose_down", ValueKind::Trigger),
        ("deck.key.toggle_lock", ValueKind::Trigger),
        ("deck.key.transpose_up", ValueKind::Trigger),
        ("deck.key.transpose_reset", ValueKind::Trigger),
        ("deck.view.zoom_in", ValueKind::Trigger),
        ("deck.view.zoom_out", ValueKind::Trigger),
    ] {
        registry.insert(
            EndpointCategory::Command,
            id,
            EndpointDesc::new(kind).with_scope("deck"),
        );
    }
    for (id, kind) in [
        ("deck.playback.playing", ValueKind::Bool),
        ("deck.playback.position_normalized", ValueKind::Scalar),
        ("deck.playback.cached_normalized", ValueKind::Scalar),
        ("deck.playback.remaining_secs", ValueKind::Scalar),
        ("deck.playback.remain", ValueKind::Text),
        ("deck.playback.position_secs", ValueKind::Scalar),
        ("deck.playback.duration_secs", ValueKind::Scalar),
        ("deck.playback.looping", ValueKind::Bool),
        ("deck.playback.reverse", ValueKind::Bool),
        ("deck.playback.synced", ValueKind::Bool),
        ("deck.key.locked", ValueKind::Bool),
        ("deck.key.transpose", ValueKind::Text),
        ("deck.playback.tempo", ValueKind::Text),
        ("deck.playback.waveform", ValueKind::Waveform),
        ("deck.track.title", ValueKind::Text),
        ("deck.track.source_kind", ValueKind::Text),
        ("deck.track.key", ValueKind::Text),
        ("deck.key.sounding", ValueKind::Text),
        ("deck.key.color", ValueKind::Color),
        ("deck.track.key_color", ValueKind::Color),
        ("deck.key.sounding_hidden", ValueKind::Bool),
        ("deck.key.transpose_hidden", ValueKind::Bool),
        ("deck.focused", ValueKind::Bool),
    ] {
        registry.insert(
            EndpointCategory::Telemetry,
            id,
            EndpointDesc::new(kind).with_scope("deck"),
        );
    }
}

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

fn insert_pivot_endpoints(registry: &mut MapEndpoints) {
    for (id, kind) in [
        ("pivot.map", ValueKind::PortalMap),
        ("pivot.master.label", ValueKind::Text),
        ("pivot.range", ValueKind::Range),
        ("pivot.range.min_label", ValueKind::Text),
        ("pivot.range.max_label", ValueKind::Text),
        ("pivot.family.step", ValueKind::Bool),
        ("pivot.family.leap", ValueKind::Bool),
        ("pivot.multiplier.1", ValueKind::Bool),
        ("pivot.multiplier.2", ValueKind::Bool),
        ("pivot.multiplier.4", ValueKind::Bool),
        ("pivot.selected.ratio", ValueKind::Text),
        ("pivot.selected.master", ValueKind::Text),
        ("pivot.selected.target", ValueKind::Text),
        ("pivot.selected.pulse", ValueKind::Text),
        ("pivot.selected.duration", ValueKind::Text),
        ("pivot.selected.loop_a", ValueKind::Text),
        ("pivot.selected.loop_b", ValueKind::Text),
        ("pivot.footer.hint", ValueKind::Text),
        ("pivot.no_tracks.hidden", ValueKind::Bool),
        ("pivot.no_tracks.label", ValueKind::Text),
    ] {
        registry.insert(EndpointCategory::Model, id, EndpointDesc::new(kind));
    }
    registry.insert(
        EndpointCategory::Parameter,
        "pivot.range",
        EndpointDesc::new(ValueKind::Range),
    );
    for (id, kind) in [
        ("pivot.portal.active", ValueKind::Bool),
        ("pivot.portal.hidden", ValueKind::Bool),
        ("pivot.portal.ratio", ValueKind::Text),
        ("pivot.portal.bpm", ValueKind::Text),
        ("pivot.portal.pulse", ValueKind::Text),
        ("pivot.portal.loop", ValueKind::Text),
        ("pivot.portal.stretch", ValueKind::Text),
    ] {
        registry.insert(
            EndpointCategory::Model,
            id,
            EndpointDesc::new(kind).with_scope("portal"),
        );
    }
    for (id, kind) in [
        ("pivot.track.hidden", ValueKind::Bool),
        ("pivot.track.title", ValueKind::Text),
        ("pivot.track.artist", ValueKind::Text),
        ("pivot.track.bpm", ValueKind::Text),
        ("pivot.track.key", ValueKind::Text),
    ] {
        registry.insert(
            EndpointCategory::Model,
            id,
            EndpointDesc::new(kind).with_scope("track"),
        );
    }
    for id in [
        "pivot.family.step",
        "pivot.family.leap",
        "pivot.multiplier.1",
        "pivot.multiplier.2",
        "pivot.multiplier.4",
    ] {
        registry.insert(
            EndpointCategory::Command,
            id,
            EndpointDesc::new(ValueKind::Trigger),
        );
    }
    registry.insert(
        EndpointCategory::Command,
        "pivot.portal.select",
        EndpointDesc::new(ValueKind::Trigger).with_scope("portal"),
    );
}

fn insert_quality_endpoints(registry: &mut MapEndpoints) {
    registry.insert(
        EndpointCategory::Model,
        "deck.stream.quality",
        EndpointDesc::new(ValueKind::Text).with_scope("deck"),
    );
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
        "deck.stream.variant_active",
        EndpointDesc::new(ValueKind::Bool)
            .with_scope("deck")
            .with_scope("variant"),
    );
    for (id, kind) in [
        ("deck.stream.variant_hidden", ValueKind::Bool),
        ("deck.stream.variant_label", ValueKind::Text),
        ("deck.stream.variant_sub", ValueKind::Text),
    ] {
        registry.insert(
            EndpointCategory::Telemetry,
            id,
            EndpointDesc::new(kind)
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

/// These endpoints are bound by name in the document shader; since the page is a capture fixture,
/// they hold fixed values rather than animating.
#[must_use]
pub fn registry() -> impl EndpointRegistry {
    let mut registry = MapEndpoints::default();
    insert_deck_endpoints(&mut registry);
    insert_clock_endpoints(&mut registry);
    insert_pivot_endpoints(&mut registry);
    mixer::insert_endpoints(&mut registry);
    stress::insert_endpoints(&mut registry);
    insert_output_levels(&mut registry);
    insert_engine_endpoints(&mut registry);
    registry.insert(
        EndpointCategory::Command,
        "demo.cells.select",
        EndpointDesc::new(ValueKind::Index),
    );
    for id in [
        "player.output.volume",
        "vis.preset",
        "gallery.sprite.scrub",
        "gallery.lottie.scrub",
        "demo.knob.26",
        "demo.knob.28",
        "demo.knob.34",
        "demo.knob.38",
        "demo.levels.volume",
        "demo.volume",
    ] {
        registry.insert(
            EndpointCategory::Parameter,
            id,
            EndpointDesc::new(ValueKind::Scalar),
        );
    }
    for id in ["shader.energy", "shader.level"] {
        registry.insert(
            EndpointCategory::Model,
            id,
            EndpointDesc::new(ValueKind::Scalar),
        );
    }
    for id in ["vis.next", "vis.previous"] {
        registry.insert(
            EndpointCategory::Command,
            id,
            EndpointDesc::new(ValueKind::Trigger),
        );
    }
    insert_library_endpoints(&mut registry);
    insert_menu_endpoints(&mut registry);
    insert_quality_endpoints(&mut registry);
    insert_page_endpoints(&mut registry);
    for id in [
        "deck.view.zoom",
        "demo.knob.26",
        "demo.knob.28",
        "demo.knob.34",
        "demo.knob.38",
        "demo.volume",
        "demo.cells.segmented",
        "vis.preset",
    ] {
        registry.insert(
            EndpointCategory::Model,
            id,
            EndpointDesc::new(ValueKind::Scalar),
        );
    }
    insert_table_endpoints(&mut registry);
    registry.insert(
        EndpointCategory::Model,
        "demo.levels",
        EndpointDesc::new(ValueKind::Stereo),
    );
    registry
}

/// Everything the gallery pages read for themselves: the words they label
/// their sections with, the poses their objects hold, and the flag each tab
/// answers with.
fn insert_page_endpoints(registry: &mut MapEndpoints) {
    for id in [
        "gallery.label.knobs",
        "gallery.label.meters",
        "gallery.label.toggles",
        "gallery.label.readouts",
        "gallery.label.chips",
        "gallery.label.deck_tags",
        "gallery.label.transport",
        "gallery.label.regular",
        "gallery.label.text",
        "gallery.label.faders",
        "gallery.label.scalar",
        "demo.track.title",
        "demo.track.artist",
        "demo.bpm",
        "demo.key",
        "demo.remain",
        "gallery.footer.deck",
        "gallery.footer.deck_micro",
        "gallery.footer.global_bar",
        "gallery.footer.telemetry",
        "gallery.footer.layout",
        "gallery.footer.tokens_anatomy",
        "vis.preset_index",
        "vis.preset_name",
    ] {
        registry.insert(
            EndpointCategory::Model,
            id,
            EndpointDesc::new(ValueKind::Text),
        );
    }
    for id in ["gallery.scene.one", "gallery.scene.two"] {
        registry.insert(
            EndpointCategory::Model,
            id,
            EndpointDesc::new(ValueKind::Point),
        );
        registry.insert(
            EndpointCategory::Parameter,
            id,
            EndpointDesc::new(ValueKind::Point),
        );
    }
    registry.insert(
        EndpointCategory::Model,
        "gallery.scene.sparked",
        EndpointDesc::new(ValueKind::Bool),
    );
    registry.insert(
        EndpointCategory::Command,
        "gallery.scene.switch",
        EndpointDesc::new(ValueKind::Trigger),
    );
    registry.insert(
        EndpointCategory::Model,
        "gallery.motion.phase",
        EndpointDesc::new(ValueKind::Scalar),
    );
    registry.insert(
        EndpointCategory::Model,
        "gallery.motion.clock",
        EndpointDesc::new(ValueKind::Scalar),
    );
    for id in [
        "gallery.sprite.frame.0",
        "gallery.sprite.frame.1",
        "gallery.sprite.frame.2",
        "gallery.sprite.frame.3",
        "gallery.sprite.frame.4",
        "gallery.sprite.frame.5",
        "gallery.sprite.frame.6",
        "gallery.sprite.frame.7",
        "gallery.sprite.scrub",
        "gallery.lottie.scrub",
    ] {
        registry.insert(
            EndpointCategory::Model,
            id,
            EndpointDesc::new(ValueKind::Scalar),
        );
    }
    for id in [
        "demo.toggle.on",
        "demo.toggle.off",
        "demo.checkbox.on",
        "demo.checkbox.off",
        "demo.chip.active",
        "demo.chip.inactive",
        "demo.deck_tag.master",
        "demo.deck_tag.active",
        "demo.button.play",
        "demo.button.cue",
        "demo.button.sync",
        "vis.badge",
    ] {
        registry.insert(
            EndpointCategory::Model,
            id,
            EndpointDesc::new(ValueKind::Bool),
        );
    }
    for id in [
        "demo.toggle.toggle_on",
        "demo.toggle.toggle_off",
        "demo.checkbox.toggle_on",
        "demo.checkbox.toggle_off",
        "demo.chip.toggle_active",
        "demo.chip.toggle_inactive",
        "demo.button.toggle_play",
        "demo.button.toggle_cue",
        "demo.button.toggle_sync",
    ] {
        registry.insert(
            EndpointCategory::Command,
            id,
            EndpointDesc::new(ValueKind::Trigger),
        );
    }
    for (id, scope) in [
        ("gallery.skin.select", "choice"),
        ("gallery.font.select", "choice"),
        ("gallery.module.collapse", "module"),
    ] {
        registry.insert(
            EndpointCategory::Command,
            id,
            EndpointDesc::new(ValueKind::Trigger).with_scope(scope),
        );
    }
    for skin in builtin::skins() {
        registry.insert(
            EndpointCategory::Model,
            &format!("gallery.skin.{}", skin.id()),
            EndpointDesc::new(ValueKind::Bool),
        );
    }
    for family in FONT_FAMILIES {
        for id in [
            format!("gallery.font.{family}"),
            format!("gallery.font.{family}.hidden"),
        ] {
            registry.insert(
                EndpointCategory::Model,
                &id,
                EndpointDesc::new(ValueKind::Bool),
            );
        }
    }
}

fn insert_table_endpoints(registry: &mut MapEndpoints) {
    registry.insert(
        EndpointCategory::Model,
        "gallery.table.preset",
        EndpointDesc::new(ValueKind::Scalar),
    );
    registry.insert(
        EndpointCategory::Command,
        "gallery.table.select_preset",
        EndpointDesc::new(ValueKind::Index),
    );
    registry.insert(
        EndpointCategory::Command,
        "gallery.table.toggle_column",
        EndpointDesc::new(ValueKind::Trigger).with_scope("column"),
    );
    registry.insert(
        EndpointCategory::Command,
        "gallery.table.reset_columns",
        EndpointDesc::new(ValueKind::Trigger),
    );
    registry.insert(
        EndpointCategory::Parameter,
        "gallery.table.width",
        EndpointDesc::new(ValueKind::Scalar).with_scope("column"),
    );
    for column in consts::table_columns() {
        registry.insert(
            EndpointCategory::Model,
            &format!("gallery.table.columns.{}", column.id()),
            EndpointDesc::new(ValueKind::Bool),
        );
    }
}

fn insert_menu_endpoints(registry: &mut MapEndpoints) {
    for (id, kind) in [
        ("ui.window.can_open", ValueKind::Bool),
        ("ui.prefs.wave_follow", ValueKind::Bool),
        ("ui.prefs.autogain", ValueKind::Bool),
        ("ui.prefs.mono", ValueKind::Bool),
        ("ui.set.recording", ValueKind::Bool),
        ("ui.set.casting", ValueKind::Bool),
        ("ui.window.count", ValueKind::Text),
        ("ui.modules.title", ValueKind::Text),
        ("ui.modules.count", ValueKind::Text),
        ("ui.layouts.active", ValueKind::Text),
        ("ui.set.record_hint", ValueKind::Text),
        ("ui.set.record_time", ValueKind::Text),
        ("ui.set.cast_hint", ValueKind::Text),
        ("gallery.menu.action", ValueKind::Text),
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
        ("gallery.menu.selected", ValueKind::Bool, "row"),
        ("gallery.menu.track", ValueKind::Text, "row"),
        ("gallery.menu.bpm", ValueKind::Text, "row"),
        ("gallery.menu.energy", ValueKind::Scalar, "row"),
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
        "ui.set.toggle_record",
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
        ("gallery.menu.select", "row"),
        ("gallery.menu.queue", "row"),
    ] {
        registry.insert(
            EndpointCategory::Command,
            id,
            EndpointDesc::new(ValueKind::Trigger).with_scope(scope),
        );
    }
    registry.insert(
        EndpointCategory::Command,
        "gallery.menu.load",
        EndpointDesc::new(ValueKind::Trigger)
            .with_scope("deck")
            .with_scope("row"),
    );
}

fn insert_library_endpoints(registry: &mut MapEndpoints) {
    for (id, kind) in [
        ("library.visible_tracks", ValueKind::Table),
        ("library.long_tracks", ValueKind::Table),
        ("library.tree", ValueKind::Tree),
        ("library.breadcrumb", ValueKind::Text),
        ("library.query", ValueKind::Text),
        ("library.scope", ValueKind::Scalar),
        ("ui.preset", ValueKind::Text),
    ] {
        registry.insert(EndpointCategory::Model, id, EndpointDesc::new(kind));
    }
    registry.insert(
        EndpointCategory::Parameter,
        "ui.preset",
        EndpointDesc::new(ValueKind::Text),
    );
    for id in [
        "library.select_scope",
        "library.select_track",
        "library.select_tree_row",
    ] {
        registry.insert(
            EndpointCategory::Command,
            id,
            EndpointDesc::new(ValueKind::Index),
        );
    }
}
