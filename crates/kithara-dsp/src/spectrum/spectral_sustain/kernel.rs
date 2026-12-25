use std::f64::consts::{FRAC_PI_2, TAU};

use kithara_bufpool::{HasPool, PoolError, PoolRegion, SampleBuffer};
use num_traits::ToPrimitive;

use crate::{
    backend::route::table::fft_dft::Dft,
    spectrum::{Fft, FftLen, Spectrum, SpectrumError},
};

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

struct LevelStage {
    env_power: f64,
    gain_state: f64,
}

struct PowerSpan<'hop> {
    samples: &'hop mut [f32],
    error: f64,
    weighted_power: f64,
    boost_limit: f64,
}

impl<'hop> PowerSpan<'hop> {
    const LENGTH: usize = 32;

    fn measure(samples: &'hop mut [f32], target: f64) -> Self {
        const MAX_CREST: f64 = 6.0;
        const MAX_GAIN: f64 = 4.0;

        let mut energy = 0.0;
        let mut weighted = 0.0;
        let mut peak = 0.0_f64;
        for (&sample, weight) in samples.iter().zip(power_weights(samples.len())) {
            let power = f64::from(sample).powi(2);
            energy += power;
            weighted += power * weight;
            peak = peak.max(power);
        }
        let scale = 1.0 / samples.len().to_f64().unwrap_or(1.0);
        let ceiling = target * MAX_CREST * MAX_CREST;
        let max_power_gain = (ceiling / peak.max(target)).min(MAX_GAIN * MAX_GAIN);
        Self {
            samples,
            error: target - energy * scale,
            weighted_power: weighted * scale,
            boost_limit: max_power_gain - 1.0,
        }
    }

    fn correct(self, neighbors: f64) {
        const NEIGHBOR_WEIGHT: f64 = 0.125;

        if self.weighted_power == 0.0 {
            return;
        }
        let error = self.error + NEIGHBOR_WEIGHT * (neighbors - 2.0 * self.error);
        // Scaling power by 1 + k*w changes its mean by k times the weighted power.
        let k = (error / self.weighted_power).clamp(-1.0, self.boost_limit);
        let weights = power_weights(self.samples.len());
        for (sample, weight) in self.samples.iter_mut().zip(weights) {
            let gain = (1.0 + k * weight).sqrt();
            *sample = (f64::from(*sample) * gain).to_f32().unwrap_or(0.0);
        }
    }
}

/// Random-phase STFT overlap-add sustain for one mono stream.
///
/// Analysis replaces nonfinite and subnormal samples with zero, limits input
/// to `[-2, 2]`, and removes DC. Each hop preserves the non-DC magnitudes
/// of the Hamming-windowed frame and draws interior phases in `[0, TAU)`.
/// Overlap-add selects one polarity per frame to limit cancellation and
/// targets the input AC RMS. The caller region supplies all buffers.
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
    level: Option<LevelStage>,
    hop_index: u64,
    seed: u64,
    cursor: usize,
    until_hop: usize,
    warm_hops: usize,
}

impl SpectralSustain {
    const LEVEL_GAIN_LIMIT: f64 = 16.0;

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
            level: None,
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
        self.level = None;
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
        sustain.level = None;
        return Ok(());
    }
    let hop = sustain.hop();
    let first = sustain.output.len().saturating_sub(sustain.cursor).min(hop);
    let second = hop.saturating_sub(first);
    copy_hop_to_frame(sustain, first, second)?;
    smooth_hop_gain(sustain, hop, target_rms)?;
    copy_hop_from_frame(sustain, first, second)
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
    const HAMMING_A0: f64 = 0.54;
    const HAMMING_A1: f64 = 1.0 - HAMMING_A0;
    const HAMMING_MEAN_SQ: f64 = HAMMING_A0 * HAMMING_A0 + 0.5 * HAMMING_A1 * HAMMING_A1;

    let len_f64 = analysis.len().to_f64().unwrap_or(0.0);
    let dft_scale = f64::from(Dft::WINDOW_SCALE);
    let overlap = hop_fraction.overlap().to_f64().unwrap_or(1.0);
    // Two one-hop sine fades contribute one unit of power. Other overlaps are flat.
    let sum_syn2 = overlap - 1.0;
    let fade_step = FRAC_PI_2 * overlap / len_f64;
    let base_gain = 1.0 / (HAMMING_MEAN_SQ * sum_syn2).sqrt();
    for (n, (a_slot, s_slot)) in analysis.iter_mut().zip(synthesis.iter_mut()).enumerate() {
        let n_f64 = n.to_f64().unwrap_or(0.0);
        let cosine = (TAU * n_f64 / len_f64).cos();
        // The Hamming floor retains edge transients under bounded gain.
        let hamming = HAMMING_A0 - HAMMING_A1 * cosine;
        *a_slot = (hamming * dft_scale).to_f32().unwrap_or(0.0);
        let edge = n_f64.min(len_f64 - n_f64);
        let syn_n = (edge * fade_step).min(FRAC_PI_2).sin();
        *s_slot = (syn_n * base_gain).to_f32().unwrap_or(0.0);
    }
}

