use fearless_simd::{f32x8, mask32x8, prelude::*};

pub(super) const PREPACKED_BATCHES: usize = 3;
pub(super) const MAX_FAST_PHASES: usize = 16;
pub(super) const FAST_LANE_LEN: usize = 8;
pub(super) const MAX_FAST_CHUNKS: usize = 64;

#[derive(Clone, Copy)]
pub(super) struct PhaseBatch<S: Simd, const TAPS: usize> {
    pub(super) coeffs: [f32x8<S>; TAPS],
    pub(super) active: mask32x8<S>,
    pub(super) phase_count: usize,
}

#[derive(Clone, Copy)]
pub(super) struct FastPlan {
    phases: [usize; MAX_FAST_PHASES],
    phase_count: usize,
    tap_end: usize,
    tap_start: usize,
}

impl<S: Simd, const TAPS: usize> PhaseBatch<S, TAPS> {
    #[inline(always)]
    pub(super) fn pack<const PHASES: usize>(
        simd: S,
        taps: &[[f32; PHASES]; TAPS],
        first_phase: usize,
    ) -> Option<Self> {
        let phase_count = PHASES.saturating_sub(first_phase).min(f32x8::<S>::LEN);
        if phase_count == 0 || TAPS == 0 {
            return None;
        }
        let _ = (0..TAPS).find(|&t| !tap_is_pos_zero(&taps[t], first_phase, phase_count))?;
        let zero = f32x8::splat(simd, 0.0);
        let active =
            f32x8::from_fn(simd, |lane| if lane < phase_count { 1.0 } else { 0.0 }).simd_gt(zero);
        let coeffs = std::array::from_fn(|tap| {
            let row = taps.get(tap).map_or(&[][..], <[f32; PHASES]>::as_slice);
            f32x8::from_fn(simd, |lane| {
                if lane < phase_count {
                    row.get(first_phase.saturating_add(lane))
                        .copied()
                        .unwrap_or(0.0)
                } else {
                    0.0
                }
            })
        });
        Some(Self {
            coeffs,
            active,
            phase_count,
        })
    }

    #[inline(always)]
    pub(super) fn prepack<const PHASES: usize>(
        simd: S,
        taps: &[[f32; PHASES]; TAPS],
    ) -> ([Option<Self>; PREPACKED_BATCHES], usize) {
        let lanes = f32x8::<S>::LEN;
        let limit = PHASES.min(PREPACKED_BATCHES.saturating_mul(lanes));
        let mut batches = [None; PREPACKED_BATCHES];
        let mut count = 0;
        for first_phase in (0..limit).step_by(lanes) {
            if let Some(batch) = Self::pack(simd, taps, first_phase)
                && let Some(slot) = batches.get_mut(count)
            {
                *slot = Some(batch);
                count += 1;
            }
        }
        (batches, count)
    }

    #[inline(always)]
    fn splat_input(&self, simd: S, value: f32) -> f32x8<S> {
        let splat = f32x8::splat(simd, value);
        if self.phase_count == f32x8::<S>::LEN {
            splat
        } else {
            self.active.select(splat, f32x8::splat(simd, 0.0))
        }
    }

    #[inline(always)]
    pub(super) fn eval(
        &self,
        simd: S,
        window: &[f32; TAPS],
        (first_prev, ahead_on, behind_on): (f32, bool, bool),
    ) -> (f32, f32) {
        if behind_on {
            self.eval_both(simd, window, first_prev, ahead_on)
        } else {
            (self.eval_ahead(simd, window), 0.0)
        }
    }

    #[inline(always)]
    fn eval_ahead(&self, simd: S, window: &[f32; TAPS]) -> f32 {
        let mut sums = f32x8::splat(simd, 0.0);
        for (&coeff, &input) in self.coeffs.iter().zip(window) {
            sums = coeff.mul_add_precise(self.splat_input(simd, input), sums);
        }
        max_lane_abs(&sums, self.phase_count)
    }

    #[inline(always)]
    fn eval_both(
        &self,
        simd: S,
        window: &[f32; TAPS],
        first_prev: f32,
        ahead_on: bool,
    ) -> (f32, f32) {
        let zero = f32x8::splat(simd, 0.0);
        let (mut ahead_sums, mut behind_sums) = (zero, zero);
        let mut previous = first_prev;
        for (&coeff, &input) in self.coeffs.iter().zip(window) {
            if ahead_on {
                ahead_sums = coeff.mul_add_precise(self.splat_input(simd, input), ahead_sums);
            }
            behind_sums = coeff.mul_add_precise(self.splat_input(simd, previous), behind_sums);
            previous = input;
        }
        let ahead = if ahead_on {
            max_lane_abs(&ahead_sums, self.phase_count)
        } else {
            0.0
        };
        (ahead, max_lane_abs(&behind_sums, self.phase_count))
    }
}

impl FastPlan {
    #[inline(always)]
    pub(super) fn build<const TAPS: usize, const PHASES: usize>(
        taps: &[[f32; PHASES]; TAPS],
    ) -> Option<Self> {
        if TAPS == 0 || PHASES == 0 || PHASES > MAX_FAST_PHASES {
            return None;
        }
        let mut phases = [0; MAX_FAST_PHASES];
        let mut phase_count = 0;
        let mut tap_start = TAPS;
        let mut tap_end = 0;
        for phase in 0..PHASES {
            let mut active = false;
            for (tap, row) in taps.iter().enumerate() {
                let c = row[phase];
                if !c.is_finite() {
                    return None;
                }
                if c.to_bits() != 0 {
                    active = true;
                    tap_start = tap_start.min(tap);
                    tap_end = tap_end.max(tap + 1);
                }
            }
            if active {
                phases[phase_count] = phase;
                phase_count += 1;
            }
        }
        Some(Self {
            phases,
            phase_count,
            tap_end,
            tap_start,
        })
    }

