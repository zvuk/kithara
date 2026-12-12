#![forbid(unsafe_code)]

pub(crate) mod handle;
pub(crate) mod io;
pub(crate) mod lifecycle;
pub(crate) mod phase;
mod sealed;
pub(crate) mod state;
pub(crate) mod wait;

pub use handle::{
    Active, Committed, Reader, Resource, ResourcePhase, ResourceRead, ResourceReader,
    ResourceWriter,
};
