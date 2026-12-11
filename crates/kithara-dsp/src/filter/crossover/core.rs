use std::num::NonZeroUsize;

use biquad::Hertz;
use fearless_simd::Simd;

use super::{gain, validate};
use crate::{
    backend::{
        crossover,
        route::{route, table},
    },
    filter::FilterError,
};

/// Planar LR4 crossovers with later-frequency allpass compensation on TPT sections.
#[non_exhaustive]
pub struct Crossover {
    channels: NonZeroUsize,
    frequencies: Box<[Hertz<f64>]>,
    splits: Box<[crossover::Split]>,
    prepared: Box<[f64]>,
}

impl Crossover {
    /// Allocates zeroed state for ascending crossovers; an empty list is one identity band.
    ///
    /// # Errors
    /// Returns [`FilterError::Parameters`] for nonfinite/nonpositive rate or frequencies,
    /// crossovers not strictly increasing below Nyquist, or an unrepresentable design.
    pub fn new(
        channels: NonZeroUsize,
        frequencies: &[Hertz<f64>],
        sample_rate: Hertz<f64>,
    ) -> Result<Self, FilterError> {
        validate(frequencies.iter().copied(), sample_rate)?;
        let designs = frequencies
            .iter()
            .map(|&frequency| gain(frequency, sample_rate))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Self {
            channels,
            frequencies: frequencies.into(),
            splits: designs
                .iter()
                .enumerate()
                .map(|(index, gain)| {
                    crossover::Split::new(
                        channels,
                        *gain,
                        designs.iter().copied().skip(index.saturating_add(1)),
                    )
                })
                .collect(),
            prepared: designs.into_boxed_slice(),
        })
    }

    /// Writes channel-major ascending bands over the common prefix of `input` and `bands`.
    /// For each channel `ch`, band `b` is written at `bands[ch][b * frames .. (b + 1) * frames]`.
    /// Missing channels or `frames == 0` is a no-op with state untouched; extra channels and
    /// trailing samples stay untouched.
    pub fn split(&mut self, input: &[&[f32]], bands: &mut [&mut [f32]]) -> usize {
        route!(table::crossover => (self, input, bands))
    }

    /// Inline-always, as `fearless_simd` requires of the code between
    /// `dispatch!` and its ops, so they compile in the target-feature context.
    #[inline(always)]
    pub(crate) fn split_simd<S: Simd>(
        simd: S,
        filter: &mut Self,
        input: &[&[f32]],
        bands: &mut [&mut [f32]],
    ) -> usize {
        filter.split_with(input, bands, |splits, input, bands, frames| {
            crossover::process_kernel(simd, splits, input, bands, frames);
        })
    }

    pub(crate) fn split_scalar(
        filter: &mut Self,
        input: &[&[f32]],
        bands: &mut [&mut [f32]],
    ) -> usize {
        filter.split_with(input, bands, crossover::process_scalar)
    }

    #[inline(always)]
    fn split_with(
        &mut self,
        input: &[&[f32]],
        bands: &mut [&mut [f32]],
        process: impl FnOnce(&mut [crossover::Split], &[&[f32]], &mut [&mut [f32]], usize),
    ) -> usize {
        let Some(input) = input.get(..self.channels.get()) else {
            return 0;
        };
        let Some(bands) = bands.get_mut(..self.channels.get()) else {
            return 0;
        };
        let band_count = self.splits.len().saturating_add(1);
        let frames = input.iter().map(|plane| plane.len()).min().unwrap_or(0);
        let frames = bands.iter().fold(frames, |count, plane| {
            count.min(plane.len().checked_div(band_count).unwrap_or(0))
        });
        if frames == 0 {
            return 0;
        }
        process(&mut self.splits, input, bands, frames);
        frames
    }

    /// Clears every section's history without allocation or coefficient changes.
    pub fn reset(&mut self) {
        for split in &mut self.splits {
            split.reset();
        }
    }

    /// Atomically retunes every section, clearing history without allocation.
    ///
    /// # Errors
    /// Returns [`FilterError::Parameters`] if the rate cannot represent every crossover.
    /// A refusal leaves the active design and history unchanged.
    pub fn update_sample_rate(&mut self, sample_rate: Hertz<f64>) -> Result<(), FilterError> {
        validate(self.frequencies.iter().copied(), sample_rate)?;
        for (frequency, prepared) in self.frequencies.iter().zip(self.prepared.iter_mut()) {
            *prepared = gain(*frequency, sample_rate)?;
        }
        for (index, (split, prepared)) in self.splits.iter_mut().zip(&self.prepared).enumerate() {
            split.retune(
                *prepared,
                self.prepared.iter().copied().skip(index.saturating_add(1)),
            );
        }
        Ok(())
    }
}
