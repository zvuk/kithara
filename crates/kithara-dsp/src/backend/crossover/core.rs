use std::num::NonZeroUsize;

use fearless_simd::{f64x2, prelude::*};
use num_traits::AsPrimitive;

use super::{section::Section, split::Split};
use crate::{
    backend::{
        all_finite,
        svf::{self, Tap},
    },
    consts,
    filter::Response,
};

#[inline(always)]
fn retire_scalar(silent: bool, quiet: &mut usize, [s1, s2]: [&mut f64; 2]) {
    if silent {
        *quiet = quiet.saturating_add(1).min(consts::SECTION_MEMORY);
        if *quiet == consts::SECTION_MEMORY {
            *s1 = 0.0;
            *s2 = 0.0;
        }
    } else {
        *quiet = 0;
    }
}

/// One frame through an N-section chain, returning the cascaded output.
#[inline(always)]
fn step_scalar_chain<const N: usize>(
    mem1: &mut [f64; N],
    mem2: &mut [f64; N],
    quiet: &mut [usize; N],
    coeffs: &[[f64; 3]; N],
    sample: f32,
    response: Response,
) -> f32 {
    let mut x = sample;
    for (((m1, m2), q), c) in mem1
        .iter_mut()
        .zip(mem2.iter_mut())
        .zip(quiet.iter_mut())
        .zip(coeffs)
    {
        let input = x;
        let ([next1, next2], output) = svf::step_scalar(
            f64::from(input),
            [*m1, *m2],
            *c,
            consts::CROSSOVER_DAMPING,
            Tap::Response(response),
        );
        let out: f32 = output.as_();
        *m1 = next1;
        *m2 = next2;
        retire_scalar(
            input.abs() <= consts::SILENT_PEAK && out.abs() <= consts::SILENT_PEAK,
            q,
            [m1, m2],
        );
        x = out;
    }
    x
}

#[inline(always)]
pub(super) fn run_scalar_chain<const N: usize>(
    sections: &mut [Section; N],
    channel: usize,
    samples: &mut [f32],
    response: Response,
) {
    let mut mem1 = [0.0_f64; N];
    let mut mem2 = [0.0_f64; N];
    let mut quiet = [0_usize; N];
    let mut coeffs = [[0.0_f64; 3]; N];
    for (section, (((m1, m2), q), c)) in sections.iter().zip(
        mem1.iter_mut()
            .zip(mem2.iter_mut())
            .zip(quiet.iter_mut())
            .zip(coeffs.iter_mut()),
    ) {
        let (Some(s1_slot), Some(s2_slot), Some(q_slot)) = (
            section.state1.get(channel),
            section.state2.get(channel),
            section.quiet.get(channel),
        ) else {
            return;
        };
        *m1 = *s1_slot;
        *m2 = *s2_slot;
        *q = *q_slot;
        *c = section.coefficients;
    }
    let frames = samples.len();
    let mut probed = 0_usize;
    if constant_input(&[samples]) {
        let initial = (mem1.map(f64::to_bits), mem2.map(f64::to_bits), quiet);
        let mut settled = None;
        for period in 1..=2_usize {
            let Some(sample) = samples.get_mut(probed) else {
                break;
            };
            *sample =
                step_scalar_chain(&mut mem1, &mut mem2, &mut quiet, &coeffs, *sample, response);
            probed = period;
            if frames.is_multiple_of(period)
                && (mem1.map(f64::to_bits), mem2.map(f64::to_bits), quiet) == initial
            {
                settled = NonZeroUsize::new(period);
                break;
            }
        }
        if let Some(period) = settled {
            repeat_prefix(samples, period);
            return;
        }
    }
    if let Some(rest) = samples.get_mut(probed..) {
        for sample in rest {
            *sample =
                step_scalar_chain(&mut mem1, &mut mem2, &mut quiet, &coeffs, *sample, response);
        }
    }
    for (section, ((m1, m2), q)) in sections
        .iter_mut()
        .zip(mem1.iter().zip(mem2.iter()).zip(quiet.iter()))
    {
        let (Some(s1_slot), Some(s2_slot), Some(q_slot)) = (
            section.state1.get_mut(channel),
            section.state2.get_mut(channel),
            section.quiet.get_mut(channel),
        ) else {
            return;
        };
        *s1_slot = *m1;
        *s2_slot = *m2;
        *q_slot = *q;
    }
}

