use super::ApplyClass;

/// Row shape and encoding for an admitted document key.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Shape {
    Switch,
    Choice(&'static [Leaf]),
    Integer,
    #[cfg(feature = "broadcast")]
    Text,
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
    pub(crate) fn holds(self, value: &serde_yaml_ng::Value) -> bool {
        match self {
            Self::Text(text) => value.as_str() == Some(text),
            Self::Int(number) => value.as_u64() == Some(number),
            Self::Bool(on) => value.as_bool() == Some(on),
            Self::Unset => value.is_null(),
        }
    }
}

/// An admitted preference, its default, encoding and apply class.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Key {
    pub(crate) key: &'static str,
    pub(crate) class: ApplyClass,
    pub(crate) shape: Shape,
    /// The key owner's default, checked against the owner.
    pub(crate) default: Leaf,
}

/// The admitted key with this name, when the store admits it.
pub(crate) fn admitted(key: &str) -> Option<&'static Key> {
    super::consts::KEYS
        .iter()
        .find(|admitted| admitted.key == key)
}

impl Key {
    pub(crate) fn leaf_at(self, index: usize) -> Option<Leaf> {
        let Shape::Choice(leaves) = self.shape else {
            return None;
        };
        leaves.get(index).copied()
    }

    pub(crate) fn leaf_index(self, value: &serde_yaml_ng::Value) -> Option<usize> {
        let Shape::Choice(leaves) = self.shape else {
            return None;
        };
        leaves.iter().position(|leaf| leaf.holds(value))
    }
}
