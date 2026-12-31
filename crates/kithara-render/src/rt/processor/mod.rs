mod core;
#[cfg(any(test, feature = "mock"))]
pub(crate) mod mock;
mod offline;
mod output_meter;
mod shape;
mod source;

pub use core::DeckMixer;
pub(crate) use core::{Deck, PreparedDeck};

pub(crate) use offline::OfflineProcessor;
pub use shape::{BufferGeometryError, StreamShape};
pub use source::{DeckSource, PreparedSource, SourceLayout, SourceSwap};

#[cfg(test)]
mod tests;
