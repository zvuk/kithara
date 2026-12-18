use kithara::ui::{
    ids::EndpointId,
    registry::{EndpointCategory, EndpointDesc, EndpointRegistry, ValueKind},
};

use crate::document::preferences::{KEYS, Shape};

struct Endpoint {
    scopes: &'static [&'static str],
    id: &'static str,
    category: EndpointCategory,
    value: ValueKind,
}

impl Endpoint {
    const COLUMN: &[&str] = &["source", "column"];
    const DECK: &[&str] = &["deck"];
    const EQ_MODE: &[&str] = &["deck", "bands"];
    const GLOBAL: &[&str] = &[];
    const LAYOUT: &[&str] = &["layout"];
    const MODULE: &[&str] = &["module"];
    const SOURCE: &[&str] = &["source"];
    const VARIANT: &[&str] = &["deck", "variant"];
    const WINDOW: &[&str] = &["window"];

    fn desc(&self) -> EndpointDesc {
        self.scopes
            .iter()
            .fold(EndpointDesc::new(self.value), |desc, scope| {
                desc.with_scope(scope)
            })
    }
}

/// Endpoint table the app documents compile against. Categories follow the
/// binding direction: `Command` for triggers, `Parameter` for read/write
/// scalars, `Telemetry` for engine state, `Model` for host-owned UI state.
static ENDPOINTS: &[Endpoint] = &[
    Endpoint {
        category: EndpointCategory::Model,
        id: "audio.rows",
        value: ValueKind::Table,
        scopes: Endpoint::GLOBAL,
    },
    Endpoint {
        category: EndpointCategory::Telemetry,
        id: "audio.diagnostic",
        value: ValueKind::Text,
        scopes: Endpoint::GLOBAL,
    },
    Endpoint {
        category: EndpointCategory::Command,
        id: "audio.select",
        value: ValueKind::Index,
        scopes: Endpoint::GLOBAL,
    },
    Endpoint {
        category: EndpointCategory::Command,
        id: "audio.refresh",
        value: ValueKind::Trigger,
        scopes: Endpoint::GLOBAL,
    },
    Endpoint {
        category: EndpointCategory::Model,
        id: "ui.module.state",
        value: ValueKind::Text,
        scopes: Endpoint::MODULE,
    },
    Endpoint {
        category: EndpointCategory::Telemetry,
        id: "deck.track.artwork",
        value: ValueKind::Image,
        scopes: Endpoint::DECK,
    },
    Endpoint {
        category: EndpointCategory::Parameter,
        id: "source.column.width",
        value: ValueKind::Scalar,
        scopes: Endpoint::COLUMN,
    },
    Endpoint {
        category: EndpointCategory::Telemetry,
        id: "deck.playback.waveform",
        value: ValueKind::Waveform,
        scopes: Endpoint::DECK,
    },
    Endpoint {
        category: EndpointCategory::Telemetry,
        id: "deck.playback.playing",
        value: ValueKind::Bool,
        scopes: Endpoint::DECK,
    },
    Endpoint {
        category: EndpointCategory::Telemetry,
        id: "deck.playback.synced",
        value: ValueKind::Bool,
        scopes: Endpoint::DECK,
    },
    Endpoint {
        category: EndpointCategory::Telemetry,
        id: "deck.focused",
        value: ValueKind::Bool,
        scopes: Endpoint::DECK,
    },
    Endpoint {
        category: EndpointCategory::Telemetry,
        id: "deck.playback.position_secs",
        value: ValueKind::Scalar,
        scopes: Endpoint::DECK,
    },
    Endpoint {
        category: EndpointCategory::Telemetry,
        id: "deck.playback.duration_secs",
        value: ValueKind::Scalar,
        scopes: Endpoint::DECK,
    },
    Endpoint {
        category: EndpointCategory::Telemetry,
        id: "deck.track.title",
        value: ValueKind::Text,
        scopes: Endpoint::DECK,
    },
    Endpoint {
        category: EndpointCategory::Telemetry,
        id: "deck.track.source_kind",
        value: ValueKind::Text,
        scopes: Endpoint::DECK,
    },
    Endpoint {
        category: EndpointCategory::Telemetry,
        id: "deck.track.key",
        value: ValueKind::Text,
        scopes: Endpoint::DECK,
    },
    Endpoint {
        category: EndpointCategory::Telemetry,
        id: "deck.key.sounding",
        value: ValueKind::Text,
        scopes: Endpoint::DECK,
    },
    Endpoint {
        category: EndpointCategory::Telemetry,
        id: "deck.key.color",
        value: ValueKind::Color,
        scopes: Endpoint::DECK,
    },
    Endpoint {
        category: EndpointCategory::Telemetry,
        id: "deck.track.key_color",
        value: ValueKind::Color,
        scopes: Endpoint::DECK,
    },
    Endpoint {
        category: EndpointCategory::Telemetry,
        id: "deck.key.sounding_hidden",
        value: ValueKind::Bool,
        scopes: Endpoint::DECK,
    },
    Endpoint {
        category: EndpointCategory::Telemetry,
        id: "deck.key.transpose_hidden",
        value: ValueKind::Bool,
        scopes: Endpoint::DECK,
    },
    Endpoint {
        category: EndpointCategory::Telemetry,
        id: "deck.playback.tempo",
        value: ValueKind::Text,
        scopes: Endpoint::DECK,
    },
    Endpoint {
        category: EndpointCategory::Telemetry,
        id: "deck.playback.bpm",
        value: ValueKind::Text,
        scopes: Endpoint::DECK,
    },
    Endpoint {
        category: EndpointCategory::Telemetry,
        id: "deck.playback.remain",
        value: ValueKind::Text,
        scopes: Endpoint::DECK,
    },
    Endpoint {
        category: EndpointCategory::Telemetry,
        id: "deck.track.title",
        value: ValueKind::Text,
        scopes: Endpoint::DECK,
    },
    Endpoint {
        category: EndpointCategory::Command,
        id: "deck.transport.toggle_play",
        value: ValueKind::Trigger,
        scopes: Endpoint::DECK,
    },
    Endpoint {
        category: EndpointCategory::Command,
        id: "deck.transport.toggle_sync",
        value: ValueKind::Trigger,
        scopes: Endpoint::DECK,
    },
    Endpoint {
        category: EndpointCategory::Telemetry,
        id: "deck.key.locked",
        value: ValueKind::Bool,
        scopes: Endpoint::DECK,
    },
    Endpoint {
        category: EndpointCategory::Telemetry,
        id: "deck.key.lock_hidden",
        value: ValueKind::Bool,
        scopes: Endpoint::DECK,
    },
    Endpoint {
        category: EndpointCategory::Command,
        id: "deck.key.toggle_lock",
        value: ValueKind::Trigger,
        scopes: Endpoint::DECK,
    },
    Endpoint {
        category: EndpointCategory::Telemetry,
        id: "deck.key.transpose",
        value: ValueKind::Text,
        scopes: Endpoint::DECK,
    },
    Endpoint {
        category: EndpointCategory::Command,
        id: "deck.key.transpose_up",
        value: ValueKind::Trigger,
        scopes: Endpoint::DECK,
    },
    Endpoint {
        category: EndpointCategory::Command,
        id: "deck.key.transpose_down",
        value: ValueKind::Trigger,
        scopes: Endpoint::DECK,
    },
    Endpoint {
        category: EndpointCategory::Command,
        id: "deck.key.transpose_reset",
        value: ValueKind::Trigger,
        scopes: Endpoint::DECK,
    },
    Endpoint {
        category: EndpointCategory::Command,
        id: "deck.transport.prev",
        value: ValueKind::Trigger,
        scopes: Endpoint::DECK,
    },
    Endpoint {
        category: EndpointCategory::Command,
        id: "deck.transport.next",
        value: ValueKind::Trigger,
        scopes: Endpoint::DECK,
    },
    Endpoint {
        category: EndpointCategory::Command,
        id: "deck.transport.seek_normalized",
        value: ValueKind::Scalar,
        scopes: Endpoint::DECK,
    },
    Endpoint {
        category: EndpointCategory::Parameter,
        id: "deck.tempo.rate",
        value: ValueKind::Scalar,
        scopes: Endpoint::DECK,
    },
    Endpoint {
        category: EndpointCategory::Command,
        id: "deck.tempo.reset",
        value: ValueKind::Trigger,
        scopes: Endpoint::DECK,
    },
    Endpoint {
        category: EndpointCategory::Parameter,
        id: "deck.eq.low",
        value: ValueKind::Scalar,
        scopes: Endpoint::DECK,
    },
    Endpoint {
        category: EndpointCategory::Parameter,
        id: "deck.eq.mid",
        value: ValueKind::Scalar,
        scopes: Endpoint::DECK,
    },
    Endpoint {
        category: EndpointCategory::Parameter,
        id: "deck.eq.high",
        value: ValueKind::Scalar,
        scopes: Endpoint::DECK,
    },
    Endpoint {
        category: EndpointCategory::Parameter,
        id: "deck.eq.low_mid",
        value: ValueKind::Scalar,
        scopes: Endpoint::DECK,
    },
    Endpoint {
        category: EndpointCategory::Parameter,
        id: "deck.eq.high_mid",
        value: ValueKind::Scalar,
        scopes: Endpoint::DECK,
    },
    Endpoint {
        category: EndpointCategory::Model,
        id: "deck.eq.bands",
        value: ValueKind::Scalar,
        scopes: Endpoint::DECK,
    },
    Endpoint {
        category: EndpointCategory::Model,
        id: "deck.eq.selected",
        value: ValueKind::Bool,
        scopes: Endpoint::EQ_MODE,
    },
    Endpoint {
        category: EndpointCategory::Command,
        id: "deck.eq.mode",
        value: ValueKind::Trigger,
        scopes: Endpoint::EQ_MODE,
    },
    Endpoint {
        category: EndpointCategory::Model,
        id: "deck.view.zoom",
        value: ValueKind::Scalar,
        scopes: Endpoint::DECK,
    },
    Endpoint {
        category: EndpointCategory::Command,
        id: "deck.view.zoom_in",
        value: ValueKind::Trigger,
        scopes: Endpoint::DECK,
    },
    Endpoint {
        category: EndpointCategory::Command,
        id: "deck.view.zoom_out",
        value: ValueKind::Trigger,
        scopes: Endpoint::DECK,
    },
    Endpoint {
        category: EndpointCategory::Command,
        id: "deck.queue.load",
        value: ValueKind::Record,
        scopes: Endpoint::DECK,
    },
    Endpoint {
        category: EndpointCategory::Parameter,
        id: "mixer.gain",
        value: ValueKind::Scalar,
        scopes: Endpoint::DECK,
    },
    Endpoint {
        category: EndpointCategory::Parameter,
        id: "mixer.fader",
        value: ValueKind::Scalar,
        scopes: Endpoint::DECK,
    },
    Endpoint {
        category: EndpointCategory::Telemetry,
        id: "mixer.volume",
        value: ValueKind::Stereo,
        scopes: Endpoint::DECK,
    },
    Endpoint {
        category: EndpointCategory::Parameter,
        id: "mixer.muted",
        value: ValueKind::Bool,
        scopes: Endpoint::DECK,
    },
    Endpoint {
        category: EndpointCategory::Parameter,
        id: "mix.crossfader",
        value: ValueKind::Scalar,
        scopes: Endpoint::GLOBAL,
    },
    Endpoint {
        category: EndpointCategory::Command,
        id: "mix.crossfade_duration_unit",
        value: ValueKind::Index,
        scopes: Endpoint::GLOBAL,
    },
    Endpoint {
        category: EndpointCategory::Telemetry,
        id: "mix.crossfade_duration_unit_index",
        value: ValueKind::Scalar,
        scopes: Endpoint::GLOBAL,
    },
    Endpoint {
        category: EndpointCategory::Telemetry,
        id: "mix.crossfade_duration_text",
        value: ValueKind::Text,
        scopes: Endpoint::GLOBAL,
    },
    Endpoint {
        category: EndpointCategory::Parameter,
        id: "mix.crossfade_duration_value",
        value: ValueKind::Scalar,
        scopes: Endpoint::GLOBAL,
    },
    Endpoint {
        category: EndpointCategory::Telemetry,
        id: "player.output.levels",
        value: ValueKind::Stereo,
        scopes: Endpoint::GLOBAL,
    },
    Endpoint {
        category: EndpointCategory::Parameter,
        id: "player.output.volume",
        value: ValueKind::Scalar,
        scopes: Endpoint::GLOBAL,
    },
    Endpoint {
        category: EndpointCategory::Model,
        id: "library.tree",
        value: ValueKind::Tree,
        scopes: Endpoint::GLOBAL,
    },
    Endpoint {
        category: EndpointCategory::Command,
        id: "library.select",
        value: ValueKind::Index,
        scopes: Endpoint::GLOBAL,
    },
    Endpoint {
        category: EndpointCategory::Command,
        id: "library.toggle",
        value: ValueKind::Index,
        scopes: Endpoint::GLOBAL,
    },
    Endpoint {
        category: EndpointCategory::Model,
        id: "library.page",
        value: ValueKind::Text,
        scopes: Endpoint::GLOBAL,
    },
    Endpoint {
        category: EndpointCategory::Model,
        id: "library.add_folder.hidden",
        value: ValueKind::Bool,
        scopes: Endpoint::GLOBAL,
    },
    Endpoint {
        category: EndpointCategory::Command,
        id: "source.select",
        value: ValueKind::Index,
        scopes: Endpoint::SOURCE,
    },
    Endpoint {
        category: EndpointCategory::Model,
        id: "source.rows",
        value: ValueKind::Table,
        scopes: Endpoint::SOURCE,
    },
    Endpoint {
        category: EndpointCategory::Model,
        id: "source.capabilities.can_search",
        value: ValueKind::Bool,
        scopes: Endpoint::SOURCE,
    },
    Endpoint {
        category: EndpointCategory::Model,
        id: "source.capabilities.has_account",
        value: ValueKind::Bool,
        scopes: Endpoint::SOURCE,
    },
    Endpoint {
        category: EndpointCategory::Model,
        id: "source.capabilities.supports_quality",
        value: ValueKind::Bool,
        scopes: Endpoint::SOURCE,
    },
    Endpoint {
        category: EndpointCategory::Model,
        id: "source.capabilities.offline_supported",
        value: ValueKind::Bool,
        scopes: Endpoint::SOURCE,
    },
    Endpoint {
        category: EndpointCategory::Model,
        id: "source.capabilities.search_hidden",
        value: ValueKind::Bool,
        scopes: Endpoint::SOURCE,
    },
    Endpoint {
        category: EndpointCategory::Model,
        id: "source.capabilities.account_hidden",
        value: ValueKind::Bool,
        scopes: Endpoint::SOURCE,
    },
    Endpoint {
        category: EndpointCategory::Model,
        id: "source.capabilities.quality_hidden",
        value: ValueKind::Bool,
        scopes: Endpoint::SOURCE,
    },
    Endpoint {
        category: EndpointCategory::Model,
        id: "source.capabilities.playlist.add_remove",
        value: ValueKind::Bool,
        scopes: Endpoint::SOURCE,
    },
    Endpoint {
        category: EndpointCategory::Model,
        id: "source.capabilities.playlist.reorder",
        value: ValueKind::Bool,
        scopes: Endpoint::SOURCE,
    },
    Endpoint {
        category: EndpointCategory::Model,
        id: "source.capabilities.radio.track",
        value: ValueKind::Bool,
        scopes: Endpoint::SOURCE,
    },
    Endpoint {
        category: EndpointCategory::Model,
        id: "source.capabilities.radio.playlist",
        value: ValueKind::Bool,
        scopes: Endpoint::SOURCE,
    },
    Endpoint {
        category: EndpointCategory::Model,
        id: "source.capabilities.radio.search",
        value: ValueKind::Bool,
        scopes: Endpoint::SOURCE,
    },
    Endpoint {
        category: EndpointCategory::Model,
        id: "source.capabilities.radio.album",
        value: ValueKind::Bool,
        scopes: Endpoint::SOURCE,
    },
    Endpoint {
        category: EndpointCategory::Model,
        id: "source.capabilities.radio.artist",
        value: ValueKind::Bool,
        scopes: Endpoint::SOURCE,
    },
    Endpoint {
        category: EndpointCategory::Model,
        id: "source.fault",
        value: ValueKind::Text,
        scopes: Endpoint::SOURCE,
    },
    Endpoint {
        category: EndpointCategory::Model,
        id: "source.fault.retry_after_known",
        value: ValueKind::Bool,
        scopes: Endpoint::SOURCE,
    },
    Endpoint {
        category: EndpointCategory::Model,
        id: "source.fault.offline",
        value: ValueKind::Bool,
        scopes: Endpoint::SOURCE,
    },
    Endpoint {
        category: EndpointCategory::Model,
        id: "source.fault.kind",
        value: ValueKind::Text,
        scopes: Endpoint::SOURCE,
    },
    Endpoint {
        category: EndpointCategory::Model,
        id: "source.fault.retry_after",
        value: ValueKind::Scalar,
        scopes: Endpoint::SOURCE,
    },
    Endpoint {
        category: EndpointCategory::Model,
        id: "source.fault.recoverable",
        value: ValueKind::Bool,
        scopes: Endpoint::SOURCE,
    },
    Endpoint {
        category: EndpointCategory::Model,
        id: "source.status",
        value: ValueKind::Text,
        scopes: Endpoint::SOURCE,
    },
    Endpoint {
        category: EndpointCategory::Model,
        id: "tempo.map",
        value: ValueKind::PortalMap,
        scopes: Endpoint::GLOBAL,
    },
    Endpoint {
        category: EndpointCategory::Model,
        id: "vis.preset",
        value: ValueKind::Scalar,
        scopes: Endpoint::GLOBAL,
    },
    Endpoint {
        category: EndpointCategory::Model,
        id: "vis.time",
        value: ValueKind::Scalar,
        scopes: Endpoint::GLOBAL,
    },
    Endpoint {
        category: EndpointCategory::Telemetry,
        id: "clock.bpm",
        value: ValueKind::Text,
        scopes: Endpoint::GLOBAL,
    },
    Endpoint {
        category: EndpointCategory::Parameter,
        id: "clock.tempo",
        value: ValueKind::Scalar,
        scopes: Endpoint::GLOBAL,
    },
    Endpoint {
        category: EndpointCategory::Telemetry,
        id: "engine.load",
        value: ValueKind::Scalar,
        scopes: Endpoint::GLOBAL,
    },
    Endpoint {
        category: EndpointCategory::Telemetry,
        id: "broadcast.on_air",
        value: ValueKind::Bool,
        scopes: Endpoint::GLOBAL,
    },
    Endpoint {
        category: EndpointCategory::Telemetry,
        id: "broadcast.url",
        value: ValueKind::Text,
        scopes: Endpoint::GLOBAL,
    },
    Endpoint {
        category: EndpointCategory::Telemetry,
        id: "broadcast.hint",
        value: ValueKind::Text,
        scopes: Endpoint::GLOBAL,
    },
    Endpoint {
        category: EndpointCategory::Telemetry,
        id: "broadcast.hidden",
        value: ValueKind::Bool,
        scopes: Endpoint::GLOBAL,
    },
    Endpoint {
        category: EndpointCategory::Command,
        id: "broadcast.toggle",
        value: ValueKind::Trigger,
        scopes: Endpoint::GLOBAL,
    },
    Endpoint {
        category: EndpointCategory::Telemetry,
        id: "broadcast.lan_enabled",
        value: ValueKind::Bool,
        scopes: Endpoint::GLOBAL,
    },
    Endpoint {
        category: EndpointCategory::Telemetry,
        id: "broadcast.segments",
        value: ValueKind::Text,
        scopes: Endpoint::GLOBAL,
    },
    Endpoint {
        category: EndpointCategory::Telemetry,
        id: "broadcast.dropped_samples",
        value: ValueKind::Text,
        scopes: Endpoint::GLOBAL,
    },
    Endpoint {
        category: EndpointCategory::Telemetry,
        id: "broadcast.active_listeners",
        value: ValueKind::Text,
        scopes: Endpoint::GLOBAL,
    },
    Endpoint {
        category: EndpointCategory::Telemetry,
        id: "broadcast.last_error",
        value: ValueKind::Text,
        scopes: Endpoint::GLOBAL,
    },
    Endpoint {
        category: EndpointCategory::Telemetry,
        id: "broadcast.qr",
        value: ValueKind::Text,
        scopes: Endpoint::GLOBAL,
    },
    Endpoint {
        category: EndpointCategory::Command,
        id: "broadcast.toggle_lan",
        value: ValueKind::Trigger,
        scopes: Endpoint::GLOBAL,
    },
    Endpoint {
        category: EndpointCategory::Command,
        id: "broadcast.copy_url",
        value: ValueKind::Trigger,
        scopes: Endpoint::GLOBAL,
    },
    Endpoint {
        category: EndpointCategory::Telemetry,
        id: "recording.active",
        value: ValueKind::Bool,
        scopes: Endpoint::GLOBAL,
    },
    Endpoint {
        category: EndpointCategory::Telemetry,
        id: "recording.elapsed",
        value: ValueKind::Text,
        scopes: Endpoint::GLOBAL,
    },
    Endpoint {
        category: EndpointCategory::Telemetry,
        id: "recording.bytes",
        value: ValueKind::Text,
        scopes: Endpoint::GLOBAL,
    },
    Endpoint {
        category: EndpointCategory::Telemetry,
        id: "recording.clipped",
        value: ValueKind::Bool,
        scopes: Endpoint::GLOBAL,
    },
    Endpoint {
        category: EndpointCategory::Telemetry,
        id: "recording.gain",
        value: ValueKind::Scalar,
        scopes: Endpoint::GLOBAL,
    },
    Endpoint {
        category: EndpointCategory::Telemetry,
        id: "recording.last_error",
        value: ValueKind::Text,
        scopes: Endpoint::GLOBAL,
    },
    Endpoint {
        category: EndpointCategory::Command,
        id: "recording.toggle",
        value: ValueKind::Trigger,
        scopes: Endpoint::GLOBAL,
    },
    Endpoint {
        category: EndpointCategory::Command,
        id: "recording.cut",
        value: ValueKind::Trigger,
        scopes: Endpoint::GLOBAL,
    },
    Endpoint {
        category: EndpointCategory::Command,
        id: "recording.clear_clip",
        value: ValueKind::Trigger,
        scopes: Endpoint::GLOBAL,
    },
    Endpoint {
        category: EndpointCategory::Command,
        id: "recording.gain.set",
        value: ValueKind::Scalar,
        scopes: Endpoint::GLOBAL,
    },
    Endpoint {
        category: EndpointCategory::Model,
        id: "ui.app.config_path",
        value: ValueKind::Text,
        scopes: Endpoint::GLOBAL,
    },
    Endpoint {
        category: EndpointCategory::Model,
        id: "ui.app.version",
        value: ValueKind::Text,
        scopes: Endpoint::GLOBAL,
    },
    Endpoint {
        category: EndpointCategory::Command,
        id: "ui.window.toggle_full_screen",
        value: ValueKind::Trigger,
        scopes: Endpoint::GLOBAL,
    },
    Endpoint {
        category: EndpointCategory::Command,
        id: "ui.library.add_folder",
        value: ValueKind::Trigger,
        scopes: Endpoint::GLOBAL,
    },
    Endpoint {
        category: EndpointCategory::Model,
        id: "ui.window.active",
        value: ValueKind::Bool,
        scopes: Endpoint::WINDOW,
    },
    Endpoint {
        category: EndpointCategory::Model,
        id: "ui.window.close_hidden",
        value: ValueKind::Bool,
        scopes: Endpoint::WINDOW,
    },
    Endpoint {
        category: EndpointCategory::Model,
        id: "ui.window.chrome_hidden",
        value: ValueKind::Bool,
        scopes: Endpoint::WINDOW,
    },
    Endpoint {
        category: EndpointCategory::Model,
        id: "ui.window.title",
        value: ValueKind::Text,
        scopes: Endpoint::WINDOW,
    },
    Endpoint {
        category: EndpointCategory::Model,
        id: "ui.window.caption",
        value: ValueKind::Text,
        scopes: Endpoint::WINDOW,
    },
    Endpoint {
        category: EndpointCategory::Model,
        id: "ui.window.count",
        value: ValueKind::Text,
        scopes: Endpoint::GLOBAL,
    },
    Endpoint {
        category: EndpointCategory::Model,
        id: "ui.modules.count",
        value: ValueKind::Text,
        scopes: Endpoint::GLOBAL,
    },
    Endpoint {
        category: EndpointCategory::Model,
        id: "ui.module.on",
        value: ValueKind::Bool,
        scopes: Endpoint::MODULE,
    },
    Endpoint {
        category: EndpointCategory::Model,
        id: "ui.module.hidden",
        value: ValueKind::Bool,
        scopes: Endpoint::MODULE,
    },
    Endpoint {
        category: EndpointCategory::Command,
        id: "ui.module.toggle",
        value: ValueKind::Trigger,
        scopes: Endpoint::MODULE,
    },
    Endpoint {
        category: EndpointCategory::Model,
        id: "ui.layouts.active",
        value: ValueKind::Text,
        scopes: Endpoint::GLOBAL,
    },
    Endpoint {
        category: EndpointCategory::Model,
        id: "ui.layout.selected",
        value: ValueKind::Bool,
        scopes: Endpoint::LAYOUT,
    },
    Endpoint {
        category: EndpointCategory::Command,
        id: "ui.layout.apply",
        value: ValueKind::Trigger,
        scopes: Endpoint::LAYOUT,
    },
    Endpoint {
        category: EndpointCategory::Model,
        id: "deck.stream.quality",
        value: ValueKind::Text,
        scopes: Endpoint::DECK,
    },
    Endpoint {
        category: EndpointCategory::Telemetry,
        id: "deck.stream.quality_hidden",
        value: ValueKind::Bool,
        scopes: Endpoint::DECK,
    },
    Endpoint {
        category: EndpointCategory::Telemetry,
        id: "deck.stream.error_hidden",
        value: ValueKind::Bool,
        scopes: Endpoint::DECK,
    },
    Endpoint {
        category: EndpointCategory::Telemetry,
        id: "deck.stream.quality_ready",
        value: ValueKind::Bool,
        scopes: Endpoint::DECK,
    },
    Endpoint {
        category: EndpointCategory::Telemetry,
        id: "deck.stream.auto_hidden",
        value: ValueKind::Bool,
        scopes: Endpoint::DECK,
    },
    Endpoint {
        category: EndpointCategory::Model,
        id: "deck.stream.variant_active",
        value: ValueKind::Bool,
        scopes: Endpoint::VARIANT,
    },
    Endpoint {
        category: EndpointCategory::Telemetry,
        id: "deck.stream.variant_hidden",
        value: ValueKind::Bool,
        scopes: Endpoint::VARIANT,
    },
    Endpoint {
        category: EndpointCategory::Telemetry,
        id: "deck.stream.variant_label",
        value: ValueKind::Text,
        scopes: Endpoint::VARIANT,
    },
    Endpoint {
        category: EndpointCategory::Telemetry,
        id: "deck.stream.variant_sub",
        value: ValueKind::Text,
        scopes: Endpoint::VARIANT,
    },
    Endpoint {
        category: EndpointCategory::Command,
        id: "deck.stream.select_variant",
        value: ValueKind::Trigger,
        scopes: Endpoint::VARIANT,
    },
];

#[cfg(test)]
pub(in crate::gui) fn readable_endpoints()
-> impl Iterator<Item = (&'static str, &'static [&'static str])> {
    ENDPOINTS
        .iter()
        .filter(|endpoint| endpoint.category != EndpointCategory::Command)
        .map(|endpoint| (endpoint.id, endpoint.scopes))
}

#[cfg(all(test, feature = "masonry"))]
pub(in crate::gui) fn readable_kind(id: &str) -> Option<ValueKind> {
    ENDPOINTS
        .iter()
        .find(|endpoint| endpoint.category != EndpointCategory::Command && endpoint.id == id)
        .map(|endpoint| endpoint.value)
}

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
        Shape::Choice(_) | Shape::Integer => ValueKind::Scalar,
    }
}

/// What a row of this key's shape writes.
const fn write_kind(shape: Shape) -> ValueKind {
    match shape {
        Shape::Switch => ValueKind::Trigger,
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
