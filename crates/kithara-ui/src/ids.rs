use std::{
    borrow::Borrow,
    collections::{BTreeMap, BTreeSet},
};

use derive_more::Display;
use serde::{Deserialize, Serialize};

use crate::{
    error::UiDocError,
    registry::{SECONDS, consts::MODULE_PLACED},
};

#[derive(Clone, Debug, Display, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(transparent)]
pub struct DocId(pub String);

#[derive(Clone, Debug, Display, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(transparent)]
pub struct NodeId(pub String);

#[derive(Clone, Debug, Display, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(transparent)]
pub struct InstanceId(pub String);

#[derive(Clone, Debug, Display, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(transparent)]
pub struct EndpointId(pub String);

/// The name of one piece of state the view keeps for itself.
///
/// A state is not an endpoint: no application declares it, answers it, or is
/// told when it moves. It is named apart from [`EndpointId`] so that a document
/// binding to one cannot be read as binding to the other.
#[derive(Clone, Debug, Display, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(transparent)]
pub struct StateId(pub String);

/// What a screen is for, as the application asks for it and a package answers.
///
/// A package names the file behind each role, so renaming a file inside a
/// package changes nothing the application relies on.
#[derive(Clone, Debug, Display, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ScreenRole(pub String);

/// A role is its own name. Maps keyed by it accept a plain `&str` lookup
/// without building a key.
impl Borrow<str> for ScreenRole {
    fn borrow(&self) -> &str {
        &self.0
    }
}

#[derive(Clone, Debug, Display, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct SourceUri(pub String);

/// Handle to a string interned in a [`StrArena`]. Valid only within the
/// `CompiledUi` that produced it -- a recompile rebuilds the arena.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct InternId(u32);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Span {
    len: u32,
    start: u32,
}

/// Interned-string storage owned by a compiled UI. Plain `String` buffer and
/// span table, bounded by `UiConfig.max_arena_bytes`.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct StrArena {
    bytes: String,
    spans: Vec<Span>,
    routes: BTreeMap<InternId, InternId>,
}

impl StrArena {
    /// Resolves an interned string. Unknown IDs and invalid spans resolve to `""`.
    #[must_use]
    pub fn resolve(&self, id: InternId) -> &str {
        self.route(self.routes.get(&id).copied().unwrap_or(id))
    }

    pub(crate) fn route(&self, id: InternId) -> &str {
        let Some(span) = usize::try_from(id.0)
            .ok()
            .and_then(|index| self.spans.get(index))
        else {
            return "";
        };
        let Some((start, end)) = usize::try_from(span.start)
            .ok()
            .zip(usize::try_from(span.len).ok())
            .and_then(|(start, len)| start.checked_add(len).map(|end| (start, end)))
        else {
            return "";
        };
        self.bytes.get(start..end).unwrap_or("")
    }
}

#[derive(fieldwork::Fieldwork)]
#[fieldwork(opt_in, get)]
pub(crate) struct Interner {
    arena: StrArena,
    placements: BTreeSet<String>,
    /// Whether anything in this document reads the host's own clock, and so
    /// draws a different picture at a later moment with nothing else changing.
    #[field(get(copy), vis = "pub(crate)")]
    reads_clock: bool,
    max_bytes: usize,
}

impl Interner {
    pub(crate) fn new(max_bytes: usize) -> Self {
        Self {
            max_bytes,
            arena: StrArena::default(),
            placements: BTreeSet::new(),
            reads_clock: false,
        }
    }

    fn append(&mut self, value: &str, origin: &SourceUri) -> Result<InternId, UiDocError> {
        let end = self
            .arena
            .bytes
            .len()
            .checked_add(value.len())
            .ok_or_else(|| UiDocError::ArenaFull {
                origin: origin.clone(),
                max: self.max_bytes,
            })?;
        if end > self.max_bytes {
            return Err(UiDocError::ArenaFull {
                origin: origin.clone(),
                max: self.max_bytes,
            });
        }

        let start = u32::try_from(self.arena.bytes.len()).map_err(|_| UiDocError::ArenaFull {
            origin: origin.clone(),
            max: self.max_bytes,
        })?;
        let len = u32::try_from(value.len()).map_err(|_| UiDocError::ArenaFull {
            origin: origin.clone(),
            max: self.max_bytes,
        })?;
        let id = u32::try_from(self.arena.spans.len())
            .map(InternId)
            .map_err(|_| UiDocError::ArenaFull {
                origin: origin.clone(),
                max: self.max_bytes,
            })?;
        self.arena
            .bytes
            .try_reserve(value.len())
            .map_err(|_| UiDocError::ArenaFull {
                origin: origin.clone(),
                max: self.max_bytes,
            })?;
        self.arena.bytes.push_str(value);
        self.arena.spans.push(Span { len, start });
        Ok(id)
    }

