use std::{
    f32,
    f64::consts::{PI, TAU},
};

use kithara_bufpool::{HasPool, PoolError, PoolRegion, SampleBuffer};
use num_traits::ToPrimitive;

use super::{Fft, FftLen, Spectrum, SpectrumError};
use crate::backend::route::table::fft_dft::Dft;

/// Hop advance as a fraction of the FFT frame length.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum HopFraction {
    /// Half-frame hop (`N / 2`) with two overlapping synthesis windows.
    #[default]
    Half,
    /// Quarter-frame hop (`N / 4`) with four overlapping synthesis windows.
    Quarter,
}

impl HopFraction {
    /// Hop length in frames for FFT length `len`.
    #[must_use]
    pub const fn frames(self, len: FftLen) -> usize {
        match self {
            Self::Half => len.get() / 2,
            Self::Quarter => len.get() / 4,
        }
    }

    const fn overlap(self) -> usize {
        const HALF_OVERLAP: usize = 2;
        const QUARTER_OVERLAP: usize = 4;

        match self {
            Self::Half => HALF_OVERLAP,
            Self::Quarter => QUARTER_OVERLAP,
        }
    }
}

/// Random-phase STFT overlap-add sustain for one mono stream.
///
/// Each hop keeps bin magnitudes, replaces interior phases, and overlap-adds
/// the inverse frame. Stream buffers come from the caller region at construction.
#[non_exhaustive]
pub struct SpectralSustain {
    fft: Fft,
    hop_fraction: HopFraction,
    analysis: SampleBuffer,
    frame: SampleBuffer,
    output: SampleBuffer,
    synthesis: SampleBuffer,
    spectrum: Spectrum,
    hop_index: u64,
    seed: u64,
    cursor: usize,
    until_hop: usize,
    warm_hops: usize,
}

impl SpectralSustain {
    /// Builds analysis and synthesis windows and takes stream buffers from `pools`.
    ///
    /// # Errors
    /// [`PoolError`] when the buffers do not fit the region.
    pub fn new<S>(
        fft: Fft,
        hop_fraction: HopFraction,
        seed: u64,
        pools: &PoolRegion<S>,
    ) -> Result<Self, PoolError>
    where
        S: HasPool<f32>,
    {
        let len = fft.size().get();
        let hop = hop_fraction.frames(fft.size());
        let mut analysis = pools.get_with_len::<f32>(len)?;
        let mut synthesis = pools.get_with_len::<f32>(len)?;
        let frame = pools.get_with_len::<f32>(len)?;
        let output = pools.get_with_len::<f32>(len)?;
        let spectrum = fft.spectrum(pools)?;
        let len_f64 = len.to_f64().unwrap_or(0.0);
        let hop_f64 = hop.to_f64().unwrap_or(0.0);
        let (analysis_power_sum, synthesis_power_sum) = analysis.iter_mut().enumerate().fold(
            (0.0_f64, 0.0_f64),
            |(a_sum, s_sum), (n, analysis_sample)| {
                let n_f64 = n.to_f64().unwrap_or(0.0);
                let hann_n = periodic_hann(n_f64, len_f64);
                *analysis_sample = (hann_n * f64::from(Dft::WINDOW_SCALE))
                    .to_f32()
                    .unwrap_or(0.0);
                let raw_syn_n = raw_synthesis(hop_fraction, n_f64, len_f64, hann_n);
                (a_sum + hann_n * hann_n, s_sum + raw_syn_n * raw_syn_n)
            },
        );
        let power = (analysis_power_sum / len_f64) * (synthesis_power_sum / hop_f64);
        let gain = if power.is_finite() && power > 0.0 {
            power.sqrt().recip()
        } else {
            1.0
        };
        for (n, synthesis_sample) in synthesis.iter_mut().enumerate() {
            let n_f64 = n.to_f64().unwrap_or(0.0);
            let hann_n = periodic_hann(n_f64, len_f64);
            let raw_syn_n = raw_synthesis(hop_fraction, n_f64, len_f64, hann_n);
            *synthesis_sample = (raw_syn_n * gain).to_f32().unwrap_or(0.0);
        }
        Ok(Self {
            fft,
            hop_fraction,
            analysis,
            frame,
            output,
            synthesis,
            spectrum,
            seed,
            hop_index: 0,
            cursor: 0,
            until_hop: 0,
            warm_hops: 0,
        })
    }

    fn advance_cursor(&mut self, steps: usize) {
        let len = self.size().get();
        let next = self.cursor.wrapping_add(steps);
        self.cursor = if next >= len {
            next.wrapping_sub(len)
        } else {
            next
        };
    }

