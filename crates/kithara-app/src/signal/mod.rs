mod deck;
mod project;
#[cfg(test)]
pub(crate) mod tests;
mod view;

pub(crate) use deck::ObservedDeck;
pub(crate) use project::{
    DeckSignalQuery, SignalObservation, SignalOutputContext, loaded_track_id,
    project_deck_signal_path,
};
pub(crate) use view::{SignalPathView, SignalStageRow};
