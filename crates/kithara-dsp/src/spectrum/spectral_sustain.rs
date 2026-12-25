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
/// Each hop preserves bin magnitudes, replaces each interior phase with a
/// uniform draw in `[0, TAU)`, and overlap-adds the inverse frame. Stream
/// buffers come from the caller region at construction.
#[non_exhaustive]
pub struct SpectralSustain {
    fft: Fft,
    hop_fraction: HopFraction,
    analysis: SampleBuffer,
    envelope: SampleBuffer,
    frame: SampleBuffer,
    output: SampleBuffer,
    synthesis: SampleBuffer,
    spectrum: Spectrum,
    env_seeded: bool,
    gain_seeded: bool,
    env_power: f64,
    gain_state: f64,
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
        let mut analysis = pools.get_with_len::<f32>(len)?;
        let envelope = pools.get_with_len::<f32>(len)?;
        let frame = pools.get_with_len::<f32>(len)?;
        let output = pools.get_with_len::<f32>(len)?;
        let mut synthesis = pools.get_with_len::<f32>(len)?;
        let spectrum = fft.spectrum(pools)?;
        fill_windows(&mut analysis, &mut synthesis, hop_fraction);
        Ok(Self {
            fft,
            hop_fraction,
            analysis,
            envelope,
            frame,
            output,
            synthesis,
            spectrum,
            seed,
            env_seeded: false,
            gain_seeded: false,
            env_power: 0.0,
            gain_state: 1.0,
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
        let count = count.min(self.size().get());
        let first = self.size().get().saturating_sub(self.cursor).min(count);
        let second = count.saturating_sub(first);
        let span = self.cursor..self.cursor.saturating_add(first);
        self.output
            .get_mut(span)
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
        while self.warm_hops < self.hop_fraction.overlap() {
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
        self.envelope.fill(0.0);
        self.spectrum.re_mut().fill(0.0);
        self.spectrum.im_mut().fill(0.0);
        self.cursor = 0;
        self.hop_index = 0;
        self.until_hop = 0;
        self.warm_hops = 0;
        self.env_power = 0.0;
        self.gain_state = 1.0;
        self.env_seeded = false;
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

fn apply_hop_level(sustain: &mut SpectralSustain, target_rms: f64) -> Result<(), SpectrumError> {
    const SILENT_RMS: f64 = 1.0e-12;

    if target_rms <= SILENT_RMS {
        sustain.env_seeded = false;
        sustain.gain_seeded = false;
        sustain.env_power = 0.0;
        sustain.gain_state = 1.0;
        return Ok(());
    }
    let hop = sustain.hop();
    let first = sustain.output.len().saturating_sub(sustain.cursor).min(hop);
    let second = hop.saturating_sub(first);
    copy_hop_to_frame(sustain, first, second)?;
    smooth_hop_gain(sustain, hop, target_rms)?;
    apply_quarter_bumps(sustain, hop, target_rms)?;
    copy_hop_from_frame(sustain, first, second)
}

fn apply_quarter_bumps(
    sustain: &mut SpectralSustain,
    hop: usize,
    target_rms: f64,
) -> Result<(), SpectrumError> {
    const BUMP_FLOOR: f64 = 1.0e-8;
    const DELTA_MAX: f64 = 15.0;
    const DELTA_MIN: f64 = -0.95;
    const QUARTER_DIV: usize = 4;

    let quarter = hop.checked_div(QUARTER_DIV).unwrap_or(0);
    if quarter == 0 {
        return Ok(());
    }
    let target_p = target_rms * target_rms;
    let q_f64 = quarter.to_f64().unwrap_or(1.0);
    let frame_hop = sustain.frame.get_mut(..hop).ok_or(SpectrumError::Shape)?;
    for chunk in frame_hop.chunks_exact_mut(quarter) {
        let (mut sum_sb2, mut sum_s_sb, mut sum_s2) = (0.0_f64, 0.0_f64, 0.0_f64);
        for (idx, val) in chunk.iter().enumerate() {
            let bump = (PI * idx.to_f64().unwrap_or(0.0) / q_f64).sin().powi(2);
            let s = f64::from(*val);
            let sb = s * bump;
            sum_sb2 += sb * sb;
            sum_s_sb += s * sb;
            sum_s2 += s * s;
        }
        let a = sum_sb2 / q_f64;
        let b = sum_s_sb / q_f64;
        let c = (sum_s2 / q_f64) - target_p;
        if a <= target_p * BUMP_FLOOR {
            continue;
        }
        let disc = b.mul_add(b, -(a * c));
        if disc < 0.0 {
            continue;
        }
        let delta = ((-b + disc.sqrt()) / a).clamp(DELTA_MIN, DELTA_MAX);
        for (idx, sample) in chunk.iter_mut().enumerate() {
            let bump = (PI * idx.to_f64().unwrap_or(0.0) / q_f64).sin().powi(2);
            *sample = (f64::from(*sample) * delta.mul_add(bump, 1.0))
                .to_f32()
                .unwrap_or(0.0);
        }
    }
    Ok(())
}

fn copy_hop_from_frame(
    sustain: &mut SpectralSustain,
    first: usize,
    second: usize,
) -> Result<(), SpectrumError> {
    let hop = first.saturating_add(second);
    let dst = sustain.cursor..sustain.cursor.saturating_add(first);
    let src = sustain.frame.get(..first).ok_or(SpectrumError::Shape)?;
    sustain
        .output
        .get_mut(dst)
        .ok_or(SpectrumError::Shape)?
        .copy_from_slice(src);
    if second != 0 {
        let src = sustain.frame.get(first..hop).ok_or(SpectrumError::Shape)?;
        sustain
            .output
            .get_mut(..second)
            .ok_or(SpectrumError::Shape)?
            .copy_from_slice(src);
    }
    Ok(())
}

fn copy_hop_to_frame(
    sustain: &mut SpectralSustain,
    first: usize,
    second: usize,
) -> Result<(), SpectrumError> {
    let span = sustain.cursor..sustain.cursor.saturating_add(first);
    let src = sustain.output.get(span).ok_or(SpectrumError::Shape)?;
    sustain
        .frame
        .get_mut(..first)
        .ok_or(SpectrumError::Shape)?
        .copy_from_slice(src);
    if second != 0 {
        let src = sustain.output.get(..second).ok_or(SpectrumError::Shape)?;
        let dst = first..first.saturating_add(second);
        sustain
            .frame
            .get_mut(dst)
            .ok_or(SpectrumError::Shape)?
            .copy_from_slice(src);
    }
    Ok(())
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
        let remain = output.len().saturating_sub(written);
        let room = len.saturating_sub(sustain.cursor);
        let step = remain.min(sustain.until_hop).min(room);
        if step == 0 {
            return Err(SpectrumError::Shape);
        }
        let dst_span = written..written.saturating_add(step);
        let src_span = sustain.cursor..sustain.cursor.saturating_add(step);
        let dst = output.get_mut(dst_span).ok_or(SpectrumError::Shape)?;
        let src = sustain
            .output
            .get_mut(src_span)
            .ok_or(SpectrumError::Shape)?;
        dst.copy_from_slice(src);
        src.fill(0.0);
        sustain.advance_cursor(step);
        sustain.until_hop = sustain.until_hop.wrapping_sub(step);
        written = written.saturating_add(step);
    }
    Ok(())
}

fn fill_windows(analysis: &mut [f32], synthesis: &mut [f32], hop_fraction: HopFraction) {
    const HALF_SUM_SYN2: f64 = 1.0;
    const HANN_HALF: f64 = 0.5;
    const HANN_MEAN_SQ: f64 = 0.375;
    const QUARTER_SUM_SYN2: f64 = 1.5;

    let len_f64 = analysis.len().to_f64().unwrap_or(0.0);
    let dft_scale = f64::from(Dft::WINDOW_SCALE);
    let sum_syn2 = match hop_fraction {
        HopFraction::Half => HALF_SUM_SYN2,
        HopFraction::Quarter => QUARTER_SUM_SYN2,
    };
    let base_gain = 1.0 / (HANN_MEAN_SQ * sum_syn2).sqrt();
    for (n, (a_slot, s_slot)) in analysis.iter_mut().zip(synthesis.iter_mut()).enumerate() {
        let n_f64 = n.to_f64().unwrap_or(0.0);
        let hann_n = HANN_HALF - HANN_HALF * (TAU * n_f64 / len_f64).cos();
        *a_slot = (hann_n * dft_scale).to_f32().unwrap_or(0.0);
        let syn_n = match hop_fraction {
            HopFraction::Half => (PI * n_f64 / len_f64).sin(),
            HopFraction::Quarter => hann_n,
        };
        *s_slot = (syn_n * base_gain).to_f32().unwrap_or(0.0);
    }
}

fn overlap_add(sustain: &mut SpectralSustain) -> Result<(), SpectrumError> {
    let split = sustain.cursor;
    let (head, tail) = sustain
        .output
        .split_at_mut_checked(split)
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
    Ok(())
}

fn randomize_spectrum(sustain: &mut SpectralSustain) -> Result<(), SpectrumError> {
    let mut seed_state = sustain.seed;
    let mut state = sustain.hop_index ^ splitmix64(&mut seed_state);
    let _ = splitmix64(&mut state);
    sustain.hop_index = sustain.hop_index.wrapping_add(1);
    let bins = sustain.size().bins();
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
    let last_bin = bins.saturating_sub(1);
    replace_interior_phase(re, im, last_bin, &mut state);
    if last_bin == 0 {
        return Ok(());
    }
    let nyq_re = re.get_mut(last_bin).ok_or(SpectrumError::Shape)?;
    let nyq_im = im.get_mut(last_bin).ok_or(SpectrumError::Shape)?;
    let nyq_mag = f64::from(*nyq_re).abs();
    let signed = if (splitmix64(&mut state) & 1) == 0 {
        nyq_mag
    } else {
        -nyq_mag
    };
    *nyq_re = signed.to_f32().unwrap_or(0.0);
    *nyq_im = 0.0;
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

fn replace_interior_phase(re: &mut [f32], im: &mut [f32], last_bin: usize, state: &mut u64) {
    const UNIT_DENOM: f64 = 9_007_199_254_740_992.0;
    const UNIT_SHIFT: u32 = 11;

    let re_inner = re.get_mut(1..last_bin);
    let im_inner = im.get_mut(1..last_bin);
    let (Some(re_inner), Some(im_inner)) = (re_inner, im_inner) else {
        return;
    };
    for (re_k, im_k) in re_inner.iter_mut().zip(im_inner) {
        let mag = f64::from(*re_k).hypot(f64::from(*im_k));
        let unit = (splitmix64(state) >> UNIT_SHIFT).to_f64().unwrap_or(0.0) / UNIT_DENOM;
        let (sin, cos) = (unit * TAU).sin_cos();
        *re_k = (mag * cos).to_f32().unwrap_or(0.0);
        *im_k = (mag * sin).to_f32().unwrap_or(0.0);
    }
}

fn slice_energy(samples: &[f32]) -> f64 {
    samples.iter().fold(0.0_f64, |acc, &sample| {
        f64::from(sample).mul_add(f64::from(sample), acc)
    })
}

fn smooth_hop_gain(
    sustain: &mut SpectralSustain,
    hop: usize,
    target_rms: f64,
) -> Result<(), SpectrumError> {
    const ENV_TAU: f64 = 128.0;
    const GAIN_MAX: f64 = 64.0;
    const GAIN_MIN: f64 = 0.125;
    const GAIN_TAU: f64 = 48.0;
    const HALF_WEIGHT: f64 = 0.5;
    const REG_FLOOR: f64 = 1.0e-24;
    const REG_SCALE: f64 = 1.0e-7;
    const TAIL_MAX: usize = 256;

    let target_p = target_rms * target_rms;
    let alpha = 1.0 - (-1.0_f64 / ENV_TAU).exp();
    let g_alpha = 1.0 - (-1.0_f64 / GAIN_TAU).exp();
    let reg_p = (target_p * REG_SCALE).max(REG_FLOOR);
    let tail_len = hop.min(TAIL_MAX);
    let tail_start = hop.saturating_sub(tail_len);
    let mut p_b = {
        let tail = sustain
            .frame
            .get(tail_start..hop)
            .ok_or(SpectrumError::Shape)?;
        slice_energy(tail) / tail_len.to_f64().unwrap_or(1.0)
    };
    {
        let frame_hop = sustain.frame.get(..hop).ok_or(SpectrumError::Shape)?;
        let bwd = sustain
            .envelope
            .get_mut(..hop)
            .ok_or(SpectrumError::Shape)?;
        for (sample, slot) in frame_hop.iter().rev().zip(bwd.iter_mut().rev()) {
            p_b += alpha * (f64::from(*sample) * f64::from(*sample) - p_b);
            *slot = p_b.to_f32().unwrap_or(0.0);
        }
        if !sustain.env_seeded {
            sustain.env_power = f64::from(bwd.first().copied().unwrap_or(0.0));
            sustain.env_seeded = true;
        }
    }
    let mut p_f = sustain.env_power;
    let mut g = sustain.gain_state;
    {
        let frame_hop = sustain.frame.get_mut(..hop).ok_or(SpectrumError::Shape)?;
        let bwd = sustain.envelope.get(..hop).ok_or(SpectrumError::Shape)?;
        for (sample, b_val) in frame_hop.iter_mut().zip(bwd) {
            let s = f64::from(*sample);
            p_f += alpha * (s * s - p_f);
            let raw_g = (target_p / (HALF_WEIGHT * (p_f + f64::from(*b_val)) + reg_p))
                .sqrt()
                .clamp(GAIN_MIN, GAIN_MAX);
            if sustain.gain_seeded {
                g += g_alpha * (raw_g - g);
            } else {
                g = raw_g;
                sustain.gain_seeded = true;
            }
            *sample = (s * g).to_f32().unwrap_or(0.0);
        }
    }
    sustain.env_power = p_f;
    sustain.gain_state = g;
    Ok(())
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
    sustain.fft.forward_windowed(
        &sustain.frame,
        &mut sustain.spectrum,
        Some(&sustain.analysis),
    )?;
    randomize_spectrum(sustain)?;
    sustain
        .fft
        .inverse(&mut sustain.spectrum, &mut sustain.frame)?;
    overlap_add(sustain)?;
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
    while sustain.warm_hops < overlap {
        if sustain.until_hop != 0 {
            sustain.drain_pending(sustain.until_hop)?;
        }
        read_window(0, &mut sustain.frame);
        let next_warm = sustain.warm_hops.saturating_add(1);
        synthesize_hop(sustain, next_warm == overlap)?;
        sustain.until_hop = sustain.hop();
        sustain.warm_hops = next_warm;
    }
    Ok(())
}
