use std::{array, collections::BTreeMap, f64::consts::PI};

use kithara_blob::{BlobError, Writer};
use kithara_bufpool::{HasPool, PoolRegion, SampleBuffer};
use kithara_dsp::{
    filter::FilterError,
    spectrum::{Fft, FftLen, Spectrum},
};
use num_traits::ToPrimitive;

use super::{WaveformAnalyzer, waveform::window_index};
use crate::{
    AnalyzerError, Spectrogram,
    resume::{Levels, RowResume},
};

struct Triangle {
    weights: Box<[f64]>,
    first: usize,
}

impl Triangle {
    fn new(row: usize, bin_hz: f64, len: usize) -> Self {
        let centre = Spectrogram::row_hz(row).unwrap_or_default() / bin_hz;
        let size = len.to_f64().unwrap_or_default();
        if centre > size / 2.0 {
            return Self {
                weights: Box::default(),
                first: 0,
            };
        }
        let ratio = 2.0_f64.powf(1.0 / 12.0);
        let left = (centre - centre / ratio).max(1.0);
        let right = (centre * ratio - centre).max(1.0);
        let first = (centre - left).ceil().to_usize().unwrap_or_default();
        let last = (centre + right)
            .floor()
            .to_usize()
            .unwrap_or_default()
            .min(len / 2);
        let mut reference = 0.0;
        let mut weights: Box<[f64]> = (first..=last)
            .map(|bin| {
                let offset = bin.to_f64().unwrap_or_default() - centre;
                let width = if offset < 0.0 { left } else { right };
                let weight = (1.0 - offset.abs() / width).max(0.0);
                reference += weight * hann_amplitude(offset, size).powi(2);
                weight
            })
            .collect();
        for weight in &mut weights {
            *weight /= reference;
        }
        Self { weights, first }
    }

    fn level(&self, spectrum: &Spectrum) -> u8 {
        let mut power = 0.0;
        for (bin, weight) in (self.first..).zip(&self.weights) {
            let re = f64::from(spectrum.re()[bin]);
            let im = f64::from(spectrum.im()[bin]);
            power += weight * re.mul_add(re, im * im);
        }
        let db = 10.0 * power.log10();
        (255.0 * (1.0 - db / Spectrogram::FLOOR_DB).clamp(0.0, 1.0))
            .round()
            .to_u8()
            .unwrap_or_default()
    }
}

/// The symmetric Hann response to the positive frequency of a unit sine.
fn hann_amplitude(offset: f64, len: f64) -> f64 {
    let dirichlet = |bin: f64| {
        if bin.abs() < 1e-10 {
            len
        } else {
            (PI * bin).sin() / (PI * bin / len).sin()
        }
    };
    let step = len / (len - 1.0);
    0.25 * dirichlet(offset) + 0.125 * (dirichlet(offset - step) + dirichlet(offset + step))
}

pub(super) struct Rows {
    windows: BTreeMap<u64, (usize, Levels)>,
    history: SampleBuffer,
    fft: Fft,
    mono: SampleBuffer,
    spectrum: Spectrum,
    table: [Triangle; Spectrogram::ROWS],
}

impl Rows {
    pub(super) fn new<S: HasPool<f32>>(
        rate: u32,
        len: usize,
        pools: &PoolRegion<S>,
    ) -> Result<Self, AnalyzerError> {
        let fft = Fft::new(FftLen::new(len)?)?;
        let bin_hz = f64::from(rate) / len.to_f64().ok_or(FilterError::Shape)?;
        Ok(Self {
            history: pools.get::<f32>(),
            spectrum: fft.spectrum(pools)?,
            mono: pools.get_with_len::<f32>(len)?,
            table: array::from_fn(|row| Triangle::new(row, bin_hz, len)),
            fft,
            windows: BTreeMap::new(),
        })
    }

    pub(super) fn capture(&mut self, index: u64, stereo: &[f32]) -> Result<(), AnalyzerError> {
        let levels = self.reduce(stereo)?;
        let offset = self.history.len();
        self.history.try_extend_from_slice(&self.mono)?;
        self.windows.insert(index, (offset, levels));
        Ok(())
    }

