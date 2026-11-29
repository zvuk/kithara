use std::ops::{Deref, DerefMut};

use fearless_simd::{Level, dispatch, f64x2, prelude::*};
use num_traits::AsPrimitive;

use crate::{
    backend::svf,
    consts,
    filter::{Response, coefficients},
};

struct Section<const CHANNELS: usize> {
    state: [[f64; CHANNELS]; 2],
    quiet: [usize; CHANNELS],
    coefficients: [f64; 3],
}

impl<const CHANNELS: usize> Section<CHANNELS> {
    fn new(gain: f64) -> Self {
        Self {
            state: [[0.0; CHANNELS]; 2],
            quiet: [0; CHANNELS],
            coefficients: coefficients(gain, consts::CROSSOVER_DAMPING),
        }
    }

    fn reset(&mut self) {
        self.state.fill([0.0; CHANNELS]);
        self.quiet.fill(0);
    }
}

#[inline(always)]
fn run_scalar_chain<const N: usize, const CHANNELS: usize>(
    sections: &mut [Section<CHANNELS>; N],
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
        let [state1, state2] = &section.state;
        *m1 = *state1.get(channel).expect("validated scalar channel");
        *m2 = *state2.get(channel).expect("validated scalar channel");
        *q = *section
            .quiet
            .get(channel)
            .expect("validated scalar channel");
        *c = section.coefficients;
    }
    let limit = consts::SECTION_MEMORY;
    for sample in samples {
        let mut x = *sample;
        for (((m1, m2), q), c) in mem1
            .iter_mut()
            .zip(mem2.iter_mut())
            .zip(quiet.iter_mut())
            .zip(&coeffs)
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
            if input.abs() <= consts::SILENT_PEAK && out.abs() <= consts::SILENT_PEAK {
                let next_q = q.saturating_add(1).min(limit);
                *q = next_q;
                if next_q == limit {
                    *m1 = 0.0;
                    *m2 = 0.0;
                } else {
                    *m1 = next1;
                    *m2 = next2;
                }
            } else {
                *q = 0;
                *m1 = next1;
                *m2 = next2;
            }
            x = out;
        }
        *sample = x;
    }
    for (section, ((m1, m2), q)) in sections
        .iter_mut()
        .zip(mem1.iter().zip(mem2.iter()).zip(quiet.iter()))
    {
        let [state1, state2] = &mut section.state;
        *state1.get_mut(channel).expect("validated scalar channel") = *m1;
        *state2.get_mut(channel).expect("validated scalar channel") = *m2;
        *section
            .quiet
            .get_mut(channel)
            .expect("validated scalar channel") = *q;
    }
}

