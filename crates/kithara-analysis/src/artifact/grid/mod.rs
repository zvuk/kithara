mod extrapolate;
mod fit;
mod projection;
mod support;
#[cfg(test)]
mod tests;
mod witness;

pub(super) use fit::PlacedStretch;
pub(crate) use projection::project;
pub use projection::{BeatGridUnavailable, ORDINAL_TOLERANCE_BEATS};
pub use support::GridSupport;
pub use witness::PeriodWitness;
pub(crate) use witness::{BeatSpan, PeriodWitnessInput, confirm_period, verify_period_witness};