    fn reduce(&mut self, stereo: &[f32]) -> Result<Levels, AnalyzerError> {
        let frames = stereo.as_chunks::<2>().0;
        for (sample, [left, right]) in self.mono.iter_mut().zip(frames) {
            *sample = 0.5 * left + 0.5 * right;
        }
        self.transform(frames.len())
    }

    pub(super) fn restore(
        &mut self,
        record: RowResume,
        indices: impl Iterator<Item = u64>,
    ) -> Result<(), BlobError> {
        let len = self.mono.len();
        if record.levels.len().checked_mul(len) != Some(record.samples.len()) {
            return Err(BlobError::Corrupt);
        }
        self.history.ensure_len(record.samples.len())?;
        self.history.truncate(record.samples.len());
        self.history.copy_from_slice(&record.samples);
        self.windows = indices
            .zip(record.levels)
            .enumerate()
            .map(|(slot, (index, levels))| (index, (slot * len, levels)))
            .collect();
        Ok(())
    }

    fn transform(&mut self, frames: usize) -> Result<Levels, AnalyzerError> {
        let samples = &self.mono[..frames];
        self.fft.forward(samples, &mut self.spectrum)?;
        Ok(array::from_fn(|row| self.table[row].level(&self.spectrum)))
    }

    pub(super) fn write_resume(&self, writer: &mut Writer<'_>) {
        for (_, levels) in self.windows.values() {
            writer.write_bytes(levels);
        }
        writer.write_len(self.history.len());
        for &(offset, _) in self.windows.values() {
            for &sample in &self.history[offset..offset + self.mono.len()] {
                writer.write_f32(sample);
            }
        }
    }
}

impl WaveformAnalyzer {
    /// Fold window levels by maximum. Return no image when capture is off.
    /// A zero ceiling gives an empty image.
    ///
    /// # Errors
    /// Invalid source coordinates or a failed transform of the covered tail.
    pub fn spectrogram(
        &mut self,
        columns: usize,
        extent: Option<u64>,
    ) -> Result<Option<Spectrogram>, AnalyzerError> {
        let total = self
            .column_count(extent)?
            .div_ceil(crate::consts::COLUMNS as u64);
        let ceiling = columns.min(Spectrogram::MAX_COLUMNS) as u64;
        let stride = total.div_ceil(ceiling.max(1)).max(1);
        let count =
            usize::try_from(total.div_ceil(stride).min(ceiling)).map_err(|_| FilterError::Shape)?;
        if self.rows.is_none() {
            return Ok(None);
        }
        let mut cells = vec![0; count * Spectrogram::ROWS];
        for (column, target) in cells
            .as_chunks_mut::<{ Spectrogram::ROWS }>()
            .0
            .iter_mut()
            .enumerate()
        {
            let start = column as u64 * stride;
            for position in start..total.min(start.saturating_add(stride)) {
                let Some(levels) = self.window_levels(window_index(position), extent)? else {
                    target.fill(0);
                    break;
                };
                for (cell, level) in target.iter_mut().zip(levels) {
                    *cell = (*cell).max(level);
                }
            }
        }
        Spectrogram::try_from((count, cells))
            .map(Some)
            .map_err(|_| FilterError::Shape.into())
    }

    fn window_levels(
        &mut self,
        index: u64,
        extent: Option<u64>,
    ) -> Result<Option<Levels>, AnalyzerError> {
        let span = self.window_span(index).ok_or(FilterError::Shape)?;
        if let Some(rows) = &mut self.rows
            && let Some(&(offset, levels)) = rows.windows.get(&index)
        {
            let Some(limit) = extent.filter(|limit| *limit < span.end) else {
                return Ok(Some(levels));
            };
            let frames = usize::try_from(limit.saturating_sub(span.start))
                .map_err(|_| FilterError::Shape)?;
            rows.mono[..frames].copy_from_slice(&rows.history[offset..offset + frames]);
            return rows.transform(frames).map(Some);
        }
        let Some(extent) = extent else {
            return Ok(None);
        };
        let Some(frames) = self.covered_prefix(index, extent)? else {
            return Ok(None);
        };
        let held = self.partial.get(&index).ok_or(FilterError::Shape)?;
        let rows = self.rows.as_mut().ok_or(FilterError::Shape)?;
        rows.reduce(&held.samples[..frames * 2]).map(Some)
    }
}
