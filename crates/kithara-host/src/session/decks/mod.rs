mod core;
mod native;

pub(crate) use core::{Deck, Decks, DispatchWork, PendingSource, SourceStage};

pub(crate) use native::{DeckInbox, DeckMsg, DeckWake};
