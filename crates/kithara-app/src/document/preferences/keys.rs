use super::ApplyClass;

/// What a document key's value looks like. It decides which control a row
/// binds and how a write is spelled into the document.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Shape {
    /// A boolean a switch row toggles.
    Switch,
    /// One of these values, offered by a segmented row in this order.
    Choice(&'static [Leaf]),
    /// A whole number a number row steps and types.
    Integer,
}

/// One value a [`Shape::Choice`] offers, as the document spells it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Leaf {
    Text(&'static str),
    Int(u64),
}

/// An admitted document key, the shape of its value and when a write to it
/// takes effect.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Key {
    pub(crate) key: &'static str,
    pub(crate) class: ApplyClass,
    pub(crate) shape: Shape,
}

/// The keys the settings window may write. A key that is not listed here is
/// refused by the store, so a row can only seat a value the app owns.
pub(crate) const KEYS: &[Key] = &[
    Key {
        key: "app.sample_rate",
        class: ApplyClass::NextStart,
        shape: Shape::Choice(&[Leaf::Int(44_100), Leaf::Int(48_000), Leaf::Int(96_000)]),
    },
    Key {
        key: "app.output_block_frames",
        class: ApplyClass::NextStart,
        shape: Shape::Choice(&[
            Leaf::Int(64),
            Leaf::Int(128),
            Leaf::Int(256),
            Leaf::Int(512),
            Leaf::Int(1024),
        ]),
    },
    Key {
        key: "queue.action_at_item_end",
        class: ApplyClass::NextStart,
        shape: Shape::Choice(&[
            Leaf::Text("Advance"),
            Leaf::Text("Pause"),
            Leaf::Text("None"),
        ]),
    },
    Key {
        key: "queue.playback_order",
        class: ApplyClass::NextStart,
        shape: Shape::Choice(&[Leaf::Text("Sequential"), Leaf::Text("Shuffle")]),
    },
    Key {
        key: "queue.max_concurrent_loads",
        class: ApplyClass::NextStart,
        shape: Shape::Integer,
    },
    Key {
        key: "queue.max_history_size",
        class: ApplyClass::NextStart,
        shape: Shape::Integer,
    },
    Key {
        key: "queue.settings.gapless",
        class: ApplyClass::NextStart,
        shape: Shape::Switch,
    },
    Key {
        key: "app.waveform_fold",
        class: ApplyClass::NextStart,
        shape: Shape::Integer,
    },
    Key {
        key: "app.eq_bands",
        class: ApplyClass::Now,
        shape: Shape::Choice(&[Leaf::Int(3), Leaf::Int(4)]),
    },
];

/// The admitted key with this name, when the store admits it.
pub(crate) fn admitted(key: &str) -> Option<&'static Key> {
    KEYS.iter().find(|admitted| admitted.key == key)
}

impl Key {
    /// The value a segmented row writes for the option at `index`.
    pub(crate) fn leaf_value(self, index: usize) -> Option<serde_yaml_ng::Value> {
        let Shape::Choice(leaves) = self.shape else {
            return None;
        };
        match *leaves.get(index)? {
            Leaf::Text(text) => Some(serde_yaml_ng::Value::String(text.to_owned())),
            Leaf::Int(number) => Some(serde_yaml_ng::Value::from(number)),
        }
    }

    /// The option a segmented row shows for the value the document holds.
    pub(crate) fn leaf_index(self, value: &serde_yaml_ng::Value) -> Option<usize> {
        let Shape::Choice(leaves) = self.shape else {
            return None;
        };
        leaves.iter().position(|leaf| match leaf {
            Leaf::Text(text) => value.as_str() == Some(*text),
            Leaf::Int(number) => value.as_u64() == Some(*number),
        })
    }
}
