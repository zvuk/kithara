use kithara_config::Config;
use kithara_dsp::spectrum::FftLen;

use super::{Longest, SpectralDelayError, Tilt};
use crate::delay::Feedback;

const DEFAULT_FFT_LEN: usize = 2_048;

/// Analysis length, prepared longest delay and the three starting controls.
#[derive(Clone, Copy, Debug, PartialEq, Config)]
#[config(
    construction,
    validate_builder,
    patch(validate = Self::validated, error = SpectralDelayError),
    fields(get(copy))
)]
#[non_exhaustive]
pub struct SpectralDelayConfig {
    /// FFT length of each analysis window.
    #[config(builder(default = default_fft_len()))]
    fft_len: FftLen,
    /// Longest delay the prepared history can hold.
    #[config(builder(default = Longest::MAX))]
    max_delay: Longest,
    /// Longest delay the tilt line reaches.
    #[config(builder(default))]
    longest: Longest,
    /// Delay tilt across the log-frequency axis.
    #[config(builder(default))]
    tilt: Tilt,
    /// Repeat gain of each bin at its own delay.
    #[config(builder(default = Feedback::MIN))]
    feedback: Feedback,
}

impl SpectralDelayConfig {
    fn validated(self) -> Result<Self, SpectralDelayError> {
        if f64::from(self.longest) > f64::from(self.max_delay) {
            return Err(SpectralDelayError::DelayRange);
        }
        Ok(self)
    }
}

impl Default for SpectralDelayConfig {
    fn default() -> Self {
        Self::builder()
            .build()
            .expect("default delay fits the default history")
    }
}

const fn default_fft_len() -> FftLen {
    match FftLen::new(DEFAULT_FFT_LEN) {
        Ok(len) => len,
        Err(_) => panic!("invariant: 2048 is a valid FFT length"),
    }
}