    fn drain_pending(&mut self, count: usize) -> Result<(), SpectrumError> {
        let len = self.size().get();
        let count = count.min(len);
        let first = len.saturating_sub(self.cursor).min(count);
        let second = count.saturating_sub(first);
        self.output
            .get_mut(self.cursor..self.cursor.saturating_add(first))
            .ok_or(SpectrumError::Shape)?
            .fill(0.0);
        if second != 0 {
            self.output
                .get_mut(..second)
                .ok_or(SpectrumError::Shape)?
                .fill(0.0);
        }
        self.advance_cursor(count);
        self.until_hop = 0;
        Ok(())
    }

    /// Hop length in frames.
    #[must_use]
    pub const fn hop(&self) -> usize {
        self.hop_fraction.frames(self.size())
    }

    /// Sustains `window` into `output` without allocation.
    ///
    /// # Errors
    /// [`SpectrumError::Shape`] when `window` length is not the FFT size.
    pub fn process(&mut self, window: &[f32], output: &mut [f32]) -> Result<(), SpectrumError> {
        if window.len() != self.size().get() {
            return Err(SpectrumError::Shape);
        }
        if output.is_empty() {
            return Ok(());
        }
        let overlap = self.hop_fraction.overlap();
        while self.warm_hops < overlap {
            self.step_hop(window)?;
        }
        self.process_with(output, |_, frame| frame.copy_from_slice(window))
    }

    /// Writes sustained samples into `output` and reads each analysis window from `read_window`.
    ///
    /// # Errors
    /// [`SpectrumError::Shape`] when a stream buffer length does not match the FFT.
    pub fn process_with<F>(
        &mut self,
        output: &mut [f32],
        mut read_window: F,
    ) -> Result<(), SpectrumError>
    where
        F: FnMut(usize, &mut [f32]),
    {
        if output.is_empty() {
            return Ok(());
        }
        let len = self.size().get();
        let overlap = self.hop_fraction.overlap();
        let hop = self.hop();
        while self.warm_hops < overlap {
            if self.until_hop != 0 {
                self.drain_pending(self.until_hop)?;
            }
            read_window(0, &mut self.frame);
            self.synthesize_current_frame()?;
            self.until_hop = hop;
            self.warm_hops = self.warm_hops.saturating_add(1);
        }
        let mut written = 0_usize;
        while written < output.len() {
            if self.until_hop == 0 {
                read_window(written, &mut self.frame);
                self.synthesize_current_frame()?;
                self.until_hop = hop;
            }
            let step = output
                .len()
                .saturating_sub(written)
                .min(self.until_hop)
                .min(len.saturating_sub(self.cursor));
            if step == 0 {
                return Err(SpectrumError::Shape);
            }
            let dst = output
                .get_mut(written..written.saturating_add(step))
                .ok_or(SpectrumError::Shape)?;
            let src = self
                .output
                .get_mut(self.cursor..self.cursor.saturating_add(step))
                .ok_or(SpectrumError::Shape)?;
            dst.copy_from_slice(src);
            src.fill(0.0);
            self.advance_cursor(step);
            self.until_hop = self.until_hop.wrapping_sub(step);
            written = written.saturating_add(step);
        }
        Ok(())
    }

    fn randomize_spectrum(&mut self) -> Result<(), SpectrumError> {
        const BIN_EDGE_COUNT: usize = 2;
        const MANTISSA_SHIFT: u32 = 41;
        const UNIT_F32_BITS: u32 = 0x3f80_0000;

        let [re, im] = self.spectrum.planes_mut();
        if re.len() != im.len() {
            return Err(SpectrumError::Shape);
        }
        if let Some(dc_re) = re.first_mut() {
            *dc_re = 0.0;
        }
        if let Some(dc_im) = im.first_mut() {
            *dc_im = 0.0;
        }
        if let Some(nyquist_re) = re.last_mut() {
            *nyquist_re = 0.0;
        }
        if let Some(nyquist_im) = im.last_mut() {
            *nyquist_im = 0.0;
        }
        let mut state = hop_splitmix_state(self.seed, self.hop_index);
        self.hop_index = self.hop_index.wrapping_add(1);
        let interior = re.len().saturating_sub(BIN_EDGE_COUNT);
        let end = 1_usize.saturating_add(interior);
        let re_interior = re.get_mut(1..end).ok_or(SpectrumError::Shape)?;
        let im_interior = im.get_mut(1..end).ok_or(SpectrumError::Shape)?;
        for (bin_re, bin_im) in re_interior.iter_mut().zip(im_interior.iter_mut()) {
            let draw = splitmix64(&mut state);
            let unit =
                f32::from_bits(UNIT_F32_BITS | u32::try_from(draw >> MANTISSA_SHIFT).unwrap_or(0))
                    - 1.0;
            let angle = unit * f32::consts::TAU;
            let (sin, cos) = angle.sin_cos();
            let real = f64::from(*bin_re);
            let imag = f64::from(*bin_im);
            let mag = (real * real + imag * imag).sqrt();
            *bin_re = (mag * f64::from(cos)).to_f32().unwrap_or(0.0);
            *bin_im = (mag * f64::from(sin)).to_f32().unwrap_or(0.0);
        }
        Ok(())
    }

