//! Check interleaved PCM after capture. Frame and channel indices start at zero.

mod envelope;
mod oracle;
mod report;
#[cfg(test)]
mod tests;

pub use oracle::{ContinuityOracle, OracleConfig, OracleProfile};
pub use report::{ContinuityArtifact, ContinuityArtifactKind, ContinuityReport};
