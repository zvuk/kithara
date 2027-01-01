//! The document keys the settings window can write.

use super::{
    ApplyClass,
    keys::{Key, Leaf, Shape},
};

/// The keys the settings window can write. A key that is not listed here is
/// refused by the store, so a row can only seat a value the app owns.
pub(crate) const KEYS: &[Key] = &[
    Key {
        key: "limiter.release_ms",
        class: ApplyClass::NextStart,
        shape: Shape::Integer,
        default: Leaf::Int(50),
    },
    Key {
        key: "limiter.lookahead_ms",
        class: ApplyClass::NextStart,
        shape: Shape::Integer,
        default: Leaf::Int(0),
    },
    Key {
        key: "app.recording_split_frames",
        class: ApplyClass::NextStart,
        shape: Shape::Integer,
        default: Leaf::Int(0),
    },
    #[cfg(feature = "broadcast")]
    Key {
        key: "broadcast.bit_rate",
        class: ApplyClass::NextStart,
        shape: Shape::Integer,
        default: Leaf::Int(128_000),
    },
    #[cfg(feature = "broadcast")]
    Key {
        key: "broadcast.window",
        class: ApplyClass::NextStart,
        shape: Shape::Integer,
        default: Leaf::Int(6),
    },
    #[cfg(feature = "broadcast")]
    Key {
        key: "broadcast.segment_target",
        class: ApplyClass::NextStart,
        shape: Shape::Text,
        default: Leaf::Text("4s"),
    },
    #[cfg(feature = "broadcast")]
    Key {
        key: "broadcast.bind",
        class: ApplyClass::NextStart,
        shape: Shape::Text,
        default: Leaf::Text("127.0.0.1:0"),
    },
    Key {
        key: "app.sample_rate",
        class: ApplyClass::NextStart,
        shape: Shape::Choice(&[Leaf::Int(44_100), Leaf::Int(48_000), Leaf::Int(96_000)]),
        default: Leaf::Int(44_100),
    },
    Key {
        key: "app.output_block_frames",
        class: ApplyClass::NextStart,
        shape: Shape::Choice(&[
            Leaf::Unset,
            Leaf::Int(64),
            Leaf::Int(128),
            Leaf::Int(256),
            Leaf::Int(512),
            Leaf::Int(1024),
        ]),
        default: Leaf::Unset,
    },
    Key {
        key: "queue.action_at_item_end",
        class: ApplyClass::NextStart,
        shape: Shape::Choice(&[
            Leaf::Text("Advance"),
            Leaf::Text("Pause"),
            Leaf::Text("None"),
        ]),
        default: Leaf::Text("Advance"),
    },
    Key {
        key: "queue.playback_order",
        class: ApplyClass::NextStart,
        shape: Shape::Choice(&[Leaf::Text("Sequential"), Leaf::Text("Shuffle")]),
        default: Leaf::Text("Sequential"),
    },
    Key {
        key: "queue.max_concurrent_loads",
        class: ApplyClass::NextStart,
        shape: Shape::Integer,
        default: Leaf::Int(3),
    },
    Key {
        key: "queue.max_history_size",
        class: ApplyClass::NextStart,
        shape: Shape::Integer,
        default: Leaf::Int(100),
    },
    Key {
        key: "queue.settings.gapless",
        class: ApplyClass::NextStart,
        shape: Shape::Switch,
        default: Leaf::Bool(false),
    },
    Key {
        key: "app.waveform_fold",
        class: ApplyClass::NextStart,
        shape: Shape::Integer,
        default: Leaf::Int(1),
    },
    Key {
        key: "app.eq_bands",
        class: ApplyClass::Now,
        shape: Shape::Choice(&[Leaf::Int(3), Leaf::Int(4)]),
        default: Leaf::Int(3),
    },
];
