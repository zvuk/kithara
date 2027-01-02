use kithara::{
    signal::SessionFrame,
    ui::render::{Node, ReadValue, Scope},
};
use num_traits::cast::AsPrimitive;

use super::value::Value;

/// The host tempo the bar draws and steps.
#[derive(Clone, Copy)]
pub(super) struct ClockNode<'a> {
    bpm: &'a str,
    tempo: f64,
    session_frame: Option<SessionFrame>,
}

impl<'a> ClockNode<'a> {
    pub(super) const fn new(bpm: &'a str, tempo: f64, session_frame: Option<SessionFrame>) -> Self {
        Self {
            bpm,
            tempo,
            session_frame,
        }
    }
}

impl<'a> Node<'a> for ClockNode<'a> {
    fn child(&self, segment: &str, _scope: Scope<'_>) -> Option<Box<dyn Node<'a> + 'a>> {
        let value = match segment {
            "bpm" => ReadValue::Text(self.bpm),
            "tempo" => ReadValue::Scalar(self.tempo),
            "session_frame" => ReadValue::Scalar(i64::from(self.session_frame?).as_()),
            _ => return None,
        };
        Some(Box::new(Value(value)))
    }
}
