use kithara::ui::render::{Node, ReadValue, Scope};

use super::value::Value;
use crate::recording::RecordingPhase;

/// What the menu reads about the live recording session.
pub(super) struct RecordingNode<'a> {
    active: bool,
    elapsed: &'a str,
    bytes: String,
    clipped: bool,
    gain: f64,
    last_error: &'a str,
}

impl<'a> RecordingNode<'a> {
    pub(super) fn new(phase: &'a RecordingPhase) -> Self {
        Self {
            active: phase.is_recording,
            elapsed: &phase.elapsed,
            bytes: phase.bytes_written.to_string(),
            clipped: phase.clipped,
            gain: f64::from(phase.pre_gain),
            last_error: phase.last_error.as_deref().unwrap_or(""),
        }
    }
}

impl<'a, 'b: 'a> Node<'a> for &'a RecordingNode<'b> {
    fn child(&self, segment: &str, _scope: Scope<'_>) -> Option<Box<dyn Node<'a> + 'a>> {
        let value = match segment {
            "active" => ReadValue::Bool(self.active),
            "elapsed" => ReadValue::Text(self.elapsed),
            "bytes" => ReadValue::Text(&self.bytes),
            "clipped" => ReadValue::Bool(self.clipped),
            "gain" => ReadValue::Scalar(self.gain),
            "last_error" => ReadValue::Text(self.last_error),
            _ => return None,
        };
        Some(Box::new(Value(value)))
    }
}
