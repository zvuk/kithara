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

/// The seated sections, in the order the window lists them.
pub(in crate::gui) const SECTIONS: &[Section] = &[
    Section {
        id: "settings-audio",
        document: "modules/settings/audio.kmodule.ron",
        keys: &["app.sample_rate", "app.output_block_frames"],
    },
    Section {
        id: "settings-queue",
        document: "modules/settings/queue.kmodule.ron",
        keys: &[
            "queue.action_at_item_end",
            "queue.playback_order",
            "queue.max_concurrent_loads",
            "queue.max_history_size",
        ],
    },
    Section {
        id: "settings-transport",
        document: "modules/settings/transport.kmodule.ron",
        keys: &["queue.settings.gapless"],
    },
    Section {
        id: "settings-decks",
        document: "modules/settings/decks.kmodule.ron",
        keys: &["app.waveform_fold"],
    },
    Section {
        id: "settings-mixer",
        document: "modules/settings/mixer.kmodule.ron",
        keys: &["app.eq_bands"],
    },
];

/// The section the window opens on, which is the first one that seats a row.
pub(in crate::gui) fn opening() -> &'static str {
    SECTIONS
        .iter()
        .find(|section| !section.keys.is_empty())
        .map_or(SECTIONS[0].id, |section| section.id)
}
