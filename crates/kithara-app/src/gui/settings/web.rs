use serde_yaml_ng::Value;

/// The owner a settings row hands its preferences to, which a web build has
/// none of.
pub(in crate::gui) struct Writer;

impl Writer {
    pub(in crate::gui) fn new() -> Self {
        Self
    }

    pub(in crate::gui) fn set(&self, _key: &str, _value: &Value) {}

    pub(in crate::gui) fn clear(&self, _key: &str) {}
}
