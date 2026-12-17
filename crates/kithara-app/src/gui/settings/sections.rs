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

/// The section the window opens on, which is the first one that seats a row.
pub(in crate::gui) fn opening() -> &'static str {
    super::consts::SECTIONS
        .iter()
        .find(|section| !section.keys.is_empty())
        .map_or(super::consts::SECTIONS[0].id, |section| section.id)
}
