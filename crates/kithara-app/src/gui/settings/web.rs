use super::Outcome;
use crate::document::preferences::Edit;

/// The owner a settings row hands its preferences to, which a web build has
/// none of.
pub(crate) struct Writer;

impl Writer {
    /// The writer a host without an owner has, which records nothing.
    pub(crate) fn detached() -> Self {
        Self
    }

    /// Hands the owner an edit, which a web build has no owner to hand.
    pub(crate) fn edit(&self, _key: &'static str, _edit: Edit) -> u64 {
        0
    }

    /// The answers the owner has sent, which a web build has none of.
    pub(crate) fn drain(&self) -> Vec<Outcome> {
        Vec::new()
    }
}
