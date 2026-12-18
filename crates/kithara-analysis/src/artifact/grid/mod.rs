mod extrapolate;
mod fit;
mod projection;
mod support;
#[cfg(test)]
mod tests;

pub(super) use fit::PlacedStretch;
pub(crate) use projection::project;
pub use projection::{BeatGridUnavailable, ORDINAL_TOLERANCE_BEATS};
pub use support::GridSupport;
