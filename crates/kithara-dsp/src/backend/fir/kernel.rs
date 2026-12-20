use fearless_simd::{f32x8, prelude::*};

use super::{
    Fir,
    batch::{
        FAST_LANE_LEN, FastPlan, MAX_FAST_CHUNKS, MAX_PREPACKED_TAPS, PREPACKED_BATCHES,
        PhaseBatch, fill_window,
    },
};
use crate::{
    backend::{
        all_finite,
        simd::{blocks, update, vector},
    },
    envelope::PeakHold,
};

const FAST_MAX_LEN: usize = MAX_FAST_CHUNKS * FAST_LANE_LEN;
const FAST_MAX_PAST: usize = 32;
const PAST_STREAM_CAP: usize = FAST_MAX_LEN + FAST_MAX_PAST;

#[inline(always)]
fn sync_history_after_fast<const HISTORY: usize>(
    history: &mut [f32; HISTORY],
    current: &[f32],
    frame: usize,
) {
    if frame <= 1 || HISTORY == 0 {
        return;
    }
    let pushed = frame.saturating_sub(1);
    if pushed >= HISTORY {
        if let Some(samples) = current.get(frame.saturating_sub(HISTORY)..frame) {
            history.copy_from_slice(samples);
        }
    } else {
        let keep = HISTORY.saturating_sub(pushed);
        history.copy_within(pushed.., 0);
        if let (Some(dst), Some(src)) = (history.get_mut(keep..), current.get(1..frame)) {
            dst.copy_from_slice(src);
        }
    }
}

impl<const TAPS: usize, const PHASES: usize, const CHANNELS: usize, const HISTORY: usize>
    Fir<TAPS, PHASES, CHANNELS, HISTORY>
{
    /// A `NaN` fails `simd_lt`, so every non-finite sample bounds at infinity.
    #[inline(always)]
    pub(in crate::backend) fn begin_block_kernel<S: Simd>(
        simd: S,
        detector: &mut Self,
        channels: &[&mut [f32]],
        threshold: f32,
    ) -> bool {
        detector.shared_valid.fill(false);
        if channels.is_empty() || channels.iter().any(|channel| channel.is_empty()) {
            detector.reconstruct = false;
            return false;
        }
        let infinity = S::f32s::splat(simd, f32::INFINITY);
        let mut bound = S::f32s::splat(simd, 0.0);
        for samples in channels.iter().map(|channel| &**channel).chain(
            detector
                .history
                .iter()
                .take(channels.len())
                .map(<[f32; HISTORY]>::as_slice),
        ) {
            blocks::<S>(samples.len(), |start, end| {
                let magnitude = vector(simd, samples.get(start..end).unwrap_or_default()).abs();
                bound = bound.max(magnitude.simd_lt(infinity).select(magnitude, infinity));
            });
        }
        let maximum = bound.reduce_max();
        detector.reconstruct = maximum > threshold
            || (0..PHASES).any(|phase| {
                detector.taps.iter().fold(0.0_f32, |sum, tap| {
                    tap.get(phase)
                        .copied()
                        .unwrap_or_default()
                        .abs()
                        .mul_add(maximum, sum)
                }) > threshold
            });
        detector.reconstruct
    }

    /// Sample magnitudes of a block whose reconstruction stays under the threshold.
    #[inline(always)]
    pub(in crate::backend) fn magnitude_kernel<S: Simd>(
        simd: S,
        detector: &mut Self,
        channel: usize,
        raw: &[f32],
        current: &[f32],
        peaks: &mut [f32],
    ) -> usize {
        let (Some(history), Some(valid)) = (
            detector.history.get_mut(channel),
            detector.shared_valid.get_mut(channel),
        ) else {
            return 0;
        };
        let len = raw.len().min(current.len()).min(peaks.len());
        let zero = S::f32s::splat(simd, 0.0);
        update(
            simd,
            peaks.get_mut(..len).unwrap_or_default(),
            [current],
            |_, [sample]| {
                let magnitude = sample.abs();
                magnitude.simd_ge(zero).select(magnitude, zero)
            },
        );
        for &sample in current.iter().take(len).skip(len.saturating_sub(HISTORY)) {
            history.copy_within(HISTORY.min(1).., 0);
            if let Some(newest) = history.last_mut() {
                *newest = sample;
            }
        }
        if len > 0 {
            *valid = true;
        }
        len
    }
}

