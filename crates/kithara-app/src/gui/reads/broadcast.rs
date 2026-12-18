use kithara::ui::render::{Node, ReadValue, Scope};

use super::value::Value;
use crate::{broadcast::BroadcastBindMode, engine::BroadcastPhase};

pub(super) struct BroadcastNode<'a> {
    url: &'a str,
    available: bool,
    on_air: bool,
    phase: Option<&'a BroadcastPhase>,
    nums: [String; 3],
}

impl<'a> BroadcastNode<'a> {
    pub(super) fn new(on_air: bool, url: &'a str, available: bool) -> Self {
        Self {
            url,
            available,
            on_air,
            phase: None,
            nums: ["0".into(), "0".into(), "0".into()],
        }
    }

    pub(super) fn from_phase(phase: &'a BroadcastPhase, available: bool) -> Self {
        Self {
            url: &phase.url,
            available,
            on_air: phase.is_on_air,
            phase: Some(phase),
            nums: [
                phase.segments.to_string(),
                phase.dropped_samples.to_string(),
                phase.active_listeners.to_string(),
            ],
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
            "lan_enabled" => ReadValue::Bool(
                self.phase
                    .is_some_and(|p| p.bind_mode == BroadcastBindMode::Lan),
            ),
            "segments" => ReadValue::Text(&self.nums[0]),
            "dropped_samples" => ReadValue::Text(&self.nums[1]),
            "active_listeners" => ReadValue::Text(&self.nums[2]),
            "last_error" => ReadValue::Text(
                self.phase
                    .and_then(|p| p.last_error.as_deref())
                    .unwrap_or(""),
            ),
            "qr" => ReadValue::Text(self.phase.map_or("", |p| p.qr_ascii.as_str())),
            _ => return None,
        };
        Some(Box::new(Value(value)))
    }
}
