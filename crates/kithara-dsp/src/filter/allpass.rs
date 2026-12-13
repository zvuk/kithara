use std::{
    num::NonZeroU32,
    ops::{DerefMut, Range},
};

use fearless_simd::Simd;

use super::{FilterError, SVF_CHUNK_FRAMES, SvfDesign, svf::PlaneSlices};
use crate::{
    backend::{
        self,
        allpass::{cascade_pair, cascade_pair_scalar},
        route::{route, table},
    },
    consts,
};

/// `STAGES` normalized first-order all-pass sections in series per channel,
/// with the previous output fed back into the input.
///
/// One gain `g = tan(π·fc/fs)` per channel and frame drives every stage on
/// that channel, with `a = (1−g)/(1+g)` and `b = 2·√g/(1+g)`. A stage maps
/// input `x` and state `s` to `y = b·s − a·x` and `s' = b·x + a·s`, the
/// transfer `(z⁻¹ − a)/(1 − a·z⁻¹)`; since `a² + b² = 1` it keeps
/// `x² + s² = y² + s'²`, so moving the cutoff on any frame never adds energy.
/// The cascade input is the sample plus `feedback` times the previous output,
/// `|feedback| < 1`.
///
/// State is `f64`, held inline and processed in channel pairs; gains are
/// prepared per chunk on the stack, so nothing allocates. After a frame whose
/// input is zero on every channel, a cascade whose summed squared states and
/// previous output stay at or below `1e-12` on every channel clears its
/// history; from a cleared history silent frames are skipped and write zero.
#[derive(Debug)]
pub struct AllPassCascade<const CHANNELS: usize, const STAGES: usize> {
    state: [[f64; CHANNELS]; STAGES],
    memory: [f64; CHANNELS],
    reset_state: bool,
}

