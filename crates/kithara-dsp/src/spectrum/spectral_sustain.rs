use std::f64::consts::{PI, TAU};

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
/// Each hop preserves bin magnitudes, diffuses peak-lobe phases, and overlap-adds
/// the inverse frame. Stream buffers come from the caller region at construction.
#[non_exhaustive]
pub struct SpectralSustain {
    fft: Fft,
    hop_fraction: HopFraction,
    analysis: SampleBuffer,
    bin_work: SampleBuffer,
    frame: SampleBuffer,
    output: SampleBuffer,
    ring_frame: SampleBuffer,
    synthesis: SampleBuffer,
    synthesis_dft: SampleBuffer,
    spectrum: Spectrum,
    gain_seeded: bool,
    last_gain: f32,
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
        const BIN_WORK_PLANES: usize = 5;

        let len = fft.size().get();
        let bins = fft.size().bins();
        let mut analysis = pools.get_with_len::<f32>(len)?;
        let bin_work = pools.get_with_len::<f32>(bins.saturating_mul(BIN_WORK_PLANES))?;
        let frame = pools.get_with_len::<f32>(len)?;
        let output = pools.get_with_len::<f32>(len)?;
        let ring_frame = pools.get_with_len::<f32>(len)?;
        let mut synthesis = pools.get_with_len::<f32>(len)?;
        let mut synthesis_dft = pools.get_with_len::<f32>(len)?;
        let spectrum = fft.spectrum(pools)?;
        fill_root_hann(
            [&mut analysis, &mut synthesis, &mut synthesis_dft],
            hop_fraction.overlap(),
        );
        Ok(Self {
            fft,
            hop_fraction,
            analysis,
            bin_work,
            frame,
            output,
            ring_frame,
            synthesis,
            synthesis_dft,
            spectrum,
            seed,
            gain_seeded: false,
            last_gain: 1.0,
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

    /// Writes sustained samples into `output` from frames filled by `read_window`.
    ///
    /// `read_window` receives the hop start offset inside `output` (`0` during cold
    /// warm-up) and a mutable frame slice of length `size()`.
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
        warm_stream(self, &mut read_window)?;
        emit_stream(self, output, &mut read_window)
    }

    /// Clears stream history and starts the hop clock again.
    pub fn reset(&mut self) {
        self.output.fill(0.0);
        self.frame.fill(0.0);
        self.ring_frame.fill(0.0);
        self.bin_work.fill(0.0);
        self.spectrum.re_mut().fill(0.0);
        self.spectrum.im_mut().fill(0.0);
        self.cursor = 0;
        self.hop_index = 0;
        self.until_hop = 0;
        self.warm_hops = 0;
        self.last_gain = 1.0;
        self.gain_seeded = false;
    }

    /// FFT length of this kernel.
    #[must_use]
    pub const fn size(&self) -> FftLen {
        self.fft.size()
    }

    /// Analyzes `window` and overlap-adds one hop into the output ring.
    ///
    /// Any unread samples remaining in the current hop are discarded before
    /// synthesizing and overlap-adding `window`.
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
        let next_warm = self
            .warm_hops
            .saturating_add(1)
            .min(self.hop_fraction.overlap());
        synthesize_hop(self, next_warm == self.hop_fraction.overlap())?;
        self.until_hop = self.hop();
        self.warm_hops = next_warm;
        Ok(())
    }
}

fn analyze_pending_ring(sustain: &mut SpectralSustain) -> Result<(), SpectrumError> {
    let (head, tail) = sustain
        .output
        .split_at_checked(sustain.cursor)
        .ok_or(SpectrumError::Shape)?;
    let (ring_tail, ring_head) = sustain
        .ring_frame
        .split_at_mut_checked(tail.len())
        .ok_or(SpectrumError::Shape)?;
    if ring_head.len() != head.len() {
        return Err(SpectrumError::Shape);
    }
    ring_tail.copy_from_slice(tail);
    ring_head.copy_from_slice(head);
    sustain.fft.forward_windowed(
        &sustain.ring_frame,
        &mut sustain.spectrum,
        Some(&sustain.synthesis_dft),
    )?;
    let bins = sustain.size().bins();
    let [q_re, q_im, ..] = split_bin_work(&mut sustain.bin_work, bins)?;
    q_re.copy_from_slice(sustain.spectrum.re());
    q_im.copy_from_slice(sustain.spectrum.im());
    Ok(())
}

