mod deck;
pub(crate) mod project;
#[cfg(test)]
pub(crate) mod tests;
mod view;

pub(crate) use deck::ObservedDeck;
pub(crate) use project::{
    SignalObservation, SignalOutputContext, applied_eq_active, loaded_track_id,
    project_deck_signal_path,
};
pub(crate) use view::{SignalPathView, StageStatus, VerdictKind};
