#[cfg(feature = "spectrum")]
mod autocorrelation;
#[cfg(feature = "spectrum")]
mod bins;
mod error;
#[cfg(feature = "spectrum")]
mod fft;
mod len;
#[cfg(all(test, feature = "spectrum"))]
pub(crate) mod oracle;
#[cfg(feature = "spectrum")]
mod short_time;
#[cfg(all(test, feature = "spectrum"))]
mod short_time_tests;
#[cfg(feature = "spectrum")]
pub mod spectral_sustain;
#[cfg(all(test, feature = "spectrum"))]
mod spectral_sustain_tests;
#[cfg(all(test, feature = "spectrum"))]
mod tests;

#[cfg(feature = "spectrum")]
pub use autocorrelation::Autocorrelation;
#[cfg(feature = "spectrum")]
pub use bins::prediction_difference;
pub use error::SpectrumError;
#[cfg(all(feature = "spectrum", any(test, feature = "routes")))]
pub(crate) use fft::fill_hann;
#[cfg(all(feature = "spectrum", test))]
pub(crate) use fft::hann;
#[cfg(feature = "spectrum")]
pub use fft::{Fft, Spectrum};
pub use len::FftLen;
#[cfg(feature = "spectrum")]
pub use short_time::ShortTime;
#[cfg(feature = "spectrum")]
pub use spectral_sustain::{HopFraction, SpectralSustain};

#[cfg(all(test, feature = "spectrum"))]
mod prediction_tests;
