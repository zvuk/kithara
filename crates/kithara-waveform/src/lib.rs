#![forbid(unsafe_code)]

#[cfg(feature = "dsp")]
mod analyzer;
mod band;
mod bucket;
mod error;
mod params;
mod resume;
mod spectrogram;

#[cfg(feature = "dsp")]
pub use analyzer::{BandPower, WaveformAnalyzer};
pub use band::Band;
pub use bucket::{Bucket, MAX_BUCKETS, WAVEFORM_BYTES_VERSION, Waveform, WaveformError};
pub use error::AnalyzerError;
#[cfg(all(test, feature = "dsp", not(target_arch = "wasm32")))]
pub(crate) use kithara_test_utils::bufpool as test_pools;
pub use params::{AnalysisParams, BandLayout};
pub use resume::{WaveformPartialResume, WaveformResume};
pub use spectrogram::{SPECTROGRAM_BYTES_VERSION, Spectrogram, SpectrogramError};
mod consts;

#[cfg(all(doctest, feature = "dsp"))]
#[doc = include_str!("../README.md")]
mod readme {}