#[inline(always)]
fn run_scalar_slice(
    sections: &mut [Section],
    channel: usize,
    samples: &mut [f32],
    response: Response,
) {
    let (quads, rest) = sections.as_chunks_mut::<4>();
    for chunk in quads {
        run_scalar_chain(chunk, channel, samples, response);
    }
    let (pairs, rem) = rest.as_chunks_mut::<2>();
    for chunk in pairs {
        run_scalar_chain(chunk, channel, samples, response);
    }
    for section in rem {
        run_scalar_chain(std::array::from_mut(section), channel, samples, response);
    }
}

/// One frame through a pair-lane N-section chain, returning the two cascaded outputs.
#[inline(always)]
fn step_pair_simd_chain<S: Simd, const N: usize>(
    simd: S,
    mem1: &mut [f64x2<S>; N],
    mem2: &mut [f64x2<S>; N],
    quiet: &mut [[usize; 2]; N],
    coeffs: &[[f64; 3]; N],
    [x0, x1]: [f32; 2],
    response: Response,
) -> [f32; 2] {
    let (mut x0, mut x1) = (x0, x1);
    for (((m1, m2), q), c) in mem1
        .iter_mut()
        .zip(mem2.iter_mut())
        .zip(quiet.iter_mut())
        .zip(coeffs)
    {
        let x = f64x2::simd_from(simd, [f64::from(x0), f64::from(x1)]);
        let tap = Tap::Response(response);
        let ([next1, next2], output) =
            svf::step(simd, x, [*m1, *m2], *c, consts::CROSSOVER_DAMPING, tap);
        let [o0, o1]: [f64; 2] = output.into();
        let (out0, out1): (f32, f32) = (o0.as_(), o1.as_());
        *m1 = next1;
        *m2 = next2;
        let silent0 = x0.abs() <= consts::SILENT_PEAK && out0.abs() <= consts::SILENT_PEAK;
        let silent1 = x1.abs() <= consts::SILENT_PEAK && out1.abs() <= consts::SILENT_PEAK;
        if silent0 || silent1 {
            retire_pair(simd, [silent0, silent1], q, [m1, m2]);
        } else {
            *q = [0, 0];
        }
        x0 = out0;
        x1 = out1;
    }
    [x0, x1]
}

#[inline(always)]
pub(super) fn run_pair_simd_chain<S: Simd, const N: usize>(
    simd: S,
    sections: &mut [Section; N],
    channel: usize,
    [left, right]: [&mut [f32]; 2],
    response: Response,
) {
    let Some(end) = channel.checked_add(2) else {
        return;
    };
    let mut mem1 = [f64x2::simd_from(simd, [0.0, 0.0]); N];
    let mut mem2 = [f64x2::simd_from(simd, [0.0, 0.0]); N];
    let mut quiet = [[0_usize; 2]; N];
    let mut coeffs = [[0.0_f64; 3]; N];
    for (section, (((m1, m2), q), c)) in sections.iter().zip(
        mem1.iter_mut()
            .zip(mem2.iter_mut())
            .zip(quiet.iter_mut())
            .zip(coeffs.iter_mut()),
    ) {
        let (Some(&[s1_0, s1_1]), Some(&[s2_0, s2_1]), Some(&[q0, q1])) = (
            section.state1.get(channel..end),
            section.state2.get(channel..end),
            section.quiet.get(channel..end),
        ) else {
            return;
        };
        *m1 = f64x2::simd_from(simd, [s1_0, s1_1]);
        *m2 = f64x2::simd_from(simd, [s2_0, s2_1]);
        *q = [q0, q1];
        *c = section.coefficients;
    }
    let frames = left.len();
    let mut probed = 0_usize;
    if constant_input(&[left, right]) {
        let initial = (pair_state_bits(&mem1), pair_state_bits(&mem2), quiet);
        let mut settled = None;
        for period in 1..=2_usize {
            let (Some(sl), Some(sr)) = (left.get_mut(probed), right.get_mut(probed)) else {
                break;
            };
            let [out0, out1] = step_pair_simd_chain(
                simd,
                &mut mem1,
                &mut mem2,
                &mut quiet,
                &coeffs,
                [*sl, *sr],
                response,
            );
            *sl = out0;
            *sr = out1;
            probed = period;
            if frames.is_multiple_of(period)
                && (pair_state_bits(&mem1), pair_state_bits(&mem2), quiet) == initial
            {
                settled = NonZeroUsize::new(period);
                break;
            }
        }
        if let Some(period) = settled {
            repeat_prefix(left, period);
            repeat_prefix(right, period);
            return;
        }
    }
    if let (Some(pending_l), Some(pending_r)) = (left.get_mut(probed..), right.get_mut(probed..)) {
        for (sl, sr) in pending_l.iter_mut().zip(pending_r.iter_mut()) {
            let [out0, out1] = step_pair_simd_chain(
                simd,
                &mut mem1,
                &mut mem2,
                &mut quiet,
                &coeffs,
                [*sl, *sr],
                response,
            );
            *sl = out0;
            *sr = out1;
        }
    }
    for (section, ((m1, m2), &[q0, q1])) in sections
        .iter_mut()
        .zip(mem1.iter().zip(mem2.iter()).zip(quiet.iter()))
    {
        let (Some([s1_0, s1_1]), Some([s2_0, s2_1]), Some([q_0, q_1])) = (
            section.state1.get_mut(channel..end),
            section.state2.get_mut(channel..end),
            section.quiet.get_mut(channel..end),
        ) else {
            return;
        };
        [*s1_0, *s1_1] = (*m1).into();
        [*s2_0, *s2_1] = (*m2).into();
        *q_0 = q0;
        *q_1 = q1;
    }
}

