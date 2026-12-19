mod beat;
mod energy;
mod fingerprint;
mod grid;
pub(crate) mod local;
mod meter;
mod metrics;
mod percussion;
mod snapshot;
mod track;
pub(crate) mod weighted;

#[cfg(test)]
mod energy_tests;
#[cfg(test)]
mod metrics_tests;

pub use beat::BeatArtifact;
pub(crate) use beat::FitRegion;
#[cfg(feature = "analysis-beat")]
pub(crate) use beat::MarkedBeat;
pub use energy::{BassBarOccupancy, EnergyMap};
pub use fingerprint::AnalysisFingerprint;
pub use grid::{
    BeatGridUnavailable, GridSupport, GridSupportClass, ORDINAL_TOLERANCE_BEATS, PeriodWitness,
};
pub(crate) use grid::{project, project_bounded};
pub use local::{LocalPeakRms, LocalPeakRmsBlock};
pub use metrics::{ActiveBounds, LoudnessSummary};
pub use percussion::{PercussionEvent, PercussionObservations};
pub(crate) use snapshot::{BeatEvidence, InferredSeam};
pub use snapshot::{BeatSnapshot, BeatState};
pub use track::{AnalysisToken, TrackAnalysis};
pub use weighted::{WeightedLoudness, WeightedPower, WeightedPreparation};
