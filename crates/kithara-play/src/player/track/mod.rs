mod admission;
mod core;
mod deck;
mod geometry;
mod load;
mod player;
mod seat;
mod segment;
mod settle;
mod snapshot;
mod state;
mod transport;

pub use core::PlayerImpl;

pub use snapshot::{SyncObservation, SyncStatus, TrackSnapshot};
pub use state::{Position, TrackCommand, TrackStatus};

#[cfg(test)]
mod tests;
