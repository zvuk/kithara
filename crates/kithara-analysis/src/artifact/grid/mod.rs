mod fit;
mod projection;
mod support;
#[cfg(test)]
mod tests;

pub use projection::{BeatGridUnavailable, ORDINAL_TOLERANCE_BEATS};
pub use support::GridSupport;