impl<const TAPS: usize, const PHASES: usize, const CHANNELS: usize, const HISTORY: usize>
    Fir<TAPS, PHASES, CHANNELS, HISTORY>
{
    #[inline(always)]
    fn active_flags(
        sample: f32,
        held: f32,
        (future, history): (&[f32], &[f32; HISTORY]),
        valid: bool,
    ) -> (bool, bool) {
        if TAPS.min(PHASES) == 0 {
            return (false, false);
        }
        let past = &history[HISTORY.min(1)..];
        let zero = sample == 0.0 && held == 0.0 && future.iter().take(TAPS).all(|&s| s == 0.0);
        let ahead = !(zero && past.iter().all(|&s| s == 0.0));
        let behind = !valid && !(zero && history.iter().all(|&s| s == 0.0));
        (ahead, behind)
    }

    #[inline(always)]
    fn eval_overflow<S: Simd>(
        simd: S,
        taps: &[[f32; PHASES]; TAPS],
        window: &(impl Iterator<Item = f32> + Clone),
        flags: (f32, bool, bool),
    ) -> (f32, f32) {
        let lanes = f32x8::<S>::LEN;
        let start = if TAPS > MAX_PREPACKED_TAPS {
            0
        } else {
            PREPACKED_BATCHES.saturating_mul(lanes)
        };
        let (mut ahead, mut behind) = (0.0_f32, 0.0_f32);
        for first_phase in (start..PHASES).step_by(lanes) {
            let (a, b) = PhaseBatch::eval_streaming(simd, taps, first_phase, window.clone(), flags);
            ahead = ahead.max(a);
            behind = behind.max(b);
        }
        (ahead, behind)
    }

    #[inline(always)]
    fn step_one<S: Simd>(
        simd: S,
        batches: &[Option<PhaseBatch<S>>; PREPACKED_BATCHES],
        taps: &[[f32; PHASES]; TAPS],
        (sample, future, peak): (f32, &[f32], &mut f32),
        (history, shared, valid): (&mut [f32; HISTORY], &mut f32, &mut bool),
    ) {
        *peak = sample.abs().max(0.0);
        let held = future.last().copied().unwrap_or(sample);
        let (ahead_on, behind_on) = Self::active_flags(sample, held, (future, history), *valid);
        let mut ahead = 0.0_f32;
        let mut behind = if *valid { *shared } else { 0.0 };
        if ahead_on || behind_on {
            let past = &history[HISTORY.min(1)..];
            let window = fill_window::<TAPS>(past, sample, future, held);
            let flags = (history.first().copied().unwrap_or(0.0), ahead_on, behind_on);
            if TAPS <= MAX_PREPACKED_TAPS {
                let mut scratch = [0.0; MAX_PREPACKED_TAPS];
                for (slot, input) in scratch.iter_mut().zip(window.clone()) {
                    *slot = input;
                }
                for batch in batches.iter().flatten() {
                    let (a, b) = batch.eval(simd, scratch.iter().copied().take(TAPS), flags);
                    ahead = ahead.max(a);
                    behind = behind.max(b);
                }
            }
            if TAPS > MAX_PREPACKED_TAPS
                || PHASES > PREPACKED_BATCHES.saturating_mul(f32x8::<S>::LEN)
            {
                let (a, b) = Self::eval_overflow(simd, taps, &window, flags);
                ahead = ahead.max(a);
                behind = behind.max(b);
            }
        }
        *shared = ahead;
        *peak = peak.max(PeakHold::peak(&[ahead, behind]));
        if !history.is_empty() {
            history.copy_within(1.., 0);
            if let Some(newest) = history.last_mut() {
                *newest = sample;
            }
        }
        *valid = true;
    }

    #[inline(always)]
    fn try_fast_interior<S: Simd>(
        simd: S,
        taps: &[[f32; PHASES]; TAPS],
        (raw, current, peaks): (&[f32], &[f32], &mut [f32]),
        (history_after_0, shared): (&mut [f32; HISTORY], &mut f32),
    ) -> usize {
        let len = current.len();
        let past_len = HISTORY.saturating_sub(1);
        let fut_tail = TAPS.saturating_sub(past_len.saturating_add(1));
        let interior_end = len.min(raw.len().saturating_sub(fut_tail));
        let chunks = interior_end.saturating_sub(1) / FAST_LANE_LEN;
        if chunks == 0 || chunks > MAX_FAST_CHUNKS || len > FAST_MAX_LEN || past_len > FAST_MAX_PAST
        {
            return 1;
        }
        let Some(plan) = FastPlan::build(taps) else {
            return 1;
        };
        let raw_check = raw.get(..len.saturating_add(fut_tail)).unwrap_or(raw);
        if !(all_finite(history_after_0) && all_finite(current) && all_finite(raw_check)) {
            return 1;
        }
        let raw_after_0 = raw.get(1..).unwrap_or_default();
        let mut past_stream = [0.0_f32; PAST_STREAM_CAP];
        if let (Some(dst), Some(src)) = (
            past_stream.get_mut(..past_len),
            history_after_0.get(HISTORY.min(1)..),
        ) {
            dst.copy_from_slice(src);
        }
        let past_end = past_len.saturating_add(len.saturating_sub(1));
        if let (Some(dst), Some(src)) =
            (past_stream.get_mut(past_len..past_end), current.get(1..len))
        {
            dst.copy_from_slice(src);
        }
        plan.eval_chunks(
            simd,
            taps,
            (&past_stream, raw_after_0, current),
            (chunks, past_len, shared, peaks),
        );
        let next_frame = chunks.saturating_mul(FAST_LANE_LEN).saturating_add(1);
        sync_history_after_fast(history_after_0, current, next_frame);
        next_frame
    }

    #[inline(never)]
    pub(in crate::backend) fn process_kernel<S: Simd>(
        simd: S,
        detector: &mut Self,
        channel: usize,
        raw: &[f32],
        current: &[f32],
        peaks: &mut [f32],
    ) -> usize {
        simd.vectorize(
            #[inline(always)]
            || {
                let (Some(history), Some(shared), Some(valid)) = (
                    detector.history.get_mut(channel),
                    detector.shared_peak.get_mut(channel),
                    detector.shared_valid.get_mut(channel),
                ) else {
                    return 0;
                };
                let len = raw.len().min(current.len()).min(peaks.len());
                if len == 0 {
                    return 0;
                }
                let (batches, _) = PhaseBatch::prepack(simd, &detector.taps);
                let current = current.get(..len).unwrap_or_default();
                let peaks = peaks.get_mut(..len).unwrap_or_default();
                let (Some(&sample), Some(peak)) = (current.first(), peaks.first_mut()) else {
                    return 0;
                };
                Self::step_one(
                    simd,
                    &batches,
                    &detector.taps,
                    (sample, raw.get(1..).unwrap_or_default(), peak),
                    (history, shared, valid),
                );
                let next_frame = Self::try_fast_interior(
                    simd,
                    &detector.taps,
                    (raw, current, peaks),
                    (history, shared),
                );
                for (frame, (&sample, peak)) in
                    current.iter().zip(peaks).enumerate().skip(next_frame)
                {
                    let future = raw.get(frame.saturating_add(1)..).unwrap_or_default();
                    Self::step_one(
                        simd,
                        &batches,
                        &detector.taps,
                        (sample, future, peak),
                        (history, shared, valid),
                    );
                }
                len
            },
        )
    }
}
