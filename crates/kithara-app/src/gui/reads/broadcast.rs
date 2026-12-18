use kithara::ui::render::{Node, ReadValue, Scope};

use super::value::Value;
use crate::{broadcast::BroadcastBindMode, engine::BroadcastPhase};

/// What the bar cell reads about the live stream.
pub(super) struct BroadcastNode<'a> {
    url: &'a str,
    available: bool,
    on_air: bool,
    lan_enabled: bool,
    segments: String,
    dropped_samples: String,
    active_listeners: String,
    last_error: &'a str,
    qr: &'a str,
}

impl<'a> BroadcastNode<'a> {
    pub(super) fn new(on_air: bool, url: &'a str, available: bool) -> Self {
        Self {
            url,
            available,
            on_air,
            lan_enabled: false,
            segments: String::from("0"),
            dropped_samples: String::from("0"),
            active_listeners: String::from("0"),
            last_error: "",
            qr: "",
        }
    }

    pub(super) fn from_phase(phase: &'a BroadcastPhase, available: bool) -> Self {
        Self {
            url: &phase.url,
            available,
            on_air: phase.is_on_air,
            lan_enabled: phase.bind_mode == BroadcastBindMode::Lan,
            segments: phase.segments.to_string(),
            dropped_samples: phase.dropped_samples.to_string(),
            active_listeners: phase.active_listeners.to_string(),
            last_error: phase.last_error.as_deref().unwrap_or(""),
            qr: &phase.qr_ascii,
        }
    }
}

impl<'a, 'b: 'a> Node<'a> for &'a BroadcastNode<'b> {
    fn child(&self, segment: &str, _scope: Scope<'_>) -> Option<Box<dyn Node<'a> + 'a>> {
        let value = match segment {
            "on_air" => ReadValue::Bool(self.on_air),
            "url" => ReadValue::Text(self.url),
            "hidden" => ReadValue::Bool(!self.available),
            "hint" => ReadValue::Text(if self.on_air { "AUDIO LIVE" } else { "OFF" }),
            "lan_enabled" => ReadValue::Bool(self.lan_enabled),
            "segments" => ReadValue::Text(&self.segments),
            "dropped_samples" => ReadValue::Text(&self.dropped_samples),
            "active_listeners" => ReadValue::Text(&self.active_listeners),
            "last_error" => ReadValue::Text(self.last_error),
            "qr" => ReadValue::Text(self.qr),
            _ => return None,
        };
        Some(Box::new(Value(value)))
    }
}
