use serde_yaml_ng::Value;
use tracing::error;

use crate::document::PreferenceWriter;

/// The owner a settings row hands its preferences to.
pub(in crate::gui) struct Writer(Option<PreferenceWriter>);

impl Writer {
    pub(in crate::gui) fn new(writer: Option<PreferenceWriter>) -> Self {
        Self(writer)
    }

    /// Queues a preference the document has already admitted.
    pub(in crate::gui) fn set(&self, key: &str, value: &Value) {
        let Some(writer) = &self.0 else {
            return;
        };
        if let Err(error) = writer.set(key, value.clone()) {
            error!(%error, key, "settings preference write refused");
        }
    }

    /// Queues the removal of a preference.
    pub(in crate::gui) fn clear(&self, key: &str) {
        let Some(writer) = &self.0 else {
            return;
        };
        if let Err(error) = writer.clear(key) {
            error!(%error, key, "settings preference clear refused");
        }
    }
}