fn apply_hop_level(sustain: &mut SpectralSustain, target_rms: f64) -> Result<(), SpectrumError> {
    const MAX_GAIN: f64 = 2.0;
    const MIN_GAIN: f64 = 0.5;
    const SILENT_RMS: f64 = 1.0e-12;

    if target_rms <= SILENT_RMS {
        sustain.last_gain = 1.0;
        sustain.gain_seeded = false;
        return Ok(());
    }
    let hop = sustain.hop();
    let first = sustain.output.len().saturating_sub(sustain.cursor).min(hop);
    let second = hop.saturating_sub(first);
    let energy = slice_energy(
        sustain
            .output
            .get(sustain.cursor..sustain.cursor.saturating_add(first))
            .ok_or(SpectrumError::Shape)?,
    ) + slice_energy(sustain.output.get(..second).ok_or(SpectrumError::Shape)?);
    let hop_rms = (energy / hop.to_f64().unwrap_or(1.0)).sqrt();
    let target_gain = if hop_rms > SILENT_RMS {
        (target_rms / hop_rms)
            .clamp(MIN_GAIN, MAX_GAIN)
            .to_f32()
            .unwrap_or(1.0)
    } else {
        1.0
    };
    if !sustain.gain_seeded {
        sustain.last_gain = target_gain;
        sustain.gain_seeded = true;
    }
    let hop_f32 = hop.to_f32().unwrap_or(1.0);
    let ramp = (sustain.last_gain, target_gain - sustain.last_gain);
    ramp_samples(
        sustain
            .output
            .get_mut(sustain.cursor..sustain.cursor.saturating_add(first))
            .ok_or(SpectrumError::Shape)?,
        (0, hop_f32),
        ramp,
    );
    if second != 0 {
        ramp_samples(
            sustain
                .output
                .get_mut(..second)
                .ok_or(SpectrumError::Shape)?,
            (first, hop_f32),
            ramp,
        );
    }
    sustain.last_gain = target_gain;
    Ok(())
}

fn climb_to_peak(mags: &[f32], start: usize, last_bin: usize) -> usize {
    const CLIMB_STEPS: usize = 3;

    let mut p = start.min(last_bin).max(1);
    for _ in 0..CLIMB_STEPS {
        let here = mags.get(p).copied().unwrap_or(0.0);
        let left = if p > 1 {
            mags.get(p.wrapping_sub(1)).copied().unwrap_or(0.0)
        } else {
            0.0
        };
        let right = if p < last_bin {
            mags.get(p.wrapping_add(1)).copied().unwrap_or(0.0)
        } else {
            0.0
        };
        if left > here && left >= right {
            p = p.wrapping_sub(1);
        } else if right > here {
            p = p.wrapping_add(1);
        } else {
            break;
        }
    }
    p
}

fn correlate_lobes(
    mags: &mut [f32],
    [re, im]: [&[f32]; 2],
    [q_re, q_im]: [&[f32]; 2],
    [c_re, c_im]: [&mut [f32]; 2],
) {
    if let Some(dc_mag) = mags.first_mut() {
        *dc_mag = 0.0;
    }
    for ((mag, &xr), &xi) in mags.iter_mut().zip(re.iter()).zip(im.iter()).skip(1) {
        *mag = (f64::from(xr) * f64::from(xr) + f64::from(xi) * f64::from(xi))
            .sqrt()
            .to_f32()
            .unwrap_or(0.0);
    }
    c_re.fill(0.0);
    c_im.fill(0.0);
    let last_bin = mags.len().saturating_sub(1);
    let zipped = re.iter().zip(im.iter()).zip(q_re.iter().zip(q_im.iter()));
    for (k, (((&xr, &xi), &qr), &qi)) in zipped.enumerate().skip(1) {
        let p = climb_to_peak(mags, k, last_bin);
        if let Some(slot) = c_re.get_mut(p) {
            let dr = f64::from(qr) * f64::from(xr) + f64::from(qi) * f64::from(xi);
            *slot = (f64::from(*slot) + dr).to_f32().unwrap_or(0.0);
        }
        if let Some(slot) = c_im.get_mut(p) {
            let di = f64::from(qr) * f64::from(xi) - f64::from(qi) * f64::from(xr);
            *slot = (f64::from(*slot) + di).to_f32().unwrap_or(0.0);
        }
    }
}

