mod document;
pub(crate) use document::{Group, Recording};
mod flight;
mod model;

pub(crate) use flight::Endpoint;
pub use flight::Presentation;
pub use model::{
    AdmissionError, InputPolicy, LayerKey, LayerState, Rejected, Role, Timing, Track, Transition,
    TransitionError,
};
