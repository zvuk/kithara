use std::num::NonZeroU32;

use kithara_config::Config;
use kithara_dsp::spectrum::FftLen;
use num_traits::AsPrimitive;

use super::{Longest, SpectralDelayError, Tilt, history::hop_frames};
use crate::{consts, delay::Feedback};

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

    /// Returns a `max_delay` in the `Longest` range for `bytes` and `max_rate`.
    /// The result is never below `Longest::MIN`.
    /// A budget below the minimum history can be exceeded.
    ///
    /// The count uses the default analysis window. Each hop of history stores
    /// four `f32` planes: real and imaginary values of both channels.
    ///
    /// # Panics
    /// Panics only if an internal delay range invariant is broken.
    #[must_use]
    pub fn max_delay_fitting(bytes: usize, max_rate: NonZeroU32) -> Longest {
        let fft_len = Self::default().fft_len();
        let per_hop = size_of::<[f32; 4]>() * fft_len.bins();
        let frames = (bytes / per_hop).saturating_mul(hop_frames(fft_len));
        let seconds = AsPrimitive::<f64>::as_(frames) / f64::from(max_rate.get());
        let seconds = seconds.clamp(f64::from(Longest::MIN), f64::from(Longest::MAX));
        Longest::checked(seconds).expect("invariant: a clamped delay lies in the Longest range")
    }
}

impl Default for SpectralDelayConfig {
    fn default() -> Self {
        Self::builder()
            .build()
            .expect("invariant: default delay fits the default history")
    }
}

const fn default_fft_len() -> FftLen {
    match FftLen::new(consts::SPECTRAL_DEFAULT_FFT_LEN) {
        Ok(len) => len,
        Err(_) => panic!("invariant: the default spectral FFT length is valid"),
    }
}
