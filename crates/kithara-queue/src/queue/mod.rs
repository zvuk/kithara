//! A queue is a deck: one owner drives its tracks through commands and receipts.

mod command;
#[cfg(all(not(target_arch = "wasm32"), test))]
mod fixture;
mod gain;
mod handle;
mod hosted;
mod lifecycle;
mod meter;
pub(crate) mod prefetch;
#[cfg(all(not(target_arch = "wasm32"), test))]
pub(crate) mod mock;
mod slots;
mod state;
#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests;
mod transition;
mod types;
mod view;

pub(crate) use command::QueuePostbox;
#[cfg(test)]
pub(crate) use state::tests::{WorkerOwner, worker_owner};

pub use self::{
    command::QueueCommand,
    meter::OutputMeter,
    state::{Queue, QueueControl},
    types::{PlaybackView, Transition},
    view::QueueSnapshot,
};
