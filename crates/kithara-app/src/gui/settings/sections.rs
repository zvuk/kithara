//! The core sections the settings window lists, ahead of the plugins.
//!
//! A section appears only when at least one row has a config document value.
//! Sections without a working value stay absent with no document beside them.

/// One core section of the settings window.
pub(in crate::gui) struct Section {
    /// The key the window's slot fills the section under.
    pub(in crate::gui) id: &'static str,
    /// The module document its rows are drawn from.
    pub(in crate::gui) document: &'static str,
    /// The preference keys its rows write, in the order they are seated.
    pub(in crate::gui) keys: &'static [&'static str],
}
