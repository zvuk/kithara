mod collector;
mod model;
mod profile;
mod rtsan;

#[cfg(test)]
mod tests;

pub(crate) use model::CallbackTailObservation;
pub use model::LabProfileOutcome;
pub use profile::{CallbackTailArgs, run, run_lab_profile};
#[cfg(test)]
pub(crate) use tests::sample_observation_json;