/// A constant block has one repeated bit pattern per equal-length channel.
pub(super) fn constant_input(input: &[&[f32]]) -> bool {
    let Some(first) = input.first() else {
        return false;
    };
    let frames = first.len();
    frames > 1
        && input.iter().all(|plane| {
            plane.len() == frames
                && plane.split_first().is_some_and(|(first, rest)| {
                    rest.iter()
                        .all(|sample| sample.to_bits() == first.to_bits())
                })
        })
}

/// Extends a rendered cycle by doubling its prefix, preserving every sample bit.
fn repeat_prefix(samples: &mut [f32], period: NonZeroUsize) {
    let mut filled = period.get();
    while filled < samples.len() {
        let count = filled.min(samples.len().saturating_sub(filled));
        samples.copy_within(..count, filled);
        filled = filled.saturating_add(count);
    }
}

/// Every recurrence state bit must stay unchanged before a repeated input can be filled.
fn pair_state_bits<S: Simd, const N: usize>(state: &[f64x2<S>; N]) -> [[u64; 2]; N] {
    state.map(|value| {
        let lanes: [f64; 2] = value.into();
        lanes.map(f64::to_bits)
    })
}

#[inline(always)]
fn run_pair_simd_slice<S: Simd>(
    simd: S,
    sections: &mut [Section],
    channel: usize,
    [left, right]: [&mut [f32]; 2],
    response: Response,
) {
    let (quads, rest) = sections.as_chunks_mut::<4>();
    for chunk in quads {
        run_pair_simd_chain(simd, chunk, channel, [left, right], response);
    }
    let (pairs, rem) = rest.as_chunks_mut::<2>();
    for chunk in pairs {
        run_pair_simd_chain(simd, chunk, channel, [left, right], response);
    }
    for section in rem {
        run_pair_simd_chain(
            simd,
            std::array::from_mut(section),
            channel,
            [left, right],
            response,
        );
    }
}

#[inline(always)]
fn retire_pair<S: Simd>(
    simd: S,
    [silent0, silent1]: [bool; 2],
    [q0, q1]: &mut [usize; 2],
    [s1, s2]: [&mut f64x2<S>; 2],
) {
    *q0 = if silent0 {
        q0.saturating_add(1).min(consts::SECTION_MEMORY)
    } else {
        0
    };
    *q1 = if silent1 {
        q1.saturating_add(1).min(consts::SECTION_MEMORY)
    } else {
        0
    };
    if *q0 == consts::SECTION_MEMORY || *q1 == consts::SECTION_MEMORY {
        let [mut a0, mut a1]: [f64; 2] = (*s1).into();
        let [mut b0, mut b1]: [f64; 2] = (*s2).into();
        if *q0 == consts::SECTION_MEMORY {
            a0 = 0.0;
            b0 = 0.0;
        }
        if *q1 == consts::SECTION_MEMORY {
            a1 = 0.0;
            b1 = 0.0;
        }
        *s1 = f64x2::simd_from(simd, [a0, a1]);
        *s2 = f64x2::simd_from(simd, [b0, b1]);
    }
}

#[inline(always)]
fn split_band_slices(
    splits_len: usize,
    frames: usize,
    dst: &mut [f32],
) -> Option<(&mut [f32], &mut [f32])> {
    let band_count = splits_len.checked_add(1)?;
    let total = band_count.checked_mul(frames)?;
    let high_start = splits_len.checked_mul(frames)?;
    dst.get_mut(..total)?.split_at_mut_checked(high_start)
}