impl<const CHANNELS: usize, const STAGES: usize> Default for AllPassCascade<CHANNELS, STAGES> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const CHANNELS: usize, const STAGES: usize> AllPassCascade<CHANNELS, STAGES> {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            state: [[0.0; CHANNELS]; STAGES],
            memory: [0.0; CHANNELS],
            reset_state: true,
        }
    }

    /// Whether construction, reset or a silent residual left no history.
    #[must_use]
    pub fn is_reset(&self) -> bool {
        self.reset_state
    }

    /// Clears the history without allocating.
    pub fn reset(&mut self) {
        self.state.fill([0.0; CHANNELS]);
        self.memory.fill(0.0);
        self.reset_state = true;
    }

    /// Filters `range` of every plane in place with one cutoff in Hz per frame
    /// and channel.
    ///
    /// # Errors
    /// [`FilterError::Shape`] when the plane count differs from the channel
    /// count, a plane does not cover `range` or a cutoff slice has another
    /// length; [`FilterError::Parameters`] when a cutoff is not positive or
    /// reaches the Nyquist frequency of `rate`, or `feedback` is not finite
    /// with magnitude below one. A refused call changes no sample and no state.
    pub fn process<P: DerefMut<Target = [f32]>>(
        &mut self,
        planes: &mut [P],
        range: Range<usize>,
        cutoffs: [&[f64]; CHANNELS],
        rate: NonZeroU32,
        feedback: f64,
    ) -> Result<(), FilterError> {
        route!(table::allpass_cascade_pair => (self, planes, range, cutoffs, (rate, feedback)))
    }

    pub(crate) fn process_scalar<P: DerefMut<Target = [f32]>>(
        cascade: &mut Self,
        planes: &mut [P],
        range: Range<usize>,
        cutoffs: [&[f64]; CHANNELS],
        (rate, feedback): (NonZeroU32, f64),
    ) -> Result<(), FilterError> {
        cascade.run(
            planes,
            range,
            cutoffs,
            (rate, feedback),
            |samples, stages, memory, gains| {
                cascade_pair_scalar(samples, stages, memory, gains, feedback);
            },
        )
    }

    pub(crate) fn process_simd<S: Simd, P: DerefMut<Target = [f32]>>(
        simd: S,
        cascade: &mut Self,
        planes: &mut [P],
        range: Range<usize>,
        cutoffs: [&[f64]; CHANNELS],
        (rate, feedback): (NonZeroU32, f64),
    ) -> Result<(), FilterError> {
        cascade.run(
            planes,
            range,
            cutoffs,
            (rate, feedback),
            |samples, stages, memory, gains| {
                cascade_pair(simd, samples, stages, memory, gains, feedback);
            },
        )
    }

    fn run<P: DerefMut<Target = [f32]>>(
        &mut self,
        planes: &mut [P],
        range: Range<usize>,
        cutoffs: [&[f64]; CHANNELS],
        (rate, feedback): (NonZeroU32, f64),
        mut step: impl FnMut(&mut [Option<&mut f32>], [&mut [f64]; STAGES], &mut [f64], &[f64]),
    ) -> Result<(), FilterError> {
        let passes = range.len().div_ceil(SVF_CHUNK_FRAMES);
        let mut ranges = prepare(planes, range, &cutoffs, rate, feedback)?;
        let rate = f64::from(rate.get());
        let mut gains = [[0.0; SVF_CHUNK_FRAMES]; CHANNELS];
        let mut planes = ranges.each_mut().map(|range| {
            range
                .as_deref_mut()
                .unwrap_or_default()
                .chunks_mut(SVF_CHUNK_FRAMES)
        });
        let mut chunks = cutoffs.map(|cutoffs| cutoffs.chunks(SVF_CHUNK_FRAMES));
        for _ in 0..passes {
            let mut frames = 0;
            for (chunk, gains) in chunks.iter_mut().zip(&mut gains) {
                let chunk = chunk.next().unwrap_or_default();
                backend::svf_gains(chunk, rate, gains);
                frames = chunk.len();
            }
            let mut samples = planes
                .each_mut()
                .map(|plane| plane.next().unwrap_or_default().iter_mut());
            for frame in 0..frames {
                let mut frame_samples = samples.each_mut().map(Iterator::next);
                let frame_gains = gains
                    .each_ref()
                    .map(|gains| gains.get(frame).copied().unwrap_or(0.0));
                self.step_frame(&mut frame_samples, &frame_gains, &mut step);
            }
        }
        Ok(())
    }

    #[inline(always)]
    fn step_frame(
        &mut self,
        samples: &mut [Option<&mut f32>; CHANNELS],
        gains: &[f64; CHANNELS],
        step: &mut impl FnMut(&mut [Option<&mut f32>], [&mut [f64]; STAGES], &mut [f64], &[f64]),
    ) {
        let silent = samples
            .iter()
            .all(|sample| sample.as_deref().is_none_or(|sample| *sample == 0.0));
        if self.reset_state && silent {
            for sample in samples.iter_mut().flatten() {
                **sample = 0.0;
            }
            return;
        }
        let mut stages = self.state.each_mut().map(|stage| stage.chunks_mut(2));
        for ((samples, memory), gains) in samples
            .chunks_mut(2)
            .zip(self.memory.chunks_mut(2))
            .zip(gains.chunks(2))
        {
            let pair = stages
                .each_mut()
                .map(|stage| stage.next().unwrap_or_default());
            step(samples, pair, memory, gains);
        }
        self.reset_state = false;
        if silent && self.residual_is_silent() {
            self.reset();
        }
    }

    fn residual_is_silent(&self) -> bool {
        self.memory.iter().enumerate().all(|(channel, previous)| {
            let stored: f64 = self
                .state
                .iter()
                .filter_map(|stage| stage.get(channel))
                .map(|state| state * state)
                .sum();
            stored + previous * previous <= consts::ALLPASS_RESIDUAL_ENERGY
        })
    }
}