fn invert_frame(pending: &[f32], frame: &[f32], window: &[f32], target_rms: f64) -> bool {
    // Keep the drawn polarity unless a span falls below the first stage's gain range.
    let mut normal = (target_rms / SpectralSustain::LEVEL_GAIN_LIMIT).powi(2);
    let mut inverted = normal;
    for ((prior, samples), gains) in pending
        .chunks(PowerSpan::LENGTH)
        .zip(frame.chunks(PowerSpan::LENGTH))
        .zip(window.chunks(PowerSpan::LENGTH))
    {
        let mut sum = 0.0;
        let mut difference = 0.0;
        for ((&old, &sample), &gain) in prior.iter().zip(samples).zip(gains) {
            let incoming = f64::from(sample) * f64::from(gain);
            sum += (f64::from(old) + incoming).powi(2);
            difference += (f64::from(old) - incoming).powi(2);
        }
        let scale = 1.0 / prior.len().to_f64().unwrap_or(1.0);
        normal = normal.min(sum * scale);
        inverted = inverted.min(difference * scale);
    }
    inverted > normal
}

fn overlap_add(sustain: &mut SpectralSustain, target_rms: f64) -> Result<(), SpectrumError> {
    let hop = sustain.hop();
    let split = sustain.cursor;
    let (head, tail) = sustain
        .output
        .split_at_mut_checked(split)
        .ok_or(SpectrumError::Shape)?;
    // Both hop lengths divide the ring. Synthesis starts at a hop boundary.
    let pending = tail.get(..hop).ok_or(SpectrumError::Shape)?;
    if invert_frame(pending, &sustain.frame, &sustain.synthesis, target_rms) {
        let _ = crate::scale_in_place(&mut sustain.frame, -1.0);
    }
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

fn power_weights(len: usize) -> impl Iterator<Item = f64> {
    const RAMP: f64 = 4.0;

    (0..len)
        .zip((0..len).rev())
        .map(|(left, right)| (left.min(right).to_f64().unwrap_or(0.0) / RAMP).min(1.0))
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
    const INPUT_LIMIT: f32 = 2.0;

    crate::sanitize(frame);
    let len_f64 = frame.len().to_f64().unwrap_or(1.0);
    let mut sum = 0.0_f64;
    for sample in &mut *frame {
        *sample = sample.clamp(-INPUT_LIMIT, INPUT_LIMIT);
        sum += f64::from(*sample);
    }
    let mean = (sum / len_f64).to_f32().unwrap_or(0.0);
    for sample in &mut *frame {
        *sample -= mean;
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
    let target_p = target_rms * target_rms;
    let frame_hop = sustain.frame.get_mut(..hop).ok_or(SpectrumError::Shape)?;
    let bwd = sustain
        .envelope
        .get_mut(..hop)
        .ok_or(SpectrumError::Shape)?;
    smooth_level_pass(frame_hop, bwd, &mut sustain.level, target_p);
    let mut spans = frame_hop
        .chunks_mut(PowerSpan::LENGTH)
        .map(|samples| PowerSpan::measure(samples, target_p))
        .peekable();
    let mut left = 0.0;
    while let Some(span) = spans.next() {
        let right = spans.peek().map_or(0.0, |next| next.error);
        let error = span.error;
        span.correct(left + right);
        left = error;
    }
    Ok(())
}

fn smooth_level_pass(
    frame_hop: &mut [f32],
    bwd: &mut [f32],
    stage: &mut Option<LevelStage>,
    target_p: f64,
) {
    const ENV_SAMPLES: u16 = 16;
    const GAIN_RATE: f64 = 4.0;
    const HALF_WEIGHT: f64 = 0.5;
    const REG_FLOOR: f64 = 1.0e-24;
    const REG_SCALE: f64 = 1.0e-8;
    const TAIL_TIME_CONSTANTS: usize = 2;

    let env_tau = f64::from(ENV_SAMPLES);
    let alpha = 1.0 - (-1.0 / env_tau).exp();
    let g_alpha = 1.0 - (-GAIN_RATE / env_tau).exp();
    let reg_p = (target_p * REG_SCALE).max(REG_FLOOR);
    let tail_len = frame_hop
        .len()
        .min(usize::from(ENV_SAMPLES).saturating_mul(TAIL_TIME_CONSTANTS));
    let tail_start = frame_hop.len().saturating_sub(tail_len);
    let Some(tail) = frame_hop.get(tail_start..) else {
        return;
    };
    let mut p_b = slice_energy(tail) / tail_len.to_f64().unwrap_or(1.0);
    for (sample, slot) in frame_hop.iter().rev().zip(bwd.iter_mut().rev()) {
        let s = f64::from(*sample);
        p_b += alpha * (s * s - p_b);
        *slot = p_b.to_f32().unwrap_or(0.0);
    }
    let stage = stage.get_or_insert_with(|| LevelStage {
        env_power: f64::from(bwd.first().copied().unwrap_or(0.0)),
        gain_state: SpectralSustain::LEVEL_GAIN_LIMIT,
    });
    let mut p_f = stage.env_power;
    let mut g = stage.gain_state;
    for (sample, b_val) in frame_hop.iter_mut().zip(&*bwd) {
        let s = f64::from(*sample);
        p_f += alpha * (s * s - p_f);
        let raw_g = (target_p / (HALF_WEIGHT * (p_f + f64::from(*b_val)) + reg_p))
            .sqrt()
            .min(SpectralSustain::LEVEL_GAIN_LIMIT);
        // Reduce gain immediately when source energy rises. Smooth only the release.
        g = (g + g_alpha * (raw_g - g)).min(raw_g);
        *sample = (s * g).to_f32().unwrap_or(0.0);
    }
    stage.env_power = p_f;
    stage.gain_state = g;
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
    overlap_add(sustain, target_rms)?;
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
