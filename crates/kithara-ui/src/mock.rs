pub use crate::registry::MapEndpoints;
use crate::{
    builtin::endpoints::insert_builtin_endpoints,
    registry::{EndpointCategory, EndpointDesc, ValueKind},
};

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
    insert_builtin_endpoints(&mut registry);
    registry
}

#[cfg(test)]
mod tests {
    use kithara_test_utils::kithara;

    use super::{insert_builtin_endpoints, player_registry};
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

        let mut shared = MapEndpoints::default();
        insert_builtin_endpoints(&mut shared);
        assert!(
            shared
                .endpoint(EndpointCategory::Model, &EndpointId("clock.bpm".into()))
                .is_some()
        );
        assert!(
            shared
                .endpoint(
                    EndpointCategory::Model,
                    &EndpointId("deck.stream.quality".into()),
                )
                .is_some()
        );
        assert!(
            shared
                .endpoint(
                    EndpointCategory::Command,
                    &EndpointId("ui.window.open".into()),
                )
                .is_some()
        );
        assert!(
            shared
                .endpoint(
                    EndpointCategory::Telemetry,
                    &EndpointId("engine.load".into()),
                )
                .is_some()
        );
        assert!(
            shared
                .endpoint(
                    EndpointCategory::Command,
                    &EndpointId("ui.set.toggle_record".into()),
                )
                .is_some()
        );
    }
}
