use kithara::ui::registry::{EndpointCategory, EndpointDesc, ValueKind};

pub(super) struct Endpoint {
    scopes: &'static [&'static str],
    pub(super) id: &'static str,
    pub(super) category: EndpointCategory,
    value: ValueKind,
}

impl Endpoint {
    const COLUMN: &[&str] = &["source", "column"];
    const DECK: &[&str] = &["deck"];
    const EQ_MODE: &[&str] = &["deck", "bands"];
    const GLOBAL: &[&str] = &[];
    const LAYOUT: &[&str] = &["layout"];
    const MODULE: &[&str] = &["module"];
    const PARAM: &[&str] = &["slot", "param"];
    const ROUTE: &[&str] = &["deck", "slot"];
    const SLOT: &[&str] = &["slot"];
    const SLOT_CHOICE: &[&str] = &["slot", "choice"];
    const SLOT_CONTROL: &[&str] = &["slot", "choice", "param"];
    const SOURCE: &[&str] = &["source"];
    const STAGE: &[&str] = &["deck", "stage"];
    const VARIANT: &[&str] = &["deck", "variant"];
    const WINDOW: &[&str] = &["window"];

    const fn command(id: &'static str, value: ValueKind) -> Self {
        Self {
            id,
            value,
            scopes: Self::GLOBAL,
            category: EndpointCategory::Command,
        }
    }

    const fn deck_command(id: &'static str, value: ValueKind) -> Self {
        Self {
            id,
            value,
            scopes: Self::DECK,
            category: EndpointCategory::Command,
        }
    }

    const fn deck_tl(id: &'static str, value: ValueKind) -> Self {
        Self::tel(id, value, Self::DECK)
    }

    pub(super) fn desc(&self) -> EndpointDesc {
        self.scopes
            .iter()
            .fold(EndpointDesc::new(self.value), |desc, scope| {
                desc.with_scope(scope)
            })
    }

    const fn model(id: &'static str, value: ValueKind) -> Self {
        Self {
            id,
            value,
            scopes: Self::GLOBAL,
            category: EndpointCategory::Model,
        }
    }

