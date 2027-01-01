//! Progressive source-signal analysis and reusable analysis artifacts.

#![cfg_attr(all(test, rtsan, not(rtsan_standalone)), feature(sanitize))]
#![forbid(unsafe_code)]

#[cfg(any(feature = "analysis-beat", feature = "analysis-waveform"))]
mod analyzer;
#[cfg(any(feature = "analysis-beat", feature = "analysis-waveform"))]
mod archive;
mod artifact;
#[cfg(feature = "analysis-beat")]
pub(crate) mod beat;
mod blob;
#[cfg(any(feature = "analysis-beat", feature = "analysis-waveform"))]
mod config;
#[cfg(any(feature = "analysis-beat", feature = "analysis-waveform"))]
mod error;
mod json;
mod model;
#[cfg(any(feature = "analysis-beat", feature = "analysis-waveform"))]
pub(crate) mod producer;
#[cfg(any(feature = "analysis-beat", feature = "analysis-waveform"))]
mod progress;
#[cfg(any(feature = "analysis-beat", feature = "analysis-waveform"))]
mod slots;
#[cfg(all(
    test,
    not(target_arch = "wasm32"),
    any(feature = "analysis-beat", feature = "analysis-waveform")
))]
mod tests;
#[cfg(any(feature = "analysis-beat", feature = "analysis-waveform"))]
mod worker;

pub use artifact::{
    ActiveBounds, AnalysisFingerprint, AnalysisToken, BassBarOccupancy, BeatArtifact,
    BeatGridUnavailable, BeatSnapshot, BeatState, EnergyMap, GridSupport, GridSupportClass,
    LocalPeakRms, LocalPeakRmsBlock, LoudnessSummary, ORDINAL_TOLERANCE_BEATS, PercussionEvent,
    PercussionObservations, PeriodWitness, TrackAnalysis, WeightedLoudness, WeightedPower,
    WeightedPreparation,
};
pub use json::{AnalysisJsonError, JsonFields};
/// Why a beat detector could not be built or could not produce marks,
/// re-exported from its owner so a consumer can name what the analysis worker
/// refuses with.
pub use kithara_beat::BeatDetectError;
pub use kithara_blob::BlobError;
/// The key result, re-exported from its owner so a consumer can name what
/// [`TrackAnalysis::key`] hands it.
pub use kithara_key::{KeyEstimate, Mode, MusicalKey, PitchClass};
/// Frame-range coverage re-exported from its owners. Consumers can name the
/// coverage set and its frame reading without depending on the analyzer.
pub use kithara_signal::{FrameCoverage, FrameSpan};
#[cfg(feature = "analysis-waveform")]
pub use kithara_waveform::WaveformAnalyzer;
/// The waveform result and its tunables, re-exported from their owner: a
/// consumer that only reads a waveform needs no DSP.
pub use kithara_waveform::{AnalysisParams, Band, BandLayout, Bucket, MAX_BUCKETS, Waveform};
pub use rangemap::RangeSet;
#[cfg(any(feature = "analysis-beat", feature = "analysis-waveform"))]
pub use {
    analyzer::{AnalysisDemand, AnalyzerBuilder},
    archive::{
        AnalysisFile, AnalysisFileError, AnalysisFilePatch, AnalysisFileSpec, AnalysisFileUpdate,
        AnalysisFileWrite,
    },
    config::{BeatAnalysisConfig, BeatAnalysisConfigPatch, BeatAnalysisConfigPatchError},
    error::PassError,
    producer::AnalysisProducer,
    progress::AnalysisProgress,
    worker::{
        AnalysisCompletion, AnalysisError, AnalysisOpen, AnalysisOutcome, AnalysisPass,
        AnalysisWorker, AnalysisWorkerConfig,
    },
};
/// The served beat-grid contract, re-exported from its owner so a consumer of
/// a publication can name what [`TrackAnalysis::grid`] hands it. The types are
/// `kithara-beat`'s own: a server reading a stored grid needs no analyzer.
pub use {
    kithara_beat::{
        BeatGridError, BeatGridModel, BeatGridState, GridBeat, RawBeatGrid,
        SCHEMA_VERSION as GRID_SCHEMA_VERSION,
    },
    kithara_sync::Meter,
};
mod consts;

#[cfg(doctest)]
#[doc = include_str!("../README.md")]
mod readme {}
