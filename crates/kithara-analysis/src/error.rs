use kithara_beat::BeatDetectError;
use kithara_dsp::filter::FilterError;
use kithara_key::KeyError;
use kithara_waveform::AnalyzerError;

use crate::BlobError;

/// Why a pass ended in error: its analyzers could not be built, or its
/// detector or estimator failed on the way.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum PassError {
    #[error(transparent)]
    Beat(#[from] BeatDetectError),
    #[error(transparent)]
    Waveform(#[from] AnalyzerError),
    #[error(transparent)]
    Key(#[from] KeyError),
    #[error(transparent)]
    Metrics(#[from] BlobError),
    #[error(transparent)]
    Loudness(#[from] FilterError),
}