fn emit_stream<F>(
    sustain: &mut SpectralSustain,
    output: &mut [f32],
    read_window: &mut F,
) -> Result<(), SpectrumError>
where
    F: FnMut(usize, &mut [f32]),
{
    let len = sustain.size().get();
    let hop = sustain.hop();
    let mut written = 0_usize;
    while written < output.len() {
        if sustain.until_hop == 0 {
            read_window(written, &mut sustain.frame);
            synthesize_hop(sustain, true)?;
            sustain.until_hop = hop;
        }
        let step = output
            .len()
            .saturating_sub(written)
            .min(sustain.until_hop)
            .min(len.saturating_sub(sustain.cursor));
        if step == 0 {
            return Err(SpectrumError::Shape);
        }
        let dst = output
            .get_mut(written..written.saturating_add(step))
            .ok_or(SpectrumError::Shape)?;
        let src = sustain
            .output
            .get_mut(sustain.cursor..sustain.cursor.saturating_add(step))
            .ok_or(SpectrumError::Shape)?;
        dst.copy_from_slice(src);
        src.fill(0.0);
        sustain.advance_cursor(step);
        sustain.until_hop = sustain.until_hop.wrapping_sub(step);
        written = written.saturating_add(step);
    }
    Ok(())
}

fn fill_root_hann([analysis, synthesis, synthesis_dft]: [&mut [f32]; 3], overlap: usize) {
    const COLA_NUMERATOR: f64 = 2.0;
    const DEFAULT_OVERLAP: f64 = 2.0;

    let len_f64 = analysis.len().to_f64().unwrap_or(0.0);
    let syn_scale = COLA_NUMERATOR / overlap.to_f64().unwrap_or(DEFAULT_OVERLAP);
    let dft_scale = f64::from(Dft::WINDOW_SCALE);
    let windows = analysis
        .iter_mut()
        .zip(synthesis.iter_mut())
        .zip(synthesis_dft.iter_mut());
    for (n, ((a_slot, s_slot), sd_slot)) in windows.enumerate() {
        let sine_n = (PI * n.to_f64().unwrap_or(0.0) / len_f64).sin();
        let syn_n = sine_n * syn_scale;
        *a_slot = (sine_n * dft_scale).to_f32().unwrap_or(0.0);
        *s_slot = syn_n.to_f32().unwrap_or(0.0);
        *sd_slot = (syn_n * dft_scale).to_f32().unwrap_or(0.0);
    }
}

fn peak_angle(is_nyquist: bool, draw: u64, [cr, ci]: [f64; 2]) -> f32 {
    const CORR_FLOOR: f64 = 1.0e-30;
    const JITTER_RAD: f64 = 0.35;
    const UNIT_DENOM: f64 = 9_007_199_254_740_992.0;
    const UNIT_SHIFT: u32 = 11;

    let unit = (draw >> UNIT_SHIFT).to_f64().unwrap_or(0.0) / UNIT_DENOM;
    let c_mag2 = cr.mul_add(cr, ci * ci);
    let angle = if is_nyquist {
        let non_neg = if c_mag2 > CORR_FLOOR {
            cr >= 0.0
        } else {
            (draw & 1) == 0
        };
        if non_neg { 0.0 } else { PI }
    } else if c_mag2 > CORR_FLOOR {
        -ci.atan2(cr) + (2.0 * unit - 1.0) * JITTER_RAD
    } else {
        unit * TAU
    };
    angle.to_f32().unwrap_or(0.0)
}

fn ramp_samples(
    samples: &mut [f32],
    (start_index, hop_f32): (usize, f32),
    (start, delta): (f32, f32),
) {
    for (offset, sample) in samples.iter_mut().enumerate() {
        let pos = start_index.saturating_add(offset).to_f32().unwrap_or(0.0);
        *sample *= start + delta * (pos / hop_f32);
    }
}

fn randomize_spectrum(sustain: &mut SpectralSustain) -> Result<(), SpectrumError> {
    let bins = sustain.size().bins();
    let [q_re, q_im, mags, c_re, c_im] = split_bin_work(&mut sustain.bin_work, bins)?;
    let [re, im] = sustain.spectrum.planes_mut();
    if re.len() != bins || im.len() != bins {
        return Err(SpectrumError::Shape);
    }
    if let Some(dc_re) = re.first_mut() {
        *dc_re = 0.0;
    }
    if let Some(dc_im) = im.first_mut() {
        *dc_im = 0.0;
    }
    if let Some(nyq_im) = im.last_mut() {
        *nyq_im = 0.0;
    }
    correlate_lobes(mags, [re, im], [q_re, q_im], [c_re, c_im]);
    let mut seed_state = sustain.seed;
    let mut state = sustain.hop_index ^ splitmix64(&mut seed_state);
    let _ = splitmix64(&mut state);
    sustain.hop_index = sustain.hop_index.wrapping_add(1);
    let last_bin = bins.saturating_sub(1);
    for (k, angle_slot) in q_re.iter_mut().enumerate().skip(1) {
        let draw = splitmix64(&mut state);
        let cr = f64::from(c_re.get(k).copied().unwrap_or(0.0));
        let ci = f64::from(c_im.get(k).copied().unwrap_or(0.0));
        *angle_slot = peak_angle(k == last_bin, draw, [cr, ci]);
    }
    rotate_bins([re, im], mags, q_re);
    Ok(())
}

