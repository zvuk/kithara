mod beat;
mod energy;
mod fingerprint;
mod grid;
mod meter;
mod metrics;
mod snapshot;
mod track;
pub(crate) mod weighted;

#[cfg(test)]
mod energy_tests;
#[cfg(test)]
mod metrics_tests;

pub use beat::BeatArtifact;
#[cfg(any(test, feature = "analysis-beat"))]
pub(crate) use beat::FitRegion;
#[cfg(feature = "analysis-beat")]
pub(crate) use beat::MarkedBeat;
pub use energy::EnergyMap;
pub use fingerprint::AnalysisFingerprint;
pub use grid::{BeatGridUnavailable, GridSupport, ORDINAL_TOLERANCE_BEATS};
#[cfg(feature = "analysis-beat")]
pub(crate) use meter::voted_bar;
pub use metrics::{ActiveBounds, LoudnessSummary};
pub use snapshot::{BeatSnapshot, BeatState};
pub use track::{AnalysisToken, TrackAnalysis};
pub use weighted::{WeightedLoudness, WeightedPower, WeightedPreparation};
