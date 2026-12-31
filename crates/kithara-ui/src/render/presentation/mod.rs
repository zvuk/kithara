mod document;
pub(crate) use document::{Group, Part, Recording};
mod flight;
mod model;
#[cfg(test)]
mod tests;

pub(crate) use flight::Endpoint;
pub use flight::Presentation;
pub use model::{
    AdmissionError, InputPolicy, LayerKey, LayerState, Rejected, Role, Timing, Track, Transition,
    TransitionError,
};
