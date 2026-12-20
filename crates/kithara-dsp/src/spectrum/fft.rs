use std::f32::consts::TAU;

use kithara_bufpool::{HasPool, PoolError, PoolRegion, SampleBuffer};
use num_traits::ToPrimitive;

use super::{FftLen, SpectrumError};
use crate::{
    backend::route::{
        route, table,
        table::fft_dft::{Dft, Work},
    },
    consts,
};

/// A real FFT of one length behind a Hann window.
///
/// The window is tabulated once, so `forward` neither allocates nor
/// recomputes it. Every backend returns the unscaled DFT of the windowed
/// frame, `X[k] = Σ w[n]·x[n]·e^(−2πikn/N)`, and `Fft` moves and shares
/// across threads.
pub struct Fft {
    len: FftLen,
    dft: Dft,
}

/// One frame's spectrum: bins `0..=N/2` as real and imaginary planes, and
/// the scratch the transform writes through. Its sample planes belong to the
/// region it was taken from and return there on drop.
#[derive(fieldwork::Fieldwork)]
#[fieldwork(opt_in)]
pub struct Spectrum {
    len: FftLen,
    /// Mutable real parts of bins `0..=N/2`.
    #[field(get_mut, deref = "[f32]")]
    re: SampleBuffer,
    /// Mutable imaginary parts. The inverse ignores DC and Nyquist values.
    #[field(get_mut, deref = "[f32]")]
    im: SampleBuffer,
    window: SampleBuffer,
    work: Work,
}

impl Spectrum {
    pub(crate) fn planes_mut(&mut self) -> [&mut [f32]; 2] {
        [&mut self.re, &mut self.im]
    }
}

impl Fft {
    /// # Errors
    /// [`SpectrumError::Setup`] when the backend cannot build the transform.
    pub fn new(len: FftLen) -> Result<Self, SpectrumError> {
        Ok(Self {
            len,
            dft: Dft::try_from(len)?,
        })
    }

    /// Windows `frame`, fills it out with zeros to the FFT length and
    /// writes its spectrum into `spectrum`, without allocating.
    ///
    /// # Errors
    /// [`SpectrumError::Shape`] when `frame` is longer than the FFT or
    /// `spectrum` belongs to a transform of another length.
    pub fn forward(&self, frame: &[f32], spectrum: &mut Spectrum) -> Result<(), SpectrumError> {
        self.forward_windowed(frame, spectrum, None)
    }

    pub(crate) fn forward_windowed(
        &self,
        frame: &[f32],
        spectrum: &mut Spectrum,
        window: Option<&[f32]>,
    ) -> Result<(), SpectrumError> {
        let Spectrum {
            len,
            re,
            im,
            window: symmetric,
            work,
        } = spectrum;
        let window = window.unwrap_or(symmetric);
        if *len != self.len || window.len() != self.len.get() {
            return Err(SpectrumError::Shape);
        }
        let (signal, padding) = work
            .input_mut()
            .split_at_mut_checked(frame.len())
            .ok_or(SpectrumError::Shape)?;
        let _ = route!(table::multiply => (frame, window, signal));
        padding.fill(0.0);
        let (re, im): (&mut [f32], &mut [f32]) = (re, im);
        self.dft.forward(work, [re, im])
    }

    /// Writes the inverse of an unscaled real DFT into `output`.
    ///
    /// No window is applied. Imaginary DC and Nyquist values are ignored.
    /// The spectrum planes stay unchanged; transform scratch is reused.
    ///
    /// # Errors
    /// [`SpectrumError::Shape`] when `output` is not exactly one FFT frame
    /// or `spectrum` belongs to another length.
    pub fn inverse(
        &self,
        spectrum: &mut Spectrum,
        output: &mut [f32],
    ) -> Result<(), SpectrumError> {
        let Spectrum {
            len, re, im, work, ..
        } = spectrum;
        if *len != self.len || output.len() != self.len.get() {
            return Err(SpectrumError::Shape);
        }
        self.dft.inverse(work, [re, im], output)
    }

    #[must_use]
    pub const fn size(&self) -> FftLen {
        self.len
    }

    /// A zeroed spectrum sized for this transform, its planes taken from
    /// `pools`.
    ///
    /// # Errors
    /// [`PoolError`] when the planes do not fit the region.
    pub fn spectrum<S>(&self, pools: &PoolRegion<S>) -> Result<Spectrum, PoolError>
    where
        S: HasPool<f32>,
    {
        let bins = self.len.bins();
        let mut window = pools.get_with_len::<f32>(self.len.get())?;
        fill_hann(&mut window, self.len, Dft::WINDOW_SCALE);
        Ok(Spectrum {
            len: self.len,
            re: pools.get_with_len::<f32>(bins)?,
            im: pools.get_with_len::<f32>(bins)?,
            window,
            work: self.dft.work(pools)?,
        })
    }
}

impl Spectrum {
    /// Imaginary parts of bins `0..=N/2`. After `forward`, the DC and
    /// Nyquist bins are zero.
    #[must_use]
    pub fn im(&self) -> &[f32] {
        &self.im
    }

    /// Real parts of bins `0..=N/2`.
    #[must_use]
    pub fn re(&self) -> &[f32] {
        &self.re
    }
}

/// `A0 − A0·cos(2πn / (N − 1))` times `scale`, the backend's gain
/// correction.
pub(crate) fn fill_hann(window: &mut [f32], len: FftLen, scale: f32) {
    let step = TAU / len.get().saturating_sub(1).to_f32().unwrap_or(f32::NAN);
    for (n, value) in window.iter_mut().enumerate() {
        let phase = step * n.to_f32().unwrap_or(f32::NAN);
        *value = consts::HANN_A0.mul_add(-phase.cos(), consts::HANN_A0) * scale;
    }
}

#[cfg(test)]
pub(crate) fn hann(len: FftLen, scale: f32) -> Box<[f32]> {
    let mut window = vec![0.0; len.get()].into_boxed_slice();
    fill_hann(&mut window, len, scale);
    window
}
