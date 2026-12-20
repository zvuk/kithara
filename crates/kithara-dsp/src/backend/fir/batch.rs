use fearless_simd::{f32x8, mask32x8, prelude::*};

pub(super) const MAX_PREPACKED_TAPS: usize = 32;
pub(super) const PREPACKED_BATCHES: usize = 3;
pub(super) const MAX_FAST_PHASES: usize = 16;
pub(super) const FAST_LANE_LEN: usize = 8;
pub(super) const MAX_FAST_CHUNKS: usize = 64;

#[derive(Clone, Copy)]
pub(super) struct PhaseBatch<S: Simd> {
    pub(super) coeffs: [f32x8<S>; MAX_PREPACKED_TAPS],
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

impl<S: Simd> PhaseBatch<S> {
    #[inline(always)]
    pub(super) fn pack<const TAPS: usize, const PHASES: usize>(
        simd: S,
        taps: &[[f32; PHASES]; TAPS],
        first_phase: usize,
    ) -> Option<Self> {
        let phase_count = PHASES.saturating_sub(first_phase).min(f32x8::<S>::LEN);
        if phase_count == 0 || TAPS == 0 || TAPS > MAX_PREPACKED_TAPS {
            return None;
        }
        let _ = taps
            .iter()
            .find(|row| !tap_is_pos_zero(*row, first_phase, phase_count))?;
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
    pub(super) fn prepack<const TAPS: usize, const PHASES: usize>(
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
                count = count.saturating_add(1);
            }
        }
        (batches, count)
    }

    #[inline(always)]
    pub(super) fn eval_streaming<const TAPS: usize, const PHASES: usize>(
        simd: S,
        taps: &[[f32; PHASES]; TAPS],
        first_phase: usize,
        window: impl Iterator<Item = f32>,
        (first_prev, ahead_on, behind_on): (f32, bool, bool),
    ) -> (f32, f32) {
        let phase_count = PHASES.saturating_sub(first_phase).min(f32x8::<S>::LEN);
        if taps
            .iter()
            .all(|row| tap_is_pos_zero(row, first_phase, phase_count))
        {
            return (0.0, 0.0);
        }
        let zero = f32x8::splat(simd, 0.0);
        let active =
            f32x8::from_fn(simd, |lane| if lane < phase_count { 1.0 } else { 0.0 }).simd_gt(zero);
        let (mut ahead, mut behind) = (zero, zero);
        let mut previous = first_prev;
        for (row, input) in taps.iter().zip(window) {
            let coeffs = f32x8::from_fn(simd, |lane| {
                if lane < phase_count {
                    row.get(first_phase.saturating_add(lane))
                        .copied()
                        .unwrap_or_default()
                } else {
                    0.0
                }
            });
            if ahead_on {
                ahead =
                    coeffs.mul_add_precise(active.select(f32x8::splat(simd, input), zero), ahead);
            }
            if behind_on {
                behind = coeffs
                    .mul_add_precise(active.select(f32x8::splat(simd, previous), zero), behind);
            }
            previous = input;
        }
        (
            max_lane_abs(&ahead, phase_count),
            max_lane_abs(&behind, phase_count),
        )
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
        window: impl Iterator<Item = f32>,
        (first_prev, ahead_on, behind_on): (f32, bool, bool),
    ) -> (f32, f32) {
        if behind_on {
            self.eval_both(simd, window, first_prev, ahead_on)
        } else {
            (self.eval_ahead(simd, window), 0.0)
        }
    }

    #[inline(always)]
    fn eval_ahead(&self, simd: S, window: impl Iterator<Item = f32>) -> f32 {
        let mut sums = f32x8::splat(simd, 0.0);
        for (&coeff, input) in self.coeffs.iter().zip(window) {
            sums = coeff.mul_add_precise(self.splat_input(simd, input), sums);
        }
        max_lane_abs(&sums, self.phase_count)
    }