#[inline(always)]
fn run_scalar_slice<const CHANNELS: usize>(
    sections: &mut [Section<CHANNELS>],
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

#[inline(always)]
fn run_pair_simd_chain<S: Simd, const N: usize, const CHANNELS: usize>(
    simd: S,
    sections: &mut [Section<CHANNELS>; N],
    ch0: usize,
    ch1: usize,
    left: &mut [f32],
    right: &mut [f32],
    response: Response,
) {
    let mut mem1 = [f64x2::splat(simd, 0.0); N];
    let mut mem2 = [f64x2::splat(simd, 0.0); N];
    let mut quiet = [[0_usize; 2]; N];
    let mut coeffs = [[0.0_f64; 3]; N];
    for (section, (((m1, m2), q), c)) in sections.iter().zip(
        mem1.iter_mut()
            .zip(mem2.iter_mut())
            .zip(quiet.iter_mut())
            .zip(coeffs.iter_mut()),
    ) {
        let [state1, state2] = &section.state;
        let s1_0 = *state1.get(ch0).expect("validated simd channel");
        let s1_1 = *state1.get(ch1).expect("validated simd channel");
        let s2_0 = *state2.get(ch0).expect("validated simd channel");
        let s2_1 = *state2.get(ch1).expect("validated simd channel");
        *m1 = f64x2::from_slice(simd, &[s1_0, s1_1]);
        *m2 = f64x2::from_slice(simd, &[s2_0, s2_1]);
        *q = [
            *section.quiet.get(ch0).expect("validated simd channel"),
            *section.quiet.get(ch1).expect("validated simd channel"),
        ];
        *c = section.coefficients;
    }
    let limit = consts::SECTION_MEMORY;
    for (sl, sr) in left.iter_mut().zip(right.iter_mut()) {
        let mut x0 = *sl;
        let mut x1 = *sr;
        for (((m1, m2), q), c) in mem1
            .iter_mut()
            .zip(mem2.iter_mut())
            .zip(quiet.iter_mut())
            .zip(&coeffs)
        {
            let x = f64x2::from_slice(simd, &[f64::from(x0), f64::from(x1)]);
            let ([next1, next2], output) =
                svf::step(simd, x, [*m1, *m2], *c, consts::CROSSOVER_DAMPING, response);
            let [o0, o1]: [f64; 2] = output.into();
            let out0: f32 = o0.as_();
            let out1: f32 = o1.as_();
            let s0 = x0.abs() <= consts::SILENT_PEAK && out0.abs() <= consts::SILENT_PEAK;
            let s1 = x1.abs() <= consts::SILENT_PEAK && out1.abs() <= consts::SILENT_PEAK;
            if s0 | s1 {
                let mut lane_m1: [f64; 2] = next1.into();
                let mut lane_m2: [f64; 2] = next2.into();
                for ((lane_q, silent), (lm1, lm2)) in q
                    .iter_mut()
                    .zip([s0, s1])
                    .zip(lane_m1.iter_mut().zip(lane_m2.iter_mut()))
                {
                    let next_q = if silent {
                        lane_q.saturating_add(1).min(limit)
                    } else {
                        0
                    };
                    *lane_q = next_q;
                    if next_q == limit {
                        *lm1 = 0.0;
                        *lm2 = 0.0;
                    }
                }
                *m1 = f64x2::from_slice(simd, &lane_m1);
                *m2 = f64x2::from_slice(simd, &lane_m2);
            } else {
                *q = [0, 0];
                *m1 = next1;
                *m2 = next2;
            }
            x0 = out0;
            x1 = out1;
        }
        *sl = x0;
        *sr = x1;
    }
    for (section, ((m1, m2), [q0, q1])) in sections
        .iter_mut()
        .zip(mem1.iter().zip(mem2.iter()).zip(quiet.iter()))
    {
        let [m1_0, m1_1]: [f64; 2] = (*m1).into();
        let [m2_0, m2_1]: [f64; 2] = (*m2).into();
        let [state1, state2] = &mut section.state;
        *state1.get_mut(ch0).expect("validated simd channel") = m1_0;
        *state1.get_mut(ch1).expect("validated simd channel") = m1_1;
        *state2.get_mut(ch0).expect("validated simd channel") = m2_0;
        *state2.get_mut(ch1).expect("validated simd channel") = m2_1;
        *section.quiet.get_mut(ch0).expect("validated simd channel") = *q0;
        *section.quiet.get_mut(ch1).expect("validated simd channel") = *q1;
    }
}

#[inline(always)]
fn run_pair_simd_slice<S: Simd, const CHANNELS: usize>(
    simd: S,
    sections: &mut [Section<CHANNELS>],
    ch0: usize,
    ch1: usize,
    left: &mut [f32],
    right: &mut [f32],
    response: Response,
) {
    let (quads, rest) = sections.as_chunks_mut::<4>();
    for chunk in quads {
        run_pair_simd_chain(simd, chunk, ch0, ch1, left, right, response);
    }
    let (pairs, rem) = rest.as_chunks_mut::<2>();
    for chunk in pairs {
        run_pair_simd_chain(simd, chunk, ch0, ch1, left, right, response);
    }
    for section in rem {
        run_pair_simd_chain(
            simd,
            std::array::from_mut(section),
            ch0,
            ch1,
            left,
            right,
            response,
        );
    }
}

pub(crate) struct Split<const CHANNELS: usize> {
    lowpass: [Section<CHANNELS>; 2],
    highpass: [Section<CHANNELS>; 2],
    allpass: Box<[Section<CHANNELS>]>,
}

impl<const CHANNELS: usize> Split<CHANNELS> {
    pub(crate) fn new(gain: f64, later: impl Iterator<Item = f64>) -> Self {
        Self {
            lowpass: std::array::from_fn(|_| Section::new(gain)),
            highpass: std::array::from_fn(|_| Section::new(gain)),
            allpass: later.map(Section::new).collect(),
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

pub(crate) fn process<
    const CHANNELS: usize,
    I: Deref<Target = [f32]>,
    P: DerefMut<Target = [f32]>,
>(
    splits: &mut [Split<CHANNELS>],
    input: &[I; CHANNELS],
    bands: &mut [[P; CHANNELS]],
    frames: usize,
) {
    dispatch!(Level::new(), simd => process_kernel(simd, splits, input, bands, frames));
}

pub(crate) fn process_scalar<
    const CHANNELS: usize,
    I: Deref<Target = [f32]>,
    P: DerefMut<Target = [f32]>,
>(
    splits: &mut [Split<CHANNELS>],
    input: &[I; CHANNELS],
    bands: &mut [[P; CHANNELS]],
    frames: usize,
) {
    let (high_band, lower) = bands.split_last_mut().expect("validated high band");
    for (channel, (input, high_plane)) in input.iter().zip(high_band.iter_mut()).enumerate() {
        let input = input.get(..frames).expect("validated scalar prefix");
        let high_plane = high_plane
            .get_mut(..frames)
            .expect("validated scalar high frames");
        high_plane.copy_from_slice(input);
        for (split, band) in splits.iter_mut().zip(lower.iter_mut()) {
            let band_plane = band
                .get_mut(channel)
                .and_then(|plane| plane.get_mut(..frames))
                .expect("validated scalar band frames");
            band_plane.copy_from_slice(high_plane);
            run_scalar_chain(&mut split.lowpass, channel, band_plane, Response::LowPass);
            run_scalar_slice(&mut split.allpass, channel, band_plane, Response::AllPass);
            run_scalar_chain(&mut split.highpass, channel, high_plane, Response::HighPass);
        }
    }
}

#[inline(always)]
fn process_kernel<
    S: Simd,
    const CHANNELS: usize,
    I: Deref<Target = [f32]>,
    P: DerefMut<Target = [f32]>,
>(
    simd: S,
    splits: &mut [Split<CHANNELS>],
    input: &[I; CHANNELS],
    bands: &mut [[P; CHANNELS]],
    frames: usize,
) {
    let (high_band, lower) = bands.split_last_mut().expect("validated high band");
    let (input_pairs, input_rem) = input.as_chunks::<2>();
    let (high_pairs, high_rem) = high_band.as_chunks_mut::<2>();
    for (pair_idx, ([in_l, in_r], [high_l, high_r])) in
        input_pairs.iter().zip(high_pairs.iter_mut()).enumerate()
    {
        let ch0 = pair_idx.saturating_mul(2);
        let ch1 = ch0.saturating_add(1);
        let in0 = in_l.get(..frames).expect("validated simd prefix");
        let in1 = in_r.get(..frames).expect("validated simd prefix");
        let high0 = high_l
            .get_mut(..frames)
            .expect("validated simd high frames");
        let high1 = high_r
            .get_mut(..frames)
            .expect("validated simd high frames");
        high0.copy_from_slice(in0);
        high1.copy_from_slice(in1);
        for (split, band) in splits.iter_mut().zip(lower.iter_mut()) {
            let (band_pairs, _) = band.as_chunks_mut::<2>();
            let [band_l, band_r] = band_pairs
                .get_mut(pair_idx)
                .expect("validated simd band pair");
            let b0 = band_l
                .get_mut(..frames)
                .expect("validated simd band frames");
            let b1 = band_r
                .get_mut(..frames)
                .expect("validated simd band frames");
            b0.copy_from_slice(high0);
            b1.copy_from_slice(high1);
            run_pair_simd_chain(
                simd,
                &mut split.lowpass,
                ch0,
                ch1,
                b0,
                b1,
                Response::LowPass,
            );
            run_pair_simd_slice(
                simd,
                &mut split.allpass,
                ch0,
                ch1,
                b0,
                b1,
                Response::AllPass,
            );
            run_pair_simd_chain(
                simd,
                &mut split.highpass,
                ch0,
                ch1,
                high0,
                high1,
                Response::HighPass,
            );
        }
    }
    let rem_base = input_pairs.len().saturating_mul(2);
    for (offset, (in_ch, high_ch)) in input_rem.iter().zip(high_rem.iter_mut()).enumerate() {
        let ch = rem_base.saturating_add(offset);
        let input = in_ch.get(..frames).expect("validated simd prefix");
        let high_plane = high_ch
            .get_mut(..frames)
            .expect("validated simd high frames");
        high_plane.copy_from_slice(input);
        for (split, band) in splits.iter_mut().zip(lower.iter_mut()) {
            let band_plane = band
                .get_mut(ch)
                .and_then(|plane| plane.get_mut(..frames))
                .expect("validated simd band frames");
            band_plane.copy_from_slice(high_plane);
            run_scalar_chain(&mut split.lowpass, ch, band_plane, Response::LowPass);
            run_scalar_slice(&mut split.allpass, ch, band_plane, Response::AllPass);
            run_scalar_chain(&mut split.highpass, ch, high_plane, Response::HighPass);
        }
    }
}

#[cfg(test)]
mod tests {
    use kithara_test_utils::kithara;
    use num_traits::ToPrimitive;

    use super::*;

    fn parity<const CHANNELS: usize>(bands: usize) {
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
                    Split::new(*gain, gains.iter().copied().skip(index.saturating_add(1)))
                })
                .collect::<Vec<Split<CHANNELS>>>()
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
                    let input: [Vec<f32>; CHANNELS] = std::array::from_fn(|channel| {
                        if frames == 8192 {
                            return vec![0.0; frames];
                        }
                        [0.0, -0.0, 1.0, -0.5, f32::MIN_POSITIVE, f32::from_bits(1)]
                            .into_iter()
                            .cycle()
                            .skip(channel)
                            .take(frames)
                            .collect()
                    });
                    let mut actual =
                        vec![
                            std::array::from_fn(|_| vec![-7.0; frames.saturating_add(1)]);
                            bands.saturating_add(1)
                        ];
                    let mut expected = actual.clone();
                    let mut scalar_output = actual.clone();
                    process(
                        &mut native,
                        &input,
                        actual.get_mut(..bands).expect("required band planes"),
                        frames,
                    );
                    dispatch!(Level::fallback(), simd => process_kernel(simd, &mut fallback, &input, expected.get_mut(..bands).expect("required band planes"), frames));
                    process_scalar(
                        &mut scalar,
                        &input,
                        scalar_output
                            .get_mut(..bands)
                            .expect("required band planes"),
                        frames,
                    );
                    for (actual, expected) in scalar_output
                        .iter()
                        .flatten()
                        .flatten()
                        .zip(expected.iter().flatten().flatten())
                    {
                        assert_eq!(
                            actual.to_bits(),
                            expected.to_bits(),
                            "scalar channels{CHANNELS} bands{bands} frames{frames}"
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
                                    .state
                                    .iter()
                                    .flatten()
                                    .zip(expected.state.iter().flatten())
                                {
                                    assert_eq!(
                                        actual.to_bits(),
                                        expected.to_bits(),
                                        "carried channels{CHANNELS} bands{bands} frames{frames}"
                                    );
                                }
                            }
                        }
                    }
                    for (actual, expected) in actual
                        .iter()
                        .flatten()
                        .flatten()
                        .zip(expected.iter().flatten().flatten())
                    {
                        assert_eq!(
                            actual.to_bits(),
                            expected.to_bits(),
                            "channels{CHANNELS} bands{bands} frames{frames}"
                        );
                    }
                }
            }
        }
    }

    #[kithara::test(timeout(Long))]
    fn scalar_simd_and_fallback_crossovers_keep_exact_state_across_partitions_and_retunes() {
        for bands in [1, 3, 10] {
            parity::<1>(bands);
            parity::<2>(bands);
            parity::<3>(bands);
            parity::<6>(bands);
        }
    }
}
