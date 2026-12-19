mod extrapolate;
mod fit;
mod projection;
mod support;
mod support_lattice;
#[cfg(test)]
mod tests;
mod witness;

pub(super) use fit::PlacedStretch;
pub(crate) use projection::{project, project_bounded};
pub use projection::{BeatGridUnavailable, ORDINAL_TOLERANCE_BEATS};
pub use support::{GridSupport, GridSupportClass};
pub use witness::PeriodWitness;
