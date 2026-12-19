use kithara::ui::render::{Node, ReadValue, Scope};

use super::value::Value;
use crate::{broadcast::BroadcastBindMode, engine::BroadcastPhase};

pub(super) struct BroadcastNode<'a> {
    available: bool,
    phase: &'a BroadcastPhase,
    nums: [String; 3],
}

impl<'a> BroadcastNode<'a> {
    pub(super) fn new(phase: &'a BroadcastPhase, available: bool) -> Self {
        Self {
            available,
            phase,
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
            "on_air" => ReadValue::Bool(self.phase.is_on_air),
            "url" => ReadValue::Text(&self.phase.url),
            "hidden" => ReadValue::Bool(!self.available),
            "hint" => ReadValue::Text(if self.phase.is_on_air {
                "AUDIO LIVE"
            } else {
                "OFF"
            }),
            "lan_enabled" => ReadValue::Bool(self.phase.bind_mode == BroadcastBindMode::Lan),
            "segments" => ReadValue::Text(&self.nums[0]),
            "dropped_samples" => ReadValue::Text(&self.nums[1]),
            "active_listeners" => ReadValue::Text(&self.nums[2]),
            "last_error" => ReadValue::Text(self.phase.last_error.as_deref().unwrap_or("")),
            "qr" => ReadValue::Text(&self.phase.qr_ascii),
            _ => return None,
        };
        Some(Box::new(Value(value)))
    }
}
