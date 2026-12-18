use kithara::ui::render::{Node, ReadValue, Scope};

use super::value::Value;
use crate::recording::RecordingPhase;

pub(super) struct RecordingNode<'a> {
    phase: &'a RecordingPhase,
    bytes: String,
}

impl<'a> RecordingNode<'a> {
    pub(super) fn new(phase: &'a RecordingPhase) -> Self {
        Self {
            phase,
            bytes: phase.bytes_written.to_string(),
        }
    }
}

impl<'a, 'b: 'a> Node<'a> for &'a RecordingNode<'b> {
    fn child(&self, segment: &str, _scope: Scope<'_>) -> Option<Box<dyn Node<'a> + 'a>> {
        let value = match segment {
            "active" => ReadValue::Bool(self.phase.is_recording),
            "elapsed" => ReadValue::Text(&self.phase.elapsed),
            "bytes" => ReadValue::Text(&self.bytes),
            "clipped" => ReadValue::Bool(self.phase.clipped),
            "gain" => ReadValue::Scalar(f64::from(self.phase.pre_gain)),
            "last_error" => ReadValue::Text(self.phase.last_error.as_deref().unwrap_or("")),
            _ => return None,
        };
        Some(Box::new(Value(value)))
    }
}