#[inline(always)]
fn process_pair<S: Simd>(
    simd: S,
    splits: &mut [Split],
    channel: usize,
    [src0, src1]: [&[f32]; 2],
    [dst0, dst1]: [&mut [f32]; 2],
    frames: usize,
) {
    if frames == 0 {
        return;
    }
    let (Some(src0), Some(src1)) = (src0.get(..frames), src1.get(..frames)) else {
        return;
    };
    let (Some((lower0, high0)), Some((lower1, high1))) = (
        split_band_slices(splits.len(), frames, dst0),
        split_band_slices(splits.len(), frames, dst1),
    ) else {
        return;
    };
    high0.copy_from_slice(src0);
    high1.copy_from_slice(src1);
    for ((split, band0), band1) in splits
        .iter_mut()
        .zip(lower0.chunks_exact_mut(frames))
        .zip(lower1.chunks_exact_mut(frames))
    {
        band0.copy_from_slice(high0);
        band1.copy_from_slice(high1);
        run_pair_simd_chain(
            simd,
            &mut split.lowpass,
            channel,
            [band0, band1],
            Response::LowPass,
        );
        run_pair_simd_slice(
            simd,
            &mut split.allpass,
            channel,
            [band0, band1],
            Response::AllPass,
        );
        run_pair_simd_chain(
            simd,
            &mut split.highpass,
            channel,
            [high0, high1],
            Response::HighPass,
        );
    }
}

#[inline(always)]
pub(super) fn process_channel_scalar(
    splits: &mut [Split],
    channel: usize,
    src: &[f32],
    dst: &mut [f32],
    frames: usize,
) {
    if frames == 0 {
        return;
    }
    let Some(src) = src.get(..frames) else {
        return;
    };
    let Some((lower, high)) = split_band_slices(splits.len(), frames, dst) else {
        return;
    };
    high.copy_from_slice(src);
    for (split, band) in splits.iter_mut().zip(lower.chunks_exact_mut(frames)) {
        band.copy_from_slice(high);
        run_scalar_chain(&mut split.lowpass, channel, band, Response::LowPass);
        run_scalar_slice(&mut split.allpass, channel, band, Response::AllPass);
        run_scalar_chain(&mut split.highpass, channel, high, Response::HighPass);
    }
}

#[inline(always)]
pub(crate) fn process_kernel<S: Simd>(
    simd: S,
    splits: &mut [Split],
    input: &[&[f32]],
    bands: &mut [&mut [f32]],
    frames: usize,
) {
    if frames == 0 {
        return;
    }
    let (input_pairs, input_tail) = input.as_chunks::<2>();
    let (band_pairs, band_tail) = bands.as_chunks_mut::<2>();
    let mut channel = 0_usize;
    for ([in0, in1], [out0, out1]) in input_pairs.iter().zip(band_pairs.iter_mut()) {
        process_pair(simd, splits, channel, [*in0, *in1], [out0, out1], frames);
        channel = channel.saturating_add(2);
    }
    if let (Some(in0), Some(out0)) = (input_tail.first(), band_tail.first_mut()) {
        process_channel_scalar(splits, channel, in0, out0, frames);
    }
}

pub(crate) fn process_scalar(
    splits: &mut [Split],
    input: &[&[f32]],
    bands: &mut [&mut [f32]],
    frames: usize,
) {
    if frames == 0 {
        return;
    }
    let Some(total) = splits.len().saturating_add(1).checked_mul(frames) else {
        return;
    };
    let (input_pairs, input_tail) = input.as_chunks::<2>();
    let (band_pairs, band_tail) = bands.as_chunks_mut::<2>();
    let mut channel = 0_usize;
    for ([first, second], [left, right]) in input_pairs.iter().zip(band_pairs.iter_mut()) {
        let next = channel.saturating_add(1);
        let shared =
            first
                .get(..frames)
                .zip(second.get(..frames))
                .is_some_and(|(first, second)| {
                    first
                        .iter()
                        .zip(second)
                        .all(|(a, b)| a.is_finite() && a.to_bits() == b.to_bits())
                })
                && left.len() >= total
                && right.len() >= total
                && splits
                    .iter()
                    .all(|split| split.channels_match(channel, next));
        process_channel_scalar(splits, channel, first, left, frames);
        let finite = shared
            && left.get(..total).is_some_and(all_finite)
            && splits.iter().all(|split| split.channel_is_finite(channel));
        if finite && let (Some(first), Some(second)) = (left.get(..total), right.get_mut(..total)) {
            second.copy_from_slice(first);
            for split in &mut *splits {
                split.copy_channel(channel, next);
            }
        } else {
            process_channel_scalar(splits, next, second, right, frames);
        }
        channel = channel.saturating_add(2);
    }
    if let (Some(src), Some(dst)) = (input_tail.first(), band_tail.first_mut()) {
        process_channel_scalar(splits, channel, src, dst, frames);
    }
}