fn remove_dc_and_rms(frame: &mut [f32]) -> f64 {
    let len_f64 = frame.len().to_f64().unwrap_or(0.0);
    if frame.is_empty() {
        return 0.0;
    }
    let sum = frame
        .iter()
        .fold(0.0_f64, |acc, &sample| acc + f64::from(sample));
    let mean = sum / len_f64;
    if mean.is_finite() {
        let mean_f32 = mean.to_f32().unwrap_or(0.0);
        for sample in &mut *frame {
            *sample -= mean_f32;
        }
    }
    (slice_energy(frame) / len_f64).sqrt()
}

fn rotate_bins([re, im]: [&mut [f32]; 2], mags: &[f32], angles: &[f32]) {
    let last_bin = re.len().saturating_sub(1);
    for (k, (re_k, im_k)) in re.iter_mut().zip(im.iter_mut()).enumerate().skip(1) {
        let p = if k == last_bin {
            last_bin
        } else {
            climb_to_peak(mags, k, last_bin)
        };
        let (sin, cos) = f64::from(angles.get(p).copied().unwrap_or(0.0)).sin_cos();
        let (real, imag) = (f64::from(*re_k), f64::from(*im_k));
        *re_k = (real * cos - imag * sin).to_f32().unwrap_or(0.0);
        *im_k = (real * sin + imag * cos).to_f32().unwrap_or(0.0);
    }
    if let Some(nyq_im) = im.last_mut() {
        *nyq_im = 0.0;
    }
}

fn slice_energy(samples: &[f32]) -> f64 {
    samples.iter().fold(0.0_f64, |acc, &sample| {
        let value = f64::from(sample);
        value.mul_add(value, acc)
    })
}

fn split_bin_work(bin_work: &mut [f32], bins: usize) -> Result<[&mut [f32]; 5], SpectrumError> {
    let (q_re, rest) = bin_work
        .split_at_mut_checked(bins)
        .ok_or(SpectrumError::Shape)?;
    let (q_im, rest) = rest
        .split_at_mut_checked(bins)
        .ok_or(SpectrumError::Shape)?;
    let (mags, rest) = rest
        .split_at_mut_checked(bins)
        .ok_or(SpectrumError::Shape)?;
    let (c_re, c_im) = rest
        .split_at_mut_checked(bins)
        .ok_or(SpectrumError::Shape)?;
    if c_im.len() != bins {
        return Err(SpectrumError::Shape);
    }
    Ok([q_re, q_im, mags, c_re, c_im])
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

fn synthesize_hop(sustain: &mut SpectralSustain, apply_level: bool) -> Result<(), SpectrumError> {
    let target_rms = remove_dc_and_rms(&mut sustain.frame);
    analyze_pending_ring(sustain)?;
    sustain.fft.forward_windowed(
        &sustain.frame,
        &mut sustain.spectrum,
        Some(&sustain.analysis),
    )?;
    randomize_spectrum(sustain)?;
    sustain
        .fft
        .inverse(&mut sustain.spectrum, &mut sustain.frame)?;
    let (head, tail) = sustain
        .output
        .split_at_mut_checked(sustain.cursor)
        .ok_or(SpectrumError::Shape)?;
    let (frame_tail, frame_head) = sustain
        .frame
        .split_at_checked(tail.len())
        .ok_or(SpectrumError::Shape)?;
    let (syn_tail, syn_head) = sustain
        .synthesis
        .split_at_checked(tail.len())
        .ok_or(SpectrumError::Shape)?;
    let _ = crate::mul_add(frame_tail, syn_tail, tail);
    if !head.is_empty() {
        let _ = crate::mul_add(frame_head, syn_head, head);
    }
    if apply_level {
        apply_hop_level(sustain, target_rms)?;
    }
    Ok(())
}

fn warm_stream<F>(sustain: &mut SpectralSustain, read_window: &mut F) -> Result<(), SpectrumError>
where
    F: FnMut(usize, &mut [f32]),
{
    let overlap = sustain.hop_fraction.overlap();
    let hop = sustain.hop();
    while sustain.warm_hops < overlap {
        if sustain.until_hop != 0 {
            sustain.drain_pending(sustain.until_hop)?;
        }
        read_window(0, &mut sustain.frame);
        let next_warm = sustain.warm_hops.saturating_add(1);
        synthesize_hop(sustain, next_warm == overlap)?;
        sustain.until_hop = hop;
        sustain.warm_hops = next_warm;
    }
    Ok(())
}
