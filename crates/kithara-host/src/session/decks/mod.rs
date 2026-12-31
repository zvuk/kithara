mod core;
mod native;

pub(crate) use core::{Deck, Decks, PendingSource};

pub(crate) use native::{DeckInbox, DeckMsg, DeckWake};
