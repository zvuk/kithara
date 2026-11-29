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

    #[inline(always)]
    fn run_pair<S: Simd>(
        &mut self,
        simd: S,
        channel: usize,
        samples: [&mut [f32]; 2],
        response: Response,
    ) {
        let Some(end) = channel.checked_add(2) else {
            return;
        };
        let (Some([s1_slot0, s1_slot1]), Some([s2_slot0, s2_slot1]), Some([q_slot0, q_slot1])) = (
            self.state1.get_mut(channel..end),
            self.state2.get_mut(channel..end),
            self.quiet.get_mut(channel..end),
        ) else {
            return;
        };
        let mut s1 = f64x2::simd_from(simd, [*s1_slot0, *s1_slot1]);
        let mut s2 = f64x2::simd_from(simd, [*s2_slot0, *s2_slot1]);
        let mut quiet = [*q_slot0, *q_slot1];
        let coefficients = self.coefficients;
        let [samples0, samples1] = samples;
        for (slot0, slot1) in samples0.iter_mut().zip(samples1.iter_mut()) {
            let (in0, in1) = (*slot0, *slot1);
            let x = f64x2::simd_from(simd, [f64::from(in0), f64::from(in1)]);
            let ([next1, next2], output) = svf::step(
                simd,
                x,
                [s1, s2],
                coefficients,
                consts::CROSSOVER_DAMPING,
                response,
            );
            let [out0, out1]: [f64; 2] = output.into();
            let (out0, out1): (f32, f32) = (out0.as_(), out1.as_());
            *slot0 = out0;
            *slot1 = out1;
            s1 = next1;
            s2 = next2;
            let silent0 = in0.abs() <= consts::SILENT_PEAK && out0.abs() <= consts::SILENT_PEAK;
            let silent1 = in1.abs() <= consts::SILENT_PEAK && out1.abs() <= consts::SILENT_PEAK;
            if silent0 || silent1 {
                retire_pair(simd, [silent0, silent1], &mut quiet, [&mut s1, &mut s2]);
            } else {
                quiet = [0, 0];
            }
        }
        [*s1_slot0, *s1_slot1] = s1.into();
        [*s2_slot0, *s2_slot1] = s2.into();
        [*q_slot0, *q_slot1] = quiet;
    }

    #[inline(always)]
    fn run_scalar(&mut self, channel: usize, samples: &mut [f32], response: Response) {
        let (Some(s1_slot), Some(s2_slot), Some(quiet_slot)) = (
            self.state1.get_mut(channel),
            self.state2.get_mut(channel),
            self.quiet.get_mut(channel),
        ) else {
            return;
        };
        let mut s1 = *s1_slot;
        let mut s2 = *s2_slot;
        let mut quiet = *quiet_slot;
        let coefficients = self.coefficients;
        for sample in samples {
            let input = *sample;
            let ([next1, next2], output) = svf::step_scalar(
                f64::from(input),
                [s1, s2],
                coefficients,
                consts::CROSSOVER_DAMPING,
                response,
            );
            let output: f32 = output.as_();
            *sample = output;
            s1 = next1;
            s2 = next2;
            if input.abs() <= consts::SILENT_PEAK && output.abs() <= consts::SILENT_PEAK {
                quiet = quiet.saturating_add(1).min(consts::SECTION_MEMORY);
                if quiet == consts::SECTION_MEMORY {
                    s1 = 0.0;
                    s2 = 0.0;
                }
            } else {
                quiet = 0;
            }
        }
        *s1_slot = s1;
        *s2_slot = s2;
        *quiet_slot = quiet;
    }

    fn reset(&mut self) {
        self.state1.fill(0.0);
        self.state2.fill(0.0);
        self.quiet.fill(0);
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
        for section in &mut split.lowpass {
            section.run_pair(simd, channel, [band0, band1], Response::LowPass);
        }
        for section in &mut split.allpass {
            section.run_pair(simd, channel, [band0, band1], Response::AllPass);
        }
        for section in &mut split.highpass {
            section.run_pair(simd, channel, [high0, high1], Response::HighPass);
        }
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
        for section in &mut split.lowpass {
            section.run_scalar(channel, band, Response::LowPass);
        }
        for section in &mut split.allpass {
            section.run_scalar(channel, band, Response::AllPass);
        }
        for section in &mut split.highpass {
            section.run_scalar(channel, high, Response::HighPass);
        }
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
                for frames in [0, 1, 7, 255, 256, 257, 8192] {
                    let input_storage: Vec<Vec<f32>> = (0..channels)
                        .map(|channel| {
                            if frames == 8192 {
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
    fn scalar_simd_and_fallback_crossovers_keep_exact_state_across_partitions_and_retunes() {
        for bands in [1, 3, 10] {
            for channels in [1, 2, 3, 6] {
                parity(channels, bands);
            }
        }
    }
}
