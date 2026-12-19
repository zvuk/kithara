mod extrapolate;
mod fit;
mod projection;
mod support;
#[cfg(test)]
mod tests;
mod witness;

pub(super) use fit::PlacedStretch;
pub use projection::{BeatGridUnavailable, ORDINAL_TOLERANCE_BEATS};
pub(crate) use projection::{project, project_bounded};
pub use support::GridSupport;
pub use witness::PeriodWitness;
