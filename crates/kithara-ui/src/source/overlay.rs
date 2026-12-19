use crate::{
    error::UiDocError,
    ids::SourceUri,
    source::uri::{Fill, LoadedBytes, LoadedModule, LoadedSource, SourceResolver},
};

/// Two source layers read as one: the package a user installed over the one the
/// application ships.
///
/// Only a miss falls through. If the upper layer rejects a path for
/// escaping its root or failing to open, that error propagates. Falling
/// through would mask a broken package behind the base layer.
#[derive(Clone, Debug)]
pub struct OverlayResolver<Over, Under> {
    over: Over,
    under: Under,
}

impl<Over, Under> OverlayResolver<Over, Under> {
    /// Reads `over` first and `under` for what it does not hold.
    pub const fn new(over: Over, under: Under) -> Self {
        Self { over, under }
    }
}

impl<Over: SourceResolver, Under: SourceResolver> SourceResolver for OverlayResolver<Over, Under> {
    fn bytes(&self, base: Option<&SourceUri>, rel: &str) -> Result<LoadedBytes, UiDocError> {
        match self.over.bytes(base, rel) {
            Err(UiDocError::NotFound { .. }) => self.under.bytes(base, rel),
            answer => answer,
        }
    }

    fn fills(&self) -> Vec<&Fill> {
        let mut fills = self.over.fills();
        fills.extend(self.under.fills());
        fills
    }

    fn load(&self, base: Option<&SourceUri>, rel: &str) -> Result<LoadedSource, UiDocError> {
        match self.over.load(base, rel) {
            Err(UiDocError::NotFound { .. }) => self.under.load(base, rel),
            answer => answer,
        }
    }

    fn module(&self, base: Option<&SourceUri>, rel: &str) -> Result<LoadedModule, UiDocError> {
        match self.over.module(base, rel) {
            Err(UiDocError::NotFound { .. }) => self.under.module(base, rel),
            answer => answer,
        }
    }
}
