use std::num::NonZeroUsize;

use fearless_simd::{f64x2, prelude::*};
use num_traits::AsPrimitive;

use crate::{
    backend::svf,
    consts,
    filter::{Response, coefficients},
};

struct Section {
    state1: Box<[f64]>,
    state2: Box<[f64]>,
    quiet: Box<[usize]>,
    coefficients: [f64; 3],
}

impl Section {
    fn new(channels: NonZeroUsize, gain: f64) -> Self {
        let count = channels.get();
        Self {
            state1: std::iter::repeat_n(0.0, count).collect(),
            state2: std::iter::repeat_n(0.0, count).collect(),
            quiet: std::iter::repeat_n(0, count).collect(),
            coefficients: coefficients(gain, consts::CROSSOVER_DAMPING),
        }
    }

    fn reset(&mut self) {
        self.state1.fill(0.0);
        self.state2.fill(0.0);
        self.quiet.fill(0);
    }
}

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
            response,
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
fn run_scalar_chain<const N: usize>(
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
        let ([next1, next2], output) =
            svf::step(simd, x, [*m1, *m2], *c, consts::CROSSOVER_DAMPING, response);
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
fn run_pair_simd_chain<S: Simd, const N: usize>(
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
fn constant_input(input: &[&[f32]]) -> bool {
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

pub(crate) struct Split {
    lowpass: [Section; 2],
    highpass: [Section; 2],
    allpass: Box<[Section]>,
}

impl Split {
    pub(crate) fn new(channels: NonZeroUsize, gain: f64, later: impl Iterator<Item = f64>) -> Self {
        Self {
            lowpass: std::array::from_fn(|_| Section::new(channels, gain)),
            highpass: std::array::from_fn(|_| Section::new(channels, gain)),
            allpass: later
                .map(|later_gain| Section::new(channels, later_gain))
                .collect(),
        }
    }

    pub(crate) fn reset(&mut self) {
        for section in self
            .lowpass
            .iter_mut()
            .chain(&mut self.highpass)
            .chain(&mut self.allpass)
        {
            section.reset();
        }
    }

    pub(crate) fn retune(&mut self, gain: f64, later: impl Iterator<Item = f64>) {
        for section in self.lowpass.iter_mut().chain(&mut self.highpass) {
            section.coefficients = coefficients(gain, consts::CROSSOVER_DAMPING);
        }
        for (section, gain) in self.allpass.iter_mut().zip(later) {
            section.coefficients = coefficients(gain, consts::CROSSOVER_DAMPING);
        }
        self.reset();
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
fn process_channel_scalar(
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
    for (channel, (src, dst)) in input.iter().zip(bands.iter_mut()).enumerate() {
        process_channel_scalar(splits, channel, src, dst, frames);
    }
}

#[cfg(test)]
mod tests {
    use fearless_simd::{Level, dispatch};
    use kithara_test_utils::kithara;
    use num_traits::ToPrimitive;

    use super::*;

    fn parity(channels: usize, bands: usize) {
        let count = NonZeroUsize::new(channels).expect("nonzero test channels");
        let gains: Vec<_> = (0..bands.checked_sub(1).expect("one high band"))
            .map(|index| {
                0.01 * index
                    .saturating_add(1)
                    .to_f64()
                    .expect("bounded section index")
            })
            .collect();
        let make = || {
            gains
                .iter()
                .enumerate()
                .map(|(index, gain)| {
                    Split::new(
                        count,
                        *gain,
                        gains.iter().copied().skip(index.saturating_add(1)),
                    )
                })
                .collect::<Vec<Split>>()
        };
        let mut native = make();
        let mut fallback = make();
        let mut scalar = make();
        for retune in [false, true] {
            if retune {
                for splits in [&mut native, &mut fallback, &mut scalar] {
                    for (index, split) in splits.iter_mut().enumerate() {
                        split.retune(
                            *gains.get(index).expect("prepared split gain") * 0.5,
                            gains
                                .iter()
                                .skip(index.saturating_add(1))
                                .map(|gain| gain * 0.5),
                        );
                    }
                }
            }
            for reset in [false, true] {
                if reset {
                    for split in native.iter_mut().chain(&mut fallback).chain(&mut scalar) {
                        split.reset();
                    }
                }
                for frames in [0, 1, 7, 255, 256, 257, 8192, 513] {
                    // The trailing zero blocks run consecutively: the long one
                    // retires every section and the short one enters the
                    // settled constant shortcut on this full channel/band matrix.
                    let input_storage: Vec<Vec<f32>> = (0..channels)
                        .map(|channel| {
                            if frames == 8192 || frames == 513 {
                                return vec![0.0; frames];
                            }
                            [0.0, -0.0, 1.0, -0.5, f32::MIN_POSITIVE, f32::from_bits(1)]
                                .into_iter()
                                .cycle()
                                .skip(channel)
                                .take(frames)
                                .collect()
                        })
                        .collect();
                    let input: Vec<&[f32]> = input_storage.iter().map(Vec::as_slice).collect();
                    let mut actual_storage =
                        vec![vec![-7.0; bands.saturating_mul(frames).saturating_add(1)]; channels];
                    let mut expected_storage = actual_storage.clone();
                    let mut scalar_storage = actual_storage.clone();
                    {
                        let mut actual: Vec<&mut [f32]> =
                            actual_storage.iter_mut().map(Vec::as_mut_slice).collect();
                        let mut expected: Vec<&mut [f32]> =
                            expected_storage.iter_mut().map(Vec::as_mut_slice).collect();
                        let mut scalar_output: Vec<&mut [f32]> =
                            scalar_storage.iter_mut().map(Vec::as_mut_slice).collect();
                        dispatch!(Level::new(), simd => process_kernel(simd, &mut native, &input, &mut actual, frames));
                        dispatch!(Level::fallback(), simd => process_kernel(simd, &mut fallback, &input, &mut expected, frames));
                        process_scalar(&mut scalar, &input, &mut scalar_output, frames);
                    }
                    for (actual, expected) in scalar_storage
                        .iter()
                        .flatten()
                        .zip(expected_storage.iter().flatten())
                    {
                        assert_eq!(
                            actual.to_bits(),
                            expected.to_bits(),
                            "scalar channels{channels} bands{bands} frames{frames}"
                        );
                    }
                    for candidate in [&native, &scalar] {
                        for (actual, expected) in candidate.iter().zip(&fallback) {
                            let actual = actual
                                .lowpass
                                .iter()
                                .chain(&actual.highpass)
                                .chain(&actual.allpass);
                            let expected = expected
                                .lowpass
                                .iter()
                                .chain(&expected.highpass)
                                .chain(&expected.allpass);
                            for (actual, expected) in actual.zip(expected) {
                                assert_eq!(actual.quiet, expected.quiet);
                                for (actual, expected) in actual
                                    .state1
                                    .iter()
                                    .chain(&actual.state2)
                                    .zip(expected.state1.iter().chain(&expected.state2))
                                {
                                    assert_eq!(
                                        actual.to_bits(),
                                        expected.to_bits(),
                                        "carried channels{channels} bands{bands} frames{frames}"
                                    );
                                }
                            }
                        }
                    }
                    for (actual, expected) in actual_storage
                        .iter()
                        .flatten()
                        .zip(expected_storage.iter().flatten())
                    {
                        assert_eq!(
                            actual.to_bits(),
                            expected.to_bits(),
                            "channels{channels} bands{bands} frames{frames}"
                        );
                    }
                }
            }
        }
    }

    #[kithara::test]
    #[case::bands_1_channels_1(1, 1)]
    #[case::bands_1_channels_2(2, 1)]
    #[case::bands_1_channels_3(3, 1)]
    #[case::bands_1_channels_6(6, 1)]
    #[case::bands_3_channels_1(1, 3)]
    #[case::bands_3_channels_2(2, 3)]
    #[case::bands_3_channels_3(3, 3)]
    #[case::bands_3_channels_6(6, 3)]
    #[case::bands_10_channels_1(1, 10)]
    #[case::bands_10_channels_2(2, 10)]
    #[case::bands_10_channels_3(3, 10)]
    #[case::bands_10_channels_6(6, 10)]
    fn scalar_simd_and_fallback_crossovers_keep_exact_state_across_partitions_and_retunes(
        #[case] channels: usize,
        #[case] bands: usize,
    ) {
        parity(channels, bands);
    }

    /// Script block: `(frames, per-lane input, per-lane state cycle at entry)`.
    /// `None` inputs vary per frame; `Some(period)` cycles are asserted on the
    /// one-frame reference before the block runs.
    type Block = (usize, [Option<f32>; 2], [Option<usize>; 2]);

    /// (a) consecutive settled silence blocks: `0.0`, `-0.0`, and subnormal
    /// input from retired state, in odd and even lengths.
    fn silence_script() -> Vec<Block> {
        let subnormal = f32::from_bits(1);
        vec![
            (8, [Some(0.0), Some(0.0)], [None, None]),
            (256, [Some(0.0), Some(0.0)], [Some(1), Some(1)]),
            (257, [Some(-0.0), Some(-0.0)], [Some(1), Some(1)]),
            (256, [Some(subnormal), Some(subnormal)], [Some(1), Some(1)]),
            (257, [Some(-0.0), Some(0.0)], [Some(1), Some(1)]),
            (255, [Some(subnormal), Some(-0.0)], [Some(1), Some(1)]),
            (257, [Some(0.0), None], [Some(1), None]),
            (255, [None, Some(0.0)], [None, None]),
            (256, [None, None], [None, None]),
        ]
    }

    /// (a) nonzero constant DC blocks: the warmup converges to exact steady
    /// states, then odd and even blocks settle a one-sample cycle.
    fn dc_script() -> Vec<Block> {
        vec![
            (1536, [Some(0.5), Some(-0.5)], [None, None]),
            (256, [Some(0.5), Some(-0.5)], [Some(1), Some(1)]),
            (257, [Some(0.5), Some(-0.5)], [Some(1), Some(1)]),
            (256, [Some(-0.5), Some(0.5)], [None, None]),
            (257, [Some(0.5), None], [None, None]),
            (256, [None, Some(-0.5)], [None, None]),
            (255, [None, None], [None, None]),
        ]
    }

    /// (a) Two-sample cycle blocks. Warmup locks the cycle, even blocks settle
    /// `Some(2)`, and odd blocks make `frames.is_multiple_of` false so the
    /// probe runs the recurrence.
    fn cycle_script() -> Vec<Block> {
        let steady = std::f32::consts::E;
        vec![
            (2048, [Some(steady), Some(steady)], [None, None]),
            (256, [Some(steady), Some(steady)], [Some(2), Some(2)]),
            (257, [Some(steady), Some(steady)], [Some(2), Some(2)]),
            (255, [Some(steady), Some(steady)], [Some(2), Some(2)]),
            (512, [Some(steady), Some(steady)], [Some(2), Some(2)]),
            (257, [Some(steady), None], [Some(2), None]),
            (256, [None, None], [None, None]),
        ]
    }

    fn chain<const N: usize>(gain: f64) -> [Section; N] {
        let two = NonZeroUsize::MIN.saturating_add(1);
        std::array::from_fn(|_| Section::new(two, gain))
    }

    fn lane(frames: usize, value: Option<f32>, channel: usize) -> Vec<f32> {
        value.map_or_else(
            || {
                [0.25, -0.5, 0.75, -1.0, f32::MIN_POSITIVE, f32::from_bits(1)]
                    .into_iter()
                    .cycle()
                    .skip(channel)
                    .take(frames)
                    .collect()
            },
            |value| vec![value; frames],
        )
    }

    /// One channel's carried state, bit-exact like the shortcut probe snapshot.
    fn carried<const N: usize>(sections: &[Section; N], channel: usize) -> Vec<(u64, u64, usize)> {
        sections
            .iter()
            .map(|section| {
                let (s1, s2, quiet) = (
                    section.state1.get(channel).copied().expect("state channel"),
                    section.state2.get(channel).copied().expect("state channel"),
                    section.quiet.get(channel).copied().expect("quiet channel"),
                );
                (s1.to_bits(), s2.to_bits(), quiet)
            })
            .collect()
    }

    /// Drives one scripted block through scalar, SIMD, fallback, and a
    /// one-frame reference. Asserts bit-exact output, carried-state parity,
    /// and the observed shortcut state cycle.
    fn settled_block<const N: usize>(gain: f64, response: Response, script: &[Block]) {
        let mut scalar = chain::<N>(gain);
        let mut native = chain::<N>(gain);
        let mut fallback = chain::<N>(gain);
        let mut reference = chain::<N>(gain);
        for &(frames, [left_value, right_value], cycles) in script {
            let input: [Vec<f32>; 2] = [lane(frames, left_value, 0), lane(frames, right_value, 1)];
            assert_eq!(
                constant_input(&[&input[0], &input[1]]),
                [left_value, right_value].iter().all(Option::is_some),
                "constant classification frames{frames}"
            );
            let mut actual = input.clone();
            let mut simd_out = input.clone();
            let mut fallback_out = input.clone();
            let mut expected = input.clone();
            for (channel, out) in actual.iter_mut().enumerate() {
                run_scalar_chain(&mut scalar, channel, out.as_mut_slice(), response);
            }
            {
                let [left, right] = simd_out.each_mut().map(Vec::as_mut_slice);
                dispatch!(Level::new(), simd => run_pair_simd_chain(
                    simd, &mut native, 0, [left, right], response));
            }
            {
                let [left, right] = fallback_out.each_mut().map(Vec::as_mut_slice);
                dispatch!(Level::fallback(), simd => run_pair_simd_chain(
                    simd, &mut fallback, 0, [left, right], response));
            }
            let entry = [carried(&reference, 0), carried(&reference, 1)];
            let mut after_one = None;
            let mut after_two = None;
            for frame in 0..frames {
                for (channel, out) in expected.iter_mut().enumerate() {
                    let one = out.get_mut(frame..=frame).expect("reference frame");
                    run_scalar_chain(&mut reference, channel, one, response);
                }
                if frame == 0 {
                    after_one = Some([carried(&reference, 0), carried(&reference, 1)]);
                }
                if frame == 1 {
                    after_two = Some([carried(&reference, 0), carried(&reference, 1)]);
                }
            }
            let after_one = after_one.expect("first reference frame");
            let after_two = after_two.expect("second reference frame");
            for (channel, (((cycle, entry), after_one), after_two)) in cycles
                .iter()
                .zip(&entry)
                .zip(&after_one)
                .zip(&after_two)
                .enumerate()
            {
                match cycle {
                    Some(1) => assert_eq!(
                        after_one, entry,
                        "settled period 1 frames{frames} channel{channel}"
                    ),
                    Some(_) => {
                        assert_ne!(
                            after_one, entry,
                            "two-sample cycle first step frames{frames} channel{channel}"
                        );
                        assert_eq!(
                            after_two, entry,
                            "settled period 2 frames{frames} channel{channel}"
                        );
                    }
                    None => {}
                }
            }
            for (label, out, sections) in [
                ("scalar", &actual, &scalar),
                ("simd", &simd_out, &native),
                ("fallback", &fallback_out, &fallback),
            ] {
                for (channel, (got, want)) in out.iter().zip(&expected).enumerate() {
                    for (frame, (got, want)) in got.iter().zip(want).enumerate() {
                        assert_eq!(
                            got.to_bits(),
                            want.to_bits(),
                            "{label} output frames{frames} channel{channel} frame{frame}"
                        );
                    }
                    assert_eq!(
                        carried(sections, channel),
                        carried(&reference, channel),
                        "{label} carried frames{frames} channel{channel}"
                    );
                }
            }
        }
    }

    /// Tests (a)(b)(c): settled silence, DC blocks, and a two-sample cycle
    /// checking `frames.is_multiple_of`. Also checks asymmetric stereo and
    /// resumed non-constant input right after shortcutted blocks.
    #[kithara::test]
    fn settled_constant_cycles_match_scalar_simd_and_fallback_state() {
        /// `tan(π/8)`: constant DC converges to exact steady states within a warmup.
        const DC_GAIN: f64 = 0.414_213_562_373_095_1;
        /// `tan(π·1000/48000)`: constant `e` locks a two-sample state cycle.
        const CYCLE_GAIN: f64 = 0.065_543_462_815_238_22;

        for response in [Response::LowPass, Response::HighPass, Response::AllPass] {
            settled_block::<2>(DC_GAIN, response, &silence_script());
            settled_block::<2>(DC_GAIN, response, &dc_script());
            settled_block::<2>(CYCLE_GAIN, response, &cycle_script());
            settled_block::<1>(DC_GAIN, response, &silence_script());
            settled_block::<1>(CYCLE_GAIN, response, &cycle_script());
        }
    }
}
