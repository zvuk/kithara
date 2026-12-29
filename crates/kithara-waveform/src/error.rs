use kithara_bufpool::PoolError;
#[cfg(feature = "dsp")]
use kithara_dsp::filter::FilterError;

/// Why a waveform analyzer could not be built or a window could not be reduced.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum AnalyzerError {
    #[cfg(feature = "dsp")]
    #[error("extent cuts a completed spectrogram window from a checkpoint")]
    ClippedResume,
    #[cfg(feature = "dsp")]
    #[error("waveform filter failed: {0}")]
    Filter(#[from] FilterError),
    #[cfg(feature = "dsp")]
    #[error("spectrogram transform failed: {0}")]
    Spectrum(#[from] kithara_dsp::spectrum::SpectrumError),
    #[error("waveform analysis buffer allocation failed: {0}")]
    Pool(#[from] PoolError),
}
