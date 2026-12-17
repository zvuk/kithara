use serde_yaml_ng::Value;

/// The owner a settings row hands its preferences to, which a web build has
/// none of.
#[derive(Default)]
pub(crate) struct Writer;

impl Writer {
    pub(crate) fn set(&self, _key: &str, _value: &Value) {}

    pub(crate) fn clear(&self, _key: &str) {}
}
