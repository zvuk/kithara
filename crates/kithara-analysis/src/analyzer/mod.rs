mod config;
mod demand;
#[cfg(feature = "analysis-energy")]
pub(crate) mod energy;
mod extent;
#[cfg(feature = "analysis-loudness")]
pub(crate) mod loudness;
mod session;
mod set;
#[cfg(feature = "analysis-loudness")]
mod weighted;

pub use config::{BeatAnalysisConfig, BeatAnalysisConfigPatch, BeatAnalysisConfigPatchError};
pub use demand::AnalysisDemand;
pub(crate) use extent::Extent;
pub(crate) use session::{Ingest, TrackAnalyzers};
pub use set::{AnalyzerBuilder, PassError};

#[cfg(feature = "analysis-beat")]
pub(crate) use crate::model::detector as default_beat_detector;
pub(crate) use crate::{AnalysisFingerprint, AnalysisToken, TrackAnalysis, slots::beat::Detector};
