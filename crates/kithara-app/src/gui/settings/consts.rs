//! The names and the table the settings window's owner answers from.

use super::sections::Section;

pub(crate) const SECTIONS: &[Section] = &[
    Section {
        id: "audio",
        document: "modules/settings/audio.kmodule.ron",
        keys: &[
            "app.sample_rate",
            "app.output_block_frames",
            "limiter.release_ms",
            "limiter.lookahead_ms",
            "app.recording_split_frames",
        ],
    },
    #[cfg(feature = "broadcast")]
    Section {
        id: "settings-broadcast",
        document: "modules/settings/broadcast.kmodule.ron",
        keys: &[
            "broadcast.bit_rate",
            "broadcast.window",
            "broadcast.segment_target",
            "broadcast.bind",
        ],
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
