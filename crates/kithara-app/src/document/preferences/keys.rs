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

/// One document value, as the document spells it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Leaf {
    Text(&'static str),
    Int(u64),
    Bool(bool),
    /// No value at all, which leaves the key to whatever its owner applies.
    Unset,
}

impl From<Leaf> for serde_yaml_ng::Value {
    fn from(leaf: Leaf) -> Self {
        match leaf {
            Leaf::Text(text) => Self::String(text.to_string()),
            Leaf::Int(number) => Self::from(number),
            Leaf::Bool(on) => Self::Bool(on),
            Leaf::Unset => Self::Null,
        }
    }
}

impl Leaf {
    /// Whether a document value is this one.
    pub(crate) fn holds(self, value: &serde_yaml_ng::Value) -> bool {
        match self {
            Self::Text(text) => value.as_str() == Some(text),
            Self::Int(number) => value.as_u64() == Some(number),
            Self::Bool(on) => value.as_bool() == Some(on),
            Self::Unset => value.is_null(),
        }
    }
}

/// An admitted document key, the shape of its value, what the app is
/// configured with when no layer names it, and when a write to it takes
/// effect.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Key {
    pub(crate) key: &'static str,
    pub(crate) class: ApplyClass,
    pub(crate) shape: Shape,
    /// What the owner of the key applies while the document names none. A
    /// test keeps it the owner's own default.
    pub(crate) default: Leaf,
}

/// The admitted key with this name, when the store admits it.
pub(crate) fn admitted(key: &str) -> Option<&'static Key> {
    super::consts::KEYS
        .iter()
        .find(|admitted| admitted.key == key)
}

impl Key {
    /// The option a segmented row stands at.
    pub(crate) fn leaf_at(self, index: usize) -> Option<Leaf> {
        let Shape::Choice(leaves) = self.shape else {
            return None;
        };
        leaves.get(index).copied()
    }

    /// Which option of a segmented row a document value stands at.
    pub(crate) fn leaf_index(self, value: &serde_yaml_ng::Value) -> Option<usize> {
        let Shape::Choice(leaves) = self.shape else {
            return None;
        };
        leaves.iter().position(|leaf| leaf.holds(value))
    }
}
