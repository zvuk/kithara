use std::{f32::consts::TAU, mem};

use kithara_bufpool::{HasPool, PoolError, PoolRegion, SampleBuffer};
use num_traits::ToPrimitive;

use super::{Fft, Spectrum, SpectrumError};
use crate::backend::route::table::fft_dft::Dft;

/// Mono spectral editing with periodic Hann windows and a quarter-frame hop.
///
/// The output is delayed by exactly one FFT length. Feed zeros to drain the
/// tail. All stream buffers come from the caller's region at construction.
pub struct ShortTime {
    fft: Fft,
    spectrum: Spectrum,
    input: SampleBuffer,
    output: SampleBuffer,
    frame: SampleBuffer,
    analysis: SampleBuffer,
    synthesis: SampleBuffer,
    cursor: usize,
    until_hop: usize,
    warmup: usize,
}

impl ShortTime {
    /// Takes the transform and prepares its stream buffers.
    ///
    /// # Errors
    /// [`PoolError`] when the buffers do not fit the region.
    pub fn new<S>(fft: Fft, pools: &PoolRegion<S>) -> Result<Self, PoolError>
    where
        S: HasPool<f32>,
    {
        let len = fft.size().get();
        let mut analysis = pools.get_with_len::<f32>(len)?;
        let mut synthesis = pools.get_with_len::<f32>(len)?;
        let step = TAU / len.to_f32().unwrap_or(f32::NAN);
        for (index, (analysis, synthesis)) in
            analysis.iter_mut().zip(synthesis.iter_mut()).enumerate()
        {
            let phase = step * index.to_f32().unwrap_or(f32::NAN);
            let window = 0.5 * (1.0 - phase.cos());
            *analysis = window * Dft::WINDOW_SCALE;
            *synthesis = window / 1.5;
        }
        Ok(Self {
            spectrum: fft.spectrum(pools)?,
            input: pools.get_with_len::<f32>(len)?,
            output: pools.get_with_len::<f32>(len)?,
            frame: pools.get_with_len::<f32>(len)?,
            analysis,
            synthesis,
            cursor: 0,
            until_hop: len / 4,
            warmup: len,
            fft,
        })
    }

    /// The fixed delay in mono frames.
    #[must_use]
    pub const fn latency(&self) -> usize {
        self.fft.size().get()
    }

    /// Clears stream history and starts the hop clock again.
    pub fn reset(&mut self) {
        self.input.fill(0.0);
        self.output.fill(0.0);
        self.frame.fill(0.0);
        self.spectrum.re_mut().fill(0.0);
        self.spectrum.im_mut().fill(0.0);
        self.cursor = 0;
        self.until_hop = self.latency() / 4;
        self.warmup = self.latency();
    }

    /// Processes equal-length mono slices without allocation.
    ///
    /// Calls `edit` once per completed hop, including zero-padded startup
    /// windows. The callback edits `[real, imaginary]` planes of fixed length.
    /// Block boundaries do not change the hop clock or output.
    ///
    /// # Errors
    /// [`SpectrumError::Shape`] when the slice lengths differ. This error
    /// leaves stream state and output unchanged.
    pub fn process<F: FnMut([&mut [f32]; 2])>(
        &mut self,
        input: &[f32],
        output: &mut [f32],
        mut edit: F,
    ) -> Result<(), SpectrumError> {
        if input.len() != output.len() {
            return Err(SpectrumError::Shape);
        }
        for (&sample, out) in input.iter().zip(output.iter_mut()) {
            let pending = self
                .output
                .get_mut(self.cursor)
                .ok_or(SpectrumError::Shape)?;
            *out = mem::take(pending);
            if self.warmup != 0 {
                *out = 0.0;
                self.warmup = self.warmup.wrapping_sub(1);
            }
            *self
                .input
                .get_mut(self.cursor)
                .ok_or(SpectrumError::Shape)? = sample;
            self.cursor = self.cursor.wrapping_add(1);
            if self.cursor == self.latency() {
                self.cursor = 0;
            }
            self.until_hop = self.until_hop.wrapping_sub(1);
            if self.until_hop == 0 {
                self.process_hop(&mut edit)?;
                self.until_hop = self.latency() / 4;
            }
        }
        Ok(())
    }

    fn process_hop(&mut self, edit: &mut impl FnMut([&mut [f32]; 2])) -> Result<(), SpectrumError> {
        let (head, tail) = self
            .input
            .split_at_checked(self.cursor)
            .ok_or(SpectrumError::Shape)?;
        for (frame, sample) in self.frame.iter_mut().zip(tail.iter().chain(head)) {
            *frame = *sample;
        }
        self.fft
            .forward_windowed(&self.frame, &mut self.spectrum, Some(&self.analysis))?;
        edit(self.spectrum.planes_mut());
        self.fft.inverse(&mut self.spectrum, &mut self.frame)?;
        let (head, tail) = self
            .output
            .split_at_mut_checked(self.cursor)
            .ok_or(SpectrumError::Shape)?;
        for ((pending, sample), window) in tail
            .iter_mut()
            .chain(head)
            .zip(self.frame.iter())
            .zip(self.synthesis.iter())
        {
            *pending = sample.mul_add(*window, *pending);
        }
        Ok(())
    }
}
