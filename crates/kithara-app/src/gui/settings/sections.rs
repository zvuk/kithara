//! The core sections the settings window lists, ahead of the plugins.
//!
//! A section is seated only when at least one of its rows has a value in the
//! configuration document, so a section whose feature has no working value yet
//! has no entry here and no document beside it.

/// One core section of the settings window.
pub(in crate::gui) struct Section {
    /// The key the window's slot fills the section under.
    pub(in crate::gui) id: &'static str,
    /// The module document its rows are drawn from.
    pub(in crate::gui) document: &'static str,
    /// The preference keys its rows write, in the order they are seated.
    pub(in crate::gui) keys: &'static [&'static str],
}