    /// Clears stream history and starts the hop clock again.
    pub fn reset(&mut self) {
        self.output.fill(0.0);
        self.frame.fill(0.0);
        self.spectrum.re_mut().fill(0.0);
        self.spectrum.im_mut().fill(0.0);
        self.cursor = 0;
        self.hop_index = 0;
        self.until_hop = 0;
        self.warm_hops = 0;
    }

    /// FFT length of this kernel.
    #[must_use]
    pub const fn size(&self) -> FftLen {
        self.fft.size()
    }

    /// Analyzes `window` and overlap-adds one hop into the output ring.
    ///
    /// # Errors
    /// [`SpectrumError::Shape`] when `window` length is not the FFT size.
    pub fn step_hop(&mut self, window: &[f32]) -> Result<(), SpectrumError> {
        if window.len() != self.size().get() {
            return Err(SpectrumError::Shape);
        }
        if self.until_hop != 0 {
            self.drain_pending(self.until_hop)?;
        }
        self.frame.copy_from_slice(window);
        self.synthesize_current_frame()?;
        self.until_hop = self.hop();
        self.warm_hops = self
            .warm_hops
            .saturating_add(1)
            .min(self.hop_fraction.overlap());
        Ok(())
    }

    fn synthesize_current_frame(&mut self) -> Result<(), SpectrumError> {
        let sum = self
            .frame
            .iter()
            .fold(0.0_f64, |acc, &sample| acc + f64::from(sample));
        let len_f64 = self.size().get().to_f64().unwrap_or(0.0);
        let mean = sum / len_f64;
        if mean.is_finite() {
            let mean_f32 = mean.to_f32().unwrap_or(0.0);
            for sample in &mut *self.frame {
                *sample -= mean_f32;
            }
        }
        self.fft
            .forward_windowed(&self.frame, &mut self.spectrum, Some(&self.analysis))?;
        self.randomize_spectrum()?;
        self.fft.inverse(&mut self.spectrum, &mut self.frame)?;
        let (head, tail) = self
            .output
            .split_at_mut_checked(self.cursor)
            .ok_or(SpectrumError::Shape)?;
        let tail_len = tail.len();
        let (frame_tail, frame_head) = self
            .frame
            .split_at_checked(tail_len)
            .ok_or(SpectrumError::Shape)?;
        let (syn_tail, syn_head) = self
            .synthesis
            .split_at_checked(tail_len)
            .ok_or(SpectrumError::Shape)?;
        let _ = crate::mul_add(frame_tail, syn_tail, tail);
        if !head.is_empty() {
            let _ = crate::mul_add(frame_head, syn_head, head);
        }
        Ok(())
    }
}

fn hop_splitmix_state(seed: u64, hop_index: u64) -> u64 {
    let mut seed_state = seed;
    let seed_draw = splitmix64(&mut seed_state);
    let mut hop_state = hop_index ^ seed_draw;
    let _ = splitmix64(&mut hop_state);
    hop_state
}

fn periodic_hann(n_f64: f64, len_f64: f64) -> f64 {
    0.5 * (1.0 - (TAU * n_f64 / len_f64).cos())
}

fn raw_synthesis(hop_fraction: HopFraction, n_f64: f64, len_f64: f64, hann_n: f64) -> f64 {
    match hop_fraction {
        HopFraction::Half => (PI * n_f64 / len_f64).sin(),
        HopFraction::Quarter => hann_n,
    }
}

fn splitmix64(state: &mut u64) -> u64 {
    const SPLITMIX_GAMMA: u64 = 0x9e37_79b9_7f4a_7c15;
    const SPLITMIX_MUL_A: u64 = 0xbf58_476d_1ce4_e5b9;
    const SPLITMIX_MUL_B: u64 = 0x94d0_49bb_1331_11eb;
    const SPLITMIX_SHIFT_A: u32 = 30;
    const SPLITMIX_SHIFT_B: u32 = 27;
    const SPLITMIX_SHIFT_C: u32 = 31;

    *state = state.wrapping_add(SPLITMIX_GAMMA);
    let mut z = *state;
    z = (z ^ (z >> SPLITMIX_SHIFT_A)).wrapping_mul(SPLITMIX_MUL_A);
    z = (z ^ (z >> SPLITMIX_SHIFT_B)).wrapping_mul(SPLITMIX_MUL_B);
    z ^ (z >> SPLITMIX_SHIFT_C)
}

#[cfg(test)]
mod spectral_sustain_tests;
