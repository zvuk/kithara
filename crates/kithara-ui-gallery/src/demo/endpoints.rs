use kithara_ui::{
    builtin,
    builtin::endpoints,
    registry::{EndpointCategory, EndpointDesc, EndpointRegistry, MapEndpoints, ValueKind},
};

use super::{
    consts,
    pages::{mixer, routing, stress},
    reads::FONT_FAMILIES,
    static_reads,
};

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

/// These endpoints are bound by name in the document shader; since the page is a capture fixture,
/// they hold fixed values rather than animating.
#[must_use]
pub fn registry() -> impl EndpointRegistry {
    let mut registry = MapEndpoints::default();
    insert_deck_endpoints(&mut registry);
    endpoints::insert_builtin_endpoints(&mut registry);
    insert_pivot_endpoints(&mut registry);
    mixer::insert_endpoints(&mut registry);
    routing::insert_endpoints(&mut registry);
    stress::insert_endpoints(&mut registry);
    insert_output_levels(&mut registry);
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
        "demo.levels.volume",
        "demo.volume",
    ]
    .into_iter()
    .chain(consts::KNOBS)
    {
        registry.insert(
            EndpointCategory::Parameter,
            id,
            EndpointDesc::new(ValueKind::Scalar),
        );
    }
    for id in ["demo.knob.reset", "vis.next", "vis.previous"] {
        registry.insert(
            EndpointCategory::Command,
            id,
            EndpointDesc::new(ValueKind::Trigger),
        );
    }
    insert_library_endpoints(&mut registry);
    insert_menu_endpoints(&mut registry);
    insert_page_endpoints(&mut registry);
    for id in [
        "deck.view.zoom",
        "demo.volume",
        "demo.cells.segmented",
        "vis.preset",
    ]
    .into_iter()
    .chain(consts::KNOBS)
    {
        registry.insert(
            EndpointCategory::Model,
            id,
            EndpointDesc::new(ValueKind::Scalar),
        );
    }
    insert_table_endpoints(&mut registry);
    static_reads::insert(&mut registry);
    insert_settings_endpoints(&mut registry);
    registry.insert(
        EndpointCategory::Model,
        "demo.levels",
        EndpointDesc::new(ValueKind::Stereo),
    );
    registry
}

/// Everything gallery pages read: section label words, object poses, and
/// tab flags.
fn insert_page_endpoints(registry: &mut MapEndpoints) {
    for id in [
        "demo.track.title",
        "demo.track.artist",
        "gallery.footer.tokens_anatomy",
        "gallery.fx.name",
        "gallery.fx.caption",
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
        ("gallery.rail.open", "tab"),
        ("gallery.fx.select", "choice"),
    ] {
        registry.insert(
            EndpointCategory::Command,
            id,
            EndpointDesc::new(ValueKind::Trigger).with_scope(scope),
        );
    }
    registry.insert(
        EndpointCategory::Model,
        "gallery.rail.open",
        EndpointDesc::new(ValueKind::Bool).with_scope("tab"),
    );
    registry.insert(
        EndpointCategory::Model,
        "gallery.fx.eq.hidden",
        EndpointDesc::new(ValueKind::Bool),
    );
    registry.insert(
        EndpointCategory::Model,
        "gallery.fx.stands",
        EndpointDesc::new(ValueKind::Bool).with_scope("choice"),
    );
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

fn insert_settings_endpoints(registry: &mut MapEndpoints) {
    registry.insert(
        EndpointCategory::Model,
        "settings.refusal",
        EndpointDesc::new(ValueKind::Text).with_scope("key"),
    );
    registry.insert(
        EndpointCategory::Model,
        "settings.restart_pending_hidden",
        EndpointDesc::new(ValueKind::Bool).with_scope("key"),
    );
    for (key, value, set) in [
        ("sample.switch", Some(ValueKind::Bool), ValueKind::Trigger),
        ("sample.choice", Some(ValueKind::Scalar), ValueKind::Index),
        ("sample.number", Some(ValueKind::Scalar), ValueKind::Scalar),
        ("sample.text", Some(ValueKind::Text), ValueKind::Text),
        ("sample.path", Some(ValueKind::Text), ValueKind::Text),
        ("sample.action", None, ValueKind::Trigger),
        ("sample.list", None, ValueKind::Index),
    ] {
        if let Some(value) = value {
            registry.insert(
                EndpointCategory::Model,
                &format!("settings.value.{key}"),
                EndpointDesc::new(value).with_scope("key"),
            );
        }
        registry.insert(
            EndpointCategory::Telemetry,
            &format!("settings.text.{key}"),
            EndpointDesc::new(ValueKind::Text).with_scope("key"),
        );
        registry.insert(
            EndpointCategory::Command,
            &format!("settings.set.{key}"),
            EndpointDesc::new(set).with_scope("key"),
        );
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
    registry.insert(
        EndpointCategory::Model,
        "gallery.menu.action",
        EndpointDesc::new(ValueKind::Text),
    );
    for (id, kind, scope) in [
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
    for (id, scope) in [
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

#[cfg(test)]
mod tests {
    use kithara_test_utils::kithara;
    use kithara_ui::ids::EndpointId;

    use super::{EndpointCategory, EndpointRegistry, ValueKind, registry};

    #[kithara::test]
    fn gallery_registry_registers_shared_bar_endpoint_ids() {
        let registry = registry();
        for (category, id, expected) in [
            (
                EndpointCategory::Telemetry,
                "engine.load",
                ValueKind::Scalar,
            ),
            (
                EndpointCategory::Telemetry,
                "engine.latency",
                ValueKind::Text,
            ),
            (EndpointCategory::Model, "ui.set.recording", ValueKind::Bool),
            (
                EndpointCategory::Model,
                "ui.set.record_hint",
                ValueKind::Text,
            ),
            (
                EndpointCategory::Model,
                "ui.set.record_time",
                ValueKind::Text,
            ),
            (
                EndpointCategory::Command,
                "ui.set.toggle_record",
                ValueKind::Trigger,
            ),
        ] {
            assert_eq!(
                registry
                    .endpoint(category, &EndpointId(id.into()))
                    .map(|desc| desc.value),
                Some(expected),
                "unexpected bar endpoint registration for {id}"
            );
        }
    }
}