    #[inline(always)]
    pub(super) fn eval_chunks<S: Simd, const PHASES: usize>(
        &self,
        simd: S,
        taps: &[[f32; PHASES]],
        (past_stream, raw_after_0, current): (&[f32], &[f32], &[f32]),
        (chunks, past_len, shared, out_peaks): (usize, usize, &mut f32, &mut [f32]),
    ) {
        let zero = f32x8::splat(simd, 0.0);
        let mut peak_vecs = [zero; MAX_FAST_CHUNKS];
        let mut acc = [zero; MAX_FAST_CHUNKS];
        let split = self.tap_end.min(past_len.saturating_add(1));
        let fut_first = self.tap_start.max(past_len.saturating_add(1));
        for &phase in &self.phases[..self.phase_count] {
            acc[..chunks].fill(zero);
            for (tap, row) in taps.iter().enumerate().take(split).skip(self.tap_start) {
                accumulate_tap(simd, row[phase], &past_stream[tap..], &mut acc[..chunks]);
            }
            for (tap, row) in taps.iter().enumerate().take(self.tap_end).skip(fut_first) {
                let base = tap - past_len;
                accumulate_tap(simd, row[phase], &raw_after_0[base..], &mut acc[..chunks]);
            }
            for (peak_v, sum_v) in peak_vecs[..chunks].iter_mut().zip(&acc[..chunks]) {
                *peak_v = peak_v.max(sum_v.abs());
            }
        }
        let frames = chunks * FAST_LANE_LEN;
        let mut shifted = [0.0_f32; MAX_FAST_CHUNKS * FAST_LANE_LEN + 1];
        shifted[0] = (*shared).max(0.0);
        for (c, peak_v) in peak_vecs[..chunks].iter().enumerate() {
            let dst = 1 + c * FAST_LANE_LEN;
            shifted[dst..dst + FAST_LANE_LEN].copy_from_slice(peak_v.as_slice());
        }
        *shared = shifted[frames];
        for (c, peak_v) in peak_vecs[..chunks].iter().enumerate() {
            let off = c * FAST_LANE_LEN;
            let curr_v = f32x8::from_slice(simd, &current[1 + off..1 + off + FAST_LANE_LEN])
                .abs()
                .max(zero);
            let behind_v = f32x8::from_slice(simd, &shifted[off..off + FAST_LANE_LEN]);
            let out_v = curr_v.max(*peak_v).max(behind_v);
            out_peaks[1 + off..1 + off + FAST_LANE_LEN].copy_from_slice(out_v.as_slice());
        }
    }
}

#[inline(always)]
fn accumulate_tap<S: Simd>(simd: S, coeff_scalar: f32, stream: &[f32], acc: &mut [f32x8<S>]) {
    if coeff_scalar.to_bits() == 0 {
        return;
    }
    let coeff = f32x8::splat(simd, coeff_scalar);
    let mut c = 0;
    while c + 2 <= acc.len() {
        let o0 = c * FAST_LANE_LEN;
        let o1 = o0 + FAST_LANE_LEN;
        let x0 = f32x8::from_slice(simd, &stream[o0..o0 + FAST_LANE_LEN]);
        let x1 = f32x8::from_slice(simd, &stream[o1..o1 + FAST_LANE_LEN]);
        acc[c] = coeff.mul_add_precise(x0, acc[c]);
        acc[c + 1] = coeff.mul_add_precise(x1, acc[c + 1]);
        c += 2;
    }
    if c < acc.len() {
        let o0 = c * FAST_LANE_LEN;
        let x0 = f32x8::from_slice(simd, &stream[o0..o0 + FAST_LANE_LEN]);
        acc[c] = coeff.mul_add_precise(x0, acc[c]);
    }
}

#[inline(always)]
fn max_lane_abs<S: Simd>(sums: &f32x8<S>, phase_count: usize) -> f32 {
    let mut peak = 0.0_f32;
    for &sum in sums.as_slice().iter().take(phase_count) {
        peak = peak.max(sum.abs());
    }
    peak
}

#[inline(always)]
fn tap_is_pos_zero(row: &[f32], first_phase: usize, phase_count: usize) -> bool {
    row.get(first_phase..first_phase.saturating_add(phase_count))
        .unwrap_or_default()
        .iter()
        .all(|&c| c.to_bits() == 0)
}

#[inline(always)]
pub(super) fn fill_window<const TAPS: usize>(
    past: &[f32],
    sample: f32,
    future: &[f32],
    held: f32,
) -> [f32; TAPS] {
    let mut window = [held; TAPS];
    let past_copy = past.len().min(TAPS);
    if let (Some(dst), Some(src)) = (window.get_mut(..past_copy), past.get(..past_copy)) {
        dst.copy_from_slice(src);
    }
    if let Some(slot) = window.get_mut(past.len()) {
        *slot = sample;
    }
    let fut_start = past.len().saturating_add(1);
    if fut_start < TAPS {
        let avail = TAPS.saturating_sub(fut_start).min(future.len());
        if let (Some(dst), Some(src)) = (
            window.get_mut(fut_start..fut_start.saturating_add(avail)),
            future.get(..avail),
        ) {
            dst.copy_from_slice(src);
        }
    }
    window
}