    pub(crate) fn control_path(
        &mut self,
        path: &str,
        occurrence: Option<usize>,
        origin: &SourceUri,
    ) -> Result<InternId, UiDocError> {
        let id = self.intern(path, origin)?;
        if let Some(index) = occurrence.filter(|index| *index > 0) {
            let route = self.append(&control_route(path, index), origin)?;
            self.arena.routes.insert(route, id);
            return Ok(route);
        }
        Ok(id)
    }

    pub(crate) fn finish(self) -> StrArena {
        self.arena
    }

    pub(crate) fn intern(
        &mut self,
        value: &str,
        origin: &SourceUri,
    ) -> Result<InternId, UiDocError> {
        for index in 0..self.arena.spans.len() {
            let raw = u32::try_from(index).map_err(|_| UiDocError::ArenaFull {
                origin: origin.clone(),
                max: self.max_bytes,
            })?;
            let id = InternId(raw);
            if self.resolve(id) == value {
                return Ok(id);
            }
        }

        self.append(value, origin)
    }

    /// Notes one binding key on its way into the arena.
    ///
    /// Every document binding passes its key here, keeping the answer below
    /// exhaustive without manual tracking. New controls bind here or not at
    /// all.
    pub(crate) fn note_binding_key(&mut self, key: &str) {
        self.reads_clock = self.reads_clock || key == SECONDS;
        if let Some(instance) = key
            .strip_prefix(MODULE_PLACED)
            .and_then(|scope| scope.strip_prefix("@instance="))
        {
            self.placements.insert(instance.to_owned());
        }
    }

    pub(crate) fn placements(&self) -> impl Iterator<Item = &str> {
        self.placements.iter().map(String::as_str)
    }

    delegate::delegate! {
        to self.arena {
            pub(crate) fn resolve(&self, id: InternId) -> &str;
            #[cfg(feature = "render")]
            pub(crate) fn route(&self, id: InternId) -> &str;
        }
    }
}

pub(crate) fn control_route(path: &str, occurrence: usize) -> String {
    if occurrence == 0 {
        path.to_owned()
    } else {
        format!("{path}//{occurrence}")
    }
}

#[cfg(test)]
mod tests {
    use kithara_test_utils::kithara;

    use super::*;

    #[kithara::test]
    fn ids_display_inner_string() {
        assert_eq!(NodeId("play".into()).to_string(), "play");
        assert_eq!(
            SourceUri("modules/deck.kmodule.ron".into()).to_string(),
            "modules/deck.kmodule.ron"
        );
    }

    #[kithara::test]
    fn interner_deduplicates_and_roundtrips_strings() {
        let origin = SourceUri("test.ron".to_owned());
        let mut interner = Interner::new(1024);

        let first = interner.intern("deck-a", &origin).unwrap();
        let duplicate = interner.intern("deck-a", &origin).unwrap();
        let other = interner.intern("deck-b", &origin).unwrap();
        let multibyte = interner
            .intern("\u{434}\u{435}\u{43a}\u{430}-\u{3b1}", &origin)
            .unwrap();

        assert_eq!(first, duplicate);
        assert_ne!(first, other);
        assert_eq!(interner.resolve(first), "deck-a");
        assert_eq!(
            interner.resolve(multibyte),
            "\u{434}\u{435}\u{43a}\u{430}-\u{3b1}"
        );
    }

    #[kithara::test]
    fn interner_enforces_the_byte_cap() {
        let origin = SourceUri("test.ron".to_owned());
        let mut interner = Interner::new(3);

        let multibyte = interner.intern("\u{00e9}", &origin).unwrap();
        let ascii = interner.intern("x", &origin).unwrap();
        assert_eq!(interner.intern("\u{00e9}", &origin).unwrap(), multibyte);

        for _ in 0..2 {
            let error = interner.intern("y", &origin).unwrap_err();
            assert!(matches!(
                error,
                UiDocError::ArenaFull {
                    origin: ref failed,
                    max: 3,
                } if failed == &origin
            ));
        }

        let arena = interner.finish();
        assert_eq!(arena.bytes.len(), 3);
        assert_eq!(arena.spans.len(), 2);
        assert_eq!(arena.resolve(multibyte), "\u{00e9}");
        assert_eq!(arena.resolve(ascii), "x");
    }

    #[kithara::test]
    fn arena_resolves_unknown_id_to_empty_string() {
        let origin = SourceUri("test.ron".to_owned());
        let mut first = Interner::new(1024);
        first.intern("first", &origin).unwrap();
        let arena = first.finish();
        let mut second = Interner::new(1024);
        second.intern("other", &origin).unwrap();
        let foreign = second.intern("foreign", &origin).unwrap();

        assert_eq!(arena.resolve(foreign), "");
    }
}