    #[inline(always)]
    fn eval_both(
        &self,
        simd: S,
        window: impl Iterator<Item = f32>,
        first_prev: f32,
        ahead_on: bool,
    ) -> (f32, f32) {
        let zero = f32x8::splat(simd, 0.0);
        let (mut ahead_sums, mut behind_sums) = (zero, zero);
        let mut previous = first_prev;
        for (&coeff, input) in self.coeffs.iter().zip(window) {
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
                let c = *row.get(phase)?;
                if !c.is_finite() {
                    return None;
                }
                if c.to_bits() != 0 {
                    active = true;
                    tap_start = tap_start.min(tap);
                    tap_end = tap_end.max(tap.saturating_add(1));
                }
            }
            if active {
                *phases.get_mut(phase_count)? = phase;
                phase_count = phase_count.saturating_add(1);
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
        let peak_vecs = peak_vecs.get_mut(..chunks).unwrap_or_default();
        let acc = acc.get_mut(..chunks).unwrap_or_default();
        for &phase in self.phases.iter().take(self.phase_count) {
            acc.fill(zero);
            for (tap, row) in taps.iter().enumerate().take(split).skip(self.tap_start) {
                accumulate_tap(
                    simd,
                    row.get(phase).copied().unwrap_or_default(),
                    past_stream.get(tap..).unwrap_or_default(),
                    acc,
                );
            }
            for (tap, row) in taps.iter().enumerate().take(self.tap_end).skip(fut_first) {
                let base = tap.saturating_sub(past_len);
                accumulate_tap(
                    simd,
                    row.get(phase).copied().unwrap_or_default(),
                    raw_after_0.get(base..).unwrap_or_default(),
                    acc,
                );
            }
            for (peak_v, sum_v) in peak_vecs.iter_mut().zip(acc.iter()) {
                *peak_v = peak_v.max(sum_v.abs());
            }
        }
        let frames = chunks.saturating_mul(FAST_LANE_LEN);
        let mut shifted = [0.0_f32; MAX_FAST_CHUNKS * FAST_LANE_LEN + 1];
        if let Some(first) = shifted.first_mut() {
            *first = (*shared).max(0.0);
        }
        for (dst, peak_v) in shifted
            .get_mut(1..)
            .unwrap_or_default()
            .as_chunks_mut::<FAST_LANE_LEN>()
            .0
            .iter_mut()
            .zip(peak_vecs.iter())
        {
            dst.copy_from_slice(peak_v.as_slice());
        }
        *shared = shifted.get(frames).copied().unwrap_or_default();
        for (((peak_v, current), behind), out) in peak_vecs
            .iter()
            .zip(
                current
                    .get(1..)
                    .unwrap_or_default()
                    .as_chunks::<FAST_LANE_LEN>()
                    .0
                    .iter(),
            )
            .zip(shifted.as_chunks::<FAST_LANE_LEN>().0.iter())
            .zip(
                out_peaks
                    .get_mut(1..)
                    .unwrap_or_default()
                    .as_chunks_mut::<FAST_LANE_LEN>()
                    .0
                    .iter_mut(),
            )
        {
            let curr_v = f32x8::from_slice(simd, current).abs().max(zero);
            let behind_v = f32x8::from_slice(simd, behind);
            let out_v = curr_v.max(*peak_v).max(behind_v);
            out.copy_from_slice(out_v.as_slice());
        }
    }
}

#[inline(always)]
fn accumulate_tap<S: Simd>(simd: S, coeff_scalar: f32, stream: &[f32], acc: &mut [f32x8<S>]) {
    if coeff_scalar.to_bits() == 0 {
        return;
    }
    let coeff = f32x8::splat(simd, coeff_scalar);
    let mut inputs = stream.as_chunks::<FAST_LANE_LEN>().0.iter();
    let (pairs, remainder) = acc.as_chunks_mut::<2>();
    for [first, second] in pairs {
        let (Some(x0), Some(x1)) = (inputs.next(), inputs.next()) else {
            return;
        };
        *first = coeff.mul_add_precise(f32x8::from_slice(simd, x0), *first);
        *second = coeff.mul_add_precise(f32x8::from_slice(simd, x1), *second);
    }
    if let (Some(last), Some(input)) = (remainder.first_mut(), inputs.next()) {
        *last = coeff.mul_add_precise(f32x8::from_slice(simd, input), *last);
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
pub(super) fn fill_window<'a, const TAPS: usize>(
    past: &'a [f32],
    sample: f32,
    future: &'a [f32],
    held: f32,
) -> impl Iterator<Item = f32> + Clone + 'a {
    past.iter()
        .copied()
        .chain(std::iter::once(sample))
        .chain(future.iter().copied())
        .chain(std::iter::repeat(held))
        .take(TAPS)
}