    const fn scalar(id: &'static str, scopes: &'static [&'static str]) -> Self {
        Self {
            id,
            scopes,
            value: ValueKind::Scalar,
            category: EndpointCategory::Parameter,
        }
    }

    const fn stage_tl(id: &'static str, value: ValueKind) -> Self {
        Self::tel(id, value, Self::STAGE)
    }

    const fn tel(id: &'static str, value: ValueKind, scopes: &'static [&'static str]) -> Self {
        Self {
            id,
            value,
            scopes,
            category: EndpointCategory::Telemetry,
        }
    }

    const fn telemetry(id: &'static str, value: ValueKind) -> Self {
        Self {
            id,
            value,
            scopes: Self::GLOBAL,
            category: EndpointCategory::Telemetry,
        }
    }
}

/// Endpoint table the app documents compile against. Categories follow the
/// binding direction: `Command` for triggers, `Parameter` for read/write
/// scalars, `Telemetry` for engine state, `Model` for host-owned UI state.
pub(super) static ENDPOINTS: &[Endpoint] = &[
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
    Endpoint::deck_tl("deck.playback.sync_requested", ValueKind::Bool),
    Endpoint::deck_tl("deck.playback.sync_status", ValueKind::Text),
    Endpoint::deck_tl("deck.playback.actual_available", ValueKind::Bool),
    Endpoint::deck_tl("deck.playback.seek_pending", ValueKind::Bool),
    Endpoint::deck_tl("deck.playback.transition_superseded", ValueKind::Bool),
    Endpoint::deck_tl("deck.playback.requested_position_secs", ValueKind::Scalar),
    Endpoint::telemetry("clock.session_frame", ValueKind::Scalar),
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
    Endpoint::scalar("mixer.gain", Endpoint::DECK),
    Endpoint::scalar("mixer.fader", Endpoint::DECK),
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
    Endpoint::scalar("mix.crossfader", Endpoint::GLOBAL),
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
    Endpoint::scalar("mix.crossfade_duration_value", Endpoint::GLOBAL),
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
    Endpoint::telemetry("broadcast.lan_enabled", ValueKind::Bool),
    Endpoint::telemetry("broadcast.segments", ValueKind::Text),
    Endpoint::telemetry("broadcast.dropped_samples", ValueKind::Text),
    Endpoint::telemetry("broadcast.active_listeners", ValueKind::Text),
    Endpoint::telemetry("broadcast.last_error", ValueKind::Text),
    Endpoint::telemetry("broadcast.qr", ValueKind::Text),
    Endpoint::command("broadcast.toggle_lan", ValueKind::Trigger),
    Endpoint::command("broadcast.copy_url", ValueKind::Trigger),
    Endpoint::telemetry("recording.active", ValueKind::Bool),
    Endpoint::telemetry("recording.elapsed", ValueKind::Text),
    Endpoint::telemetry("recording.idle", ValueKind::Bool),
    Endpoint::telemetry("recording.bar_timer", ValueKind::Text),
    Endpoint::telemetry("recording.timer", ValueKind::Text),
    Endpoint::telemetry("recording.action", ValueKind::Text),
    Endpoint::telemetry("recording.title", ValueKind::Text),
    Endpoint::telemetry("recording.size", ValueKind::Text),
    Endpoint::telemetry("recording.levels", ValueKind::Stereo),
    Endpoint::telemetry("recording.gain_caption", ValueKind::Text),
    Endpoint {
        category: EndpointCategory::Parameter,
        id: "recording.gain_travel",
        value: ValueKind::Scalar,
        scopes: Endpoint::GLOBAL,
    },
    Endpoint::command("recording.gain_reset", ValueKind::Trigger),
    Endpoint::telemetry("recording.bytes", ValueKind::Text),
    Endpoint::telemetry("recording.clipped", ValueKind::Bool),
    Endpoint::telemetry("recording.gain", ValueKind::Scalar),
    Endpoint::telemetry("recording.last_error", ValueKind::Text),
    Endpoint::command("recording.toggle", ValueKind::Trigger),
    Endpoint::command("recording.cut", ValueKind::Trigger),
    Endpoint::command("recording.clear_clip", ValueKind::Trigger),
    Endpoint::command("recording.gain.set", ValueKind::Scalar),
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
    Endpoint::model("ui.notice.hidden", ValueKind::Bool),
    Endpoint::model("ui.notice.text", ValueKind::Text),
    Endpoint::command("ui.notice.dismiss", ValueKind::Trigger),
    Endpoint::model("ui.open_url.open", ValueKind::Bool),
    Endpoint::command("ui.open_url.show", ValueKind::Trigger),
    Endpoint::command("ui.open_url.close", ValueKind::Trigger),
    Endpoint::model("ui.open_url.input", ValueKind::Text),
    Endpoint::command("ui.open_url.set_input", ValueKind::Text),
    Endpoint::model("ui.open_url.error_hidden", ValueKind::Bool),
    Endpoint::model("ui.open_url.error", ValueKind::Text),
    Endpoint::model("ui.open_url.deck_a", ValueKind::Bool),
    Endpoint::model("ui.open_url.deck_b", ValueKind::Bool),
    Endpoint::deck_command("ui.open_url.select_deck", ValueKind::Trigger),
    Endpoint::model("ui.open_url.recent", ValueKind::Table),
    Endpoint::command("ui.open_url.select_recent", ValueKind::Index),
    Endpoint::command("ui.open_url.submit", ValueKind::Trigger),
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
    Endpoint::model("ui.band.front", ValueKind::Text),
    Endpoint::model("ui.band.rail_hidden", ValueKind::Bool),
    Endpoint {
        category: EndpointCategory::Model,
        id: "ui.band.selected",
        value: ValueKind::Bool,
        scopes: Endpoint::MODULE,
    },
    Endpoint {
        category: EndpointCategory::Command,
        id: "ui.band.select",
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
    Endpoint::telemetry("master.limiter.enabled", ValueKind::Bool),
    Endpoint::command("master.limiter.toggle", ValueKind::Trigger),
    Endpoint {
        category: EndpointCategory::Parameter,
        id: "master.limiter.ceiling",
        value: ValueKind::Scalar,
        scopes: Endpoint::GLOBAL,
    },
    Endpoint::command("master.limiter.ceiling_reset", ValueKind::Trigger),
    Endpoint::telemetry("master.limiter.reducing", ValueKind::Bool),
    Endpoint::telemetry("master.limiter.caption", ValueKind::Text),
    Endpoint::telemetry("master.limiter.caption_title", ValueKind::Text),
    Endpoint::telemetry("master.limiter.ceiling_title", ValueKind::Text),
    Endpoint::telemetry("master.limiter.protection", ValueKind::Text),
    Endpoint::telemetry("master.limiter.protection_title", ValueKind::Text),
    Endpoint::deck_tl("mixer.active", ValueKind::Bool),
    Endpoint::tel("mixer.unavailable", ValueKind::Bool, Endpoint::ROUTE),
    Endpoint::scalar("mixer.route", Endpoint::ROUTE),
    Endpoint::scalar("mixer.filter", Endpoint::DECK),
    Endpoint::model("rack.slot", ValueKind::Scalar),
    Endpoint::tel("rack.selected", ValueKind::Bool, Endpoint::SLOT),
    Endpoint::tel("rack.caption", ValueKind::Text, Endpoint::PARAM),
    Endpoint::tel("rack.absent", ValueKind::Bool, Endpoint::PARAM),
    Endpoint {
        category: EndpointCategory::Command,
        id: "rack.select",
        value: ValueKind::Trigger,
        scopes: Endpoint::SLOT,
    },
    Endpoint::scalar("rack.control", Endpoint::PARAM),
    Endpoint::tel("master.slot.hidden", ValueKind::Bool, Endpoint::SLOT),
    Endpoint::tel("master.slot.on", ValueKind::Bool, Endpoint::SLOT),
    Endpoint::tel("master.slot.name", ValueKind::Text, Endpoint::SLOT),
    Endpoint::tel("master.slot.title", ValueKind::Text, Endpoint::SLOT),
    Endpoint::tel(
        "master.slot.selected",
        ValueKind::Bool,
        Endpoint::SLOT_CHOICE,
    ),
    Endpoint::tel("master.slot.absent", ValueKind::Bool, Endpoint::SLOT_CHOICE),
    Endpoint {
        category: EndpointCategory::Command,
        id: "master.slot.toggle",
        value: ValueKind::Trigger,
        scopes: Endpoint::SLOT,
    },
    Endpoint {
        category: EndpointCategory::Command,
        id: "master.slot.select",
        value: ValueKind::Trigger,
        scopes: Endpoint::SLOT_CHOICE,
    },
    Endpoint {
        category: EndpointCategory::Parameter,
        id: "master.slot.control",
        value: ValueKind::Scalar,
        scopes: Endpoint::SLOT_CONTROL,
    },
    Endpoint {
        category: EndpointCategory::Command,
        id: "master.slot.control_reset",
        value: ValueKind::Trigger,
        scopes: Endpoint::SLOT_CONTROL,
    },
    Endpoint::deck_tl("deck.signal_path.hidden", ValueKind::Bool),
    Endpoint::deck_tl("deck.signal_path.clean", ValueKind::Bool),
    Endpoint::deck_tl("deck.signal_path.unverified", ValueKind::Bool),
    Endpoint::deck_tl("deck.signal_path.verdict", ValueKind::Text),
    Endpoint::deck_tl("deck.signal_path.summary", ValueKind::Text),
    Endpoint::deck_tl("deck.signal_path.stage_count", ValueKind::Scalar),
    Endpoint::stage_tl("deck.signal_path.stage_hidden", ValueKind::Bool),
    Endpoint::stage_tl("deck.signal_path.stage_active", ValueKind::Bool),
    Endpoint::stage_tl("deck.signal_path.stage_bypassed", ValueKind::Bool),
    Endpoint::stage_tl("deck.signal_path.stage_label", ValueKind::Text),
    Endpoint::stage_tl("deck.signal_path.stage_detail", ValueKind::Text),
    Endpoint::stage_tl("deck.signal_path.stage_status", ValueKind::Text),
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