fn prepare<'a, const CHANNELS: usize, P: DerefMut<Target = [f32]>>(
    planes: &'a mut [P],
    range: Range<usize>,
    cutoffs: &[&[f64]; CHANNELS],
    rate: NonZeroU32,
    feedback: f64,
) -> Result<PlaneSlices<'a, CHANNELS>, FilterError> {
    if planes.len() != CHANNELS
        || cutoffs.iter().any(|cutoffs| cutoffs.len() != range.len())
        || planes
            .iter()
            .any(|plane| plane.get(range.clone()).is_none())
    {
        return Err(FilterError::Shape);
    }
    let maximum = SvfDesign::max_cutoff(rate);
    if !(feedback.is_finite() && feedback.abs() < 1.0)
        || !cutoffs
            .iter()
            .flat_map(|cutoffs| cutoffs.iter())
            .all(|cutoff| *cutoff > 0.0 && *cutoff <= maximum)
    {
        return Err(FilterError::Parameters);
    }
    let mut iter = planes.iter_mut();
    Ok(std::array::from_fn(|_| {
        iter.next().and_then(|plane| plane.get_mut(range.clone()))
    }))
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU32;

    use kithara_test_utils::kithara;
    use num_traits::ToPrimitive;

    use super::{AllPassCascade, FilterError};
    use crate::{
        backend::{route::table, svf_gains},
        consts,
    };

    const STAGES: usize = 6;
    const FRAMES: usize = 1_100;
    const RATE: f64 = 48_000.0;

    /// Independent per-channel recurrence over the shared gain kernel, with the
    /// silent-residual law applied after each silent frame.
    struct Oracle<const CHANNELS: usize> {
        state: [[f64; STAGES]; CHANNELS],
        memory: [f64; CHANNELS],
        reset: bool,
    }

    impl<const CHANNELS: usize> Oracle<CHANNELS> {
        fn new() -> Self {
            Self {
                state: [[0.0; STAGES]; CHANNELS],
                memory: [0.0; CHANNELS],
                reset: true,
            }
        }

        fn frame(&mut self, samples: &mut [f32; CHANNELS], gains: [f64; CHANNELS], feedback: f64) {
            let silent = samples.iter().all(|sample| *sample == 0.0);
            if self.reset && silent {
                *samples = [0.0; CHANNELS];
                return;
            }
            for (((sample, state), memory), g) in samples
                .iter_mut()
                .zip(&mut self.state)
                .zip(&mut self.memory)
                .zip(gains)
            {
                let (a, b) = ((1.0 - g) / (1.0 + g), 2.0 * g.sqrt() / (1.0 + g));
                let mut x = f64::from(*sample) + feedback * *memory;
                for s in state {
                    let y = b * *s - a * x;
                    *s = b * x + a * *s;
                    x = y;
                }
                *memory = x;
                *sample = x.to_f32().unwrap_or(f32::NAN);
            }
            self.reset = false;
            let quiet = self.state.iter().zip(&self.memory).all(|(state, memory)| {
                state.iter().map(|s| s * s).sum::<f64>() + memory * memory
                    <= consts::ALLPASS_RESIDUAL_ENERGY
            });
            if silent && quiet {
                *self = Self::new();
            }
        }
    }

    fn input<const CHANNELS: usize>() -> [Vec<f32>; CHANNELS] {
        std::array::from_fn(|channel| {
            [0.75, -0.25, 1e-10, 0.0, -1.0, 0.5]
                .into_iter()
                .cycle()
                .skip(channel)
                .take(FRAMES)
                .enumerate()
                .map(|(frame, sample)| {
                    if (300..700).contains(&frame) {
                        0.0
                    } else {
                        sample
                    }
                })
                .collect()
        })
    }

    fn cutoffs<const CHANNELS: usize>() -> [Vec<f64>; CHANNELS] {
        std::array::from_fn(|channel| {
            [1e-3, 20.0, 1_000.0, 0.45 * RATE, (RATE / 2.0).next_down()]
                .into_iter()
                .cycle()
                .skip(channel)
                .take(FRAMES)
                .collect()
        })
    }

    fn expected<const CHANNELS: usize>(feedback: f64) -> ([Vec<f32>; CHANNELS], Oracle<CHANNELS>) {
        let cutoffs = cutoffs::<CHANNELS>();
        let gains = cutoffs.each_ref().map(|cutoffs| {
            let mut gains = vec![0.0; FRAMES];
            svf_gains(cutoffs, RATE, &mut gains);
            gains
        });
        let mut planes = input::<CHANNELS>();
        let mut oracle = Oracle::new();
        for frame in 0..FRAMES {
            let sample = |plane: &Vec<f32>| *plane.get(frame).expect("fixture frame");
            let mut samples = planes.each_ref().map(sample);
            let frame_gains = gains
                .each_ref()
                .map(|gains| *gains.get(frame).expect("fixture frame"));
            oracle.frame(&mut samples, frame_gains, feedback);
            for (plane, value) in planes.iter_mut().zip(samples) {
                *plane.get_mut(frame).expect("fixture frame") = value;
            }
        }
        (planes, oracle)
    }

    fn assert_matches<const CHANNELS: usize>(
        cascade: &AllPassCascade<CHANNELS, STAGES>,
        planes: &[Vec<f32>],
        (expected, oracle): &([Vec<f32>; CHANNELS], Oracle<CHANNELS>),
        name: &str,
    ) {
        for (actual, expected) in planes.iter().flatten().zip(expected.iter().flatten()) {
            assert_eq!(actual.to_bits(), expected.to_bits(), "{name}");
        }
        for (stage, states) in cascade.state.iter().enumerate() {
            for (actual, expected) in states.iter().zip(&oracle.state) {
                let expected = expected.get(stage).expect("oracle stage");
                assert_eq!(actual.to_bits(), expected.to_bits(), "{name}");
            }
        }
        for (actual, expected) in cascade.memory.iter().zip(&oracle.memory) {
            assert_eq!(actual.to_bits(), expected.to_bits(), "{name}");
        }
        assert_eq!(cascade.is_reset(), oracle.reset, "{name}");
    }

    #[kithara::test]
    #[case(0.0)]
    #[case(0.85)]
    fn every_routed_form_keeps_the_scalar_order_state_and_retirement(#[case] feedback: f64) {
        let rate = NonZeroU32::new(48_000).expect("rate");
        let want = expected::<2>(feedback);
        let [left_cut, right_cut] = cutoffs::<2>();
        for (name, run) in table::allpass_cascade_pair::routes() {
            let mut cascade = AllPassCascade::<2, STAGES>::new();
            let [mut left, mut right] = input::<2>();
            for range in [0..1, 1..257, 257..300, 300..FRAMES] {
                let cuts = [&left_cut, &right_cut].map(|cut| cut.get(range.clone()).expect("cut"));
                run(
                    &mut cascade,
                    &mut [left.as_mut_slice(), right.as_mut_slice()],
                    range,
                    cuts,
                    (rate, feedback),
                )
                .expect("routed cascade");
            }
            assert_matches(&cascade, &[left, right], &want, name);
        }

        let want = expected::<3>(feedback);
        let cuts = cutoffs::<3>();
        let mut planes = input::<3>();
        let mut cascade = AllPassCascade::<3, STAGES>::new();
        cascade
            .process(
                &mut planes,
                0..FRAMES,
                cuts.each_ref().map(Vec::as_slice),
                rate,
                feedback,
            )
            .expect("three channels");
        assert_matches(&cascade, &planes, &want, "three channels");
    }

    fn impulse(frames: usize) -> Vec<f32> {
        let mut plane = vec![0.0_f32; frames];
        if let Some(first) = plane.first_mut() {
            *first = 1.0;
        }
        plane
    }

    #[kithara::test]
    fn moving_cutoffs_never_add_energy_and_a_silent_residual_clears() {
        let rate = NonZeroU32::new(48_000).expect("rate");
        let mut plane = impulse(4_096);
        let cutoffs: Vec<f64> = [12_000.0, 1e-3, 23_999.0, 50.0, 7_639.4]
            .into_iter()
            .cycle()
            .take(plane.len())
            .collect();
        AllPassCascade::<1, STAGES>::new()
            .process(&mut [plane.as_mut_slice()], 0..4_096, [&cutoffs], rate, 0.0)
            .expect("valid sweep");
        let emitted: f64 = plane.iter().map(|y| f64::from(*y).powi(2)).sum();
        assert!(emitted <= 1.0 + 1e-6, "emitted {emitted}");

        let mut quiet = AllPassCascade::<1, STAGES>::new();
        let mut plane = impulse(2_048);
        let fast = vec![0.45 * RATE; plane.len()];
        quiet
            .process(&mut [plane.as_mut_slice()], 0..2_048, [&fast], rate, 0.5)
            .expect("valid cascade");
        assert!(quiet.is_reset());
        let last = plane.iter().rev().find(|y| y.to_bits() != 0).expect("tail");
        assert!(last.abs() <= 1e-6);
        assert!(plane.iter().rev().take(48).all(|y| y.to_bits() == 0));

        let mut refused = AllPassCascade::<1, STAGES>::new();
        let mut plane = vec![0.5_f32; 4];
        for (cutoffs, feedback) in [([24_000.0; 4], 0.0), ([1_000.0; 4], 1.0), ([0.0; 4], 0.0)] {
            assert!(matches!(
                refused.process(
                    &mut [plane.as_mut_slice()],
                    0..4,
                    [&cutoffs],
                    rate,
                    feedback
                ),
                Err(FilterError::Parameters)
            ));
        }
        assert!(matches!(
            refused.process(
                &mut [plane.as_mut_slice()],
                0..4,
                [&[1_000.0; 3]],
                rate,
                0.0
            ),
            Err(FilterError::Shape)
        ));
        assert!(plane.iter().all(|y| *y == 0.5) && refused.is_reset());
    }
}
