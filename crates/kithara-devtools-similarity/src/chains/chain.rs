//! One row of the report: two sides that part at a fork.

use std::{collections::BTreeSet, fmt};

use serde::{Serialize, Serializer};

use super::{body::DecisionKind, minhash, search::Region};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum Origin {
    Decision,
    Dyn,
    Pair,
    Region,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Split {
    Decision(DecisionKind),
    Fallback(DecisionKind),
    Dyn,
    Sequence,
    ViaCallee,
    Entry,
}

impl fmt::Display for Split {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Decision(kind) => formatter.write_str(kind.label()),
            Self::Fallback(kind) => write!(formatter, "fallback:{}", kind.label()),
            Self::Dyn => formatter.write_str("dyn"),
            Self::Sequence => formatter.write_str("seq"),
            Self::ViaCallee => formatter.write_str("via-callee"),
            Self::Entry => formatter.write_str("entry"),
        }
    }
}

impl Serialize for Split {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct Fork {
    pub(crate) function: String,
    pub(crate) location: String,
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct Alike {
    pub(crate) functions: [String; 2],
    pub(crate) similarity: f64,
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct Side {
    pub(crate) entry: String,
    pub(crate) location: String,
    pub(crate) members: Vec<String>,
    pub(crate) inline: bool,
    pub(crate) depth: usize,
    pub(crate) functions: usize,
    pub(crate) lines: usize,
}

impl Side {
    pub(crate) fn units(&self) -> usize {
        self.functions + usize::from(self.inline)
    }
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct Chain {
    pub(crate) alike: Option<Alike>,
    pub(crate) built: Option<[Vec<String>; 2]>,
    pub(crate) fork: Option<Fork>,
    pub(crate) origin: Origin,
    pub(crate) split: Split,
    pub(crate) sides: [Side; 2],
    pub(crate) platform: bool,
    pub(crate) containment: f64,
    pub(crate) jaccard: f64,
    #[serde(skip)]
    pub(crate) fns: BTreeSet<usize>,
}

impl Chain {
    pub(super) fn new(
        origin: Origin,
        split: Split,
        fork: Option<Fork>,
        [x, y]: [&Region; 2],
        alike: Option<Alike>,
    ) -> Self {
        Self {
            origin,
            split,
            fork,
            alike,
            platform: false,
            sides: [x.side.clone(), y.side.clone()],
            jaccard: minhash::jaccard(&x.shingles, &y.shingles),
            containment: minhash::containment(&x.shingles, &y.shingles),
            built: None,
            fns: x.fns.union(&y.fns).copied().collect(),
        }
    }
}
