use std::{
    num::NonZeroU32,
    ops::{DerefMut, Range},
};

use fearless_simd::prelude::*;
use num_traits::ToPrimitive;

use super::FilterError;
use crate::{
    backend::{
        self,
        route::{route, table},
        svf::{Tap, step_pair, step_pair_scalar},
    },
    consts,
};

pub(in crate::filter) type PlaneSlices<'a, const CHANNELS: usize> =
    [Option<&'a mut [f32]>; CHANNELS];

/// Frames one [`StateVariableFilter::process`] pass computes cutoff gains for;
/// callers that build per-frame cutoffs size their stack scratch to it.
pub const SVF_CHUNK_FRAMES: usize = 256;

/// The output a [`StateVariableFilter`] writes from its shared state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Response {
    LowPass,
    HighPass,
    AllPass,
}

/// A checked design for a fixed-cutoff state-variable filter: an LP, HP or
/// all-pass, or a band raised by [`SvfBand::raised`].
#[derive(Clone, Copy, Debug)]
pub struct SvfDesign {
    tap: Tap,
    coefficients: [f64; 3],
    damping: f64,
    gain: f64,
}

impl SvfDesign {
    /// Prepares the cutoff once, without allocating or carrying filter state.
    /// # Errors
    /// [`FilterError::Parameters`] for a nonpositive/nonfinite Q, an
    /// unrepresentable damping, or a cutoff outside `(0, rate / 2)`.
    pub fn new(
        rate: NonZeroU32,
        cutoff: f64,
        q: f64,
        response: Response,
    ) -> Result<Self, FilterError> {
        let (gain, damping) = Self::tune(rate, cutoff, q)?;
        Ok(Self::with(gain, damping, Tap::Response(response)))
    }

    /// Largest cutoff accepted by [`Self::new`] at `rate`, in Hz.
    #[must_use]
    pub fn max_cutoff(rate: NonZeroU32) -> f64 {
        (f64::from(rate.get()) / 2.0).next_down()
    }

    fn tune(rate: NonZeroU32, cutoff: f64, q: f64) -> Result<(f64, f64), FilterError> {
        let damping = q.recip();
        if !(q.is_finite()
            && q > 0.0
            && damping.is_finite()
            && cutoff > 0.0
            && cutoff <= Self::max_cutoff(rate))
        {
            return Err(FilterError::Parameters);
        }
        let mut gain = [0.0];
        backend::svf_gains(&[cutoff], f64::from(rate.get()), &mut gain);
        let [gain] = gain;
        Ok((gain, damping))
    }

    fn with(gain: f64, damping: f64, tap: Tap) -> Self {
        Self {
            tap,
            damping,
            gain,
            coefficients: coefficients(gain, damping),
        }
    }
}

/// The part of the spectrum that a [`SvfBand`] raises or cuts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BandShape {
    /// Raises its centre by the whole gain.
    Bell,
    /// Raises everything below its corner, and the corner by half the gain in dB.
    LowShelf,
    /// Raises everything above its corner, and the corner by half the gain in dB.
    HighShelf,
}

/// A bell or shelf checked and prewarped at one rate, before its gain.
#[derive(Clone, Copy, Debug)]
pub struct SvfBand {
    shape: BandShape,
    damping: f64,
    gain: f64,
}

impl SvfBand {
    /// Checks and prewarps the band once.
    ///
    /// # Errors
    /// As [`SvfDesign::new`].
    pub fn new(
        rate: NonZeroU32,
        centre: f64,
        q: f64,
        shape: BandShape,
    ) -> Result<Self, FilterError> {
        let (gain, damping) = SvfDesign::tune(rate, centre, q)?;
        Ok(Self {
            shape,
            damping,
            gain,
        })
    }

    /// Builds the design that raises the band by `gain` in dB.
    /// At 0 dB it passes the signal, and nonzero gains match the RBJ cookbook.
    ///
    /// # Errors
    /// [`FilterError::Parameters`] if `gain` is non-finite, its linear amplitude
    /// lies outside `[f32::MIN_POSITIVE, f32::MAX]`, or the design overflows `f64`.
    pub fn raised(&self, gain: f64) -> Result<SvfDesign, FilterError> {
        if !gain.is_finite() {
            return Err(FilterError::Parameters);
        }
        let Self { damping, .. } = *self;
        let quarter = (gain * consts::QUARTER_NEPERS_PER_DB).exp();
        let root = quarter * quarter;
        let scale = root * root;
        if !(f64::from(f32::MIN_POSITIVE)..=f64::from(f32::MAX)).contains(&scale) {
            return Err(FilterError::Parameters);
        }
        let excess = scale - 1.0;
        let (gain, damping, mix) = match self.shape {
            BandShape::Bell => {
                let damping = damping / root;
                (self.gain, damping, [1.0, damping * excess, 0.0])
            }
            BandShape::LowShelf => {
                let mix = [1.0, damping * (root - 1.0), excess];
                (self.gain / quarter, damping, mix)
            }
            BandShape::HighShelf => {
                let mix = [1.0 + excess, damping * (1.0 - root) * root, -excess];
                (self.gain * quarter, damping, mix)
            }
        };
        let design = SvfDesign::with(gain, damping, Tap::Mix(mix));
        if !(gain.is_finite()
            && (self.gain == 0.0 || gain > 0.0)
            && damping.is_finite()
            && damping > 0.0
            && design.coefficients[0] > 0.0
            && design.coefficients.into_iter().all(f64::is_finite)
            && mix.into_iter().all(f64::is_finite))
        {
            return Err(FilterError::Parameters);
        }
        Ok(design)
    }
}

/// Frames for unit amplitude at the largest pole radius to reach `floor` in `(0, 1)`.
/// The geometric count excludes pole multiplicity and impulse-response scale.
/// Returns at least one frame and saturates at `usize::MAX`.
#[must_use]
pub fn decay_frames(design: SvfDesign, floor: f64) -> usize {
    let SvfDesign { gain, damping, .. } = design;
    let log_radius = if damping < 2.0 {
        0.5 * (-2.0 * damping * gain / (1.0 + gain * (gain + damping))).ln_1p()
    } else {
        let pole = (damping + (damping * damping - 4.0).sqrt()) * 0.5;
        [gain * pole, gain / pole]
            .into_iter()
            .map(|value| {
                let loss = if value <= 1.0 {
                    2.0 * value / (1.0 + value)
                } else {
                    2.0 / (1.0 + value)
                };
                (-loss).ln_1p()
            })
            .fold(f64::NEG_INFINITY, f64::max)
    };
    (floor.ln() / log_radius)
        .ceil()
        .to_usize()
        .map_or(usize::MAX, |frames| frames.max(1))
}

pub(crate) fn coefficients(gain: f64, damping: f64) -> [f64; 3] {
    let a1 = (1.0 + gain * (gain + damping)).recip();
    let a2 = gain * a1;
    [a1, a2, gain * a2]
}

/// Second-order TPT state-variable filter applied in place to channel planes.
/// Trapezoidal integrators carry `g = tan(pi*fc/fs)`; `k = 1/Q` damps
/// band-pass feedback. Each frame solves `y = (I - g*A)^-1*(s + g*b*x)` for
/// `A = [[-k, -1], [1, 0]]` and stores `s' = 2*y - s`. Since `A + A^T <= 0`,
/// state never grows for `g >= 0`, `k >= 0`, and `g` can change per frame.
/// Inline `f64` planes run in pairs using Accelerate or SIMD with no
/// allocations. Every response matches RBJ at fixed `g`, `k`; two frames <=
/// `1e-9` reset state.
pub struct StateVariableFilter<const CHANNELS: usize> {
    state: [[f64; CHANNELS]; 2],
    quiet: usize,
    reset_state: bool,
}

impl<const CHANNELS: usize> Default for StateVariableFilter<CHANNELS> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const CHANNELS: usize> StateVariableFilter<CHANNELS> {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            state: [[0.0; CHANNELS]; 2],
            quiet: 0,
            reset_state: true,
        }
    }

    fn clear(&mut self) {
        self.state.fill([0.0; CHANNELS]);
        self.reset_state = true;
    }

    fn count(&mut self, frame_quiet: bool) {
        self.quiet = if frame_quiet {
            self.quiet.saturating_add(1).min(consts::SECTION_MEMORY)
        } else {
            0
        };
        if self.quiet == consts::SECTION_MEMORY {
            self.clear();
        }
    }

    #[inline(always)]
    fn frame_samples<S: Simd>(
        &mut self,
        simd: S,
        samples: &mut [Option<&mut f32>],
        coefficients: impl FnOnce() -> [f64; 3],
        damping: f64,
        tap: Tap,
    ) {
        self.step_frame(
            samples,
            coefficients,
            |samples, memory1, memory2, coeffs| {
                step_pair(simd, samples, memory1, memory2, coeffs, damping, tap)
            },
        );
    }

    #[inline(always)]
    fn frame_samples_scalar(
        &mut self,
        samples: &mut [Option<&mut f32>],
        coefficients: impl FnOnce() -> [f64; 3],
        damping: f64,
        tap: Tap,
    ) {
        self.step_frame(
            samples,
            coefficients,
            |samples, memory1, memory2, coeffs| {
                step_pair_scalar(samples, memory1, memory2, coeffs, damping, tap)
            },
        );
    }

    /// Whether construction, reset or quiet retirement left no residual history.
    #[must_use]
    pub fn is_reset(&self) -> bool {
        self.reset_state
    }

    pub(in crate::filter) fn prepare_fixed<P: DerefMut<Target = [f32]>>(
        planes: &mut [P],
        range: Range<usize>,
    ) -> Result<PlaneSlices<'_, CHANNELS>, FilterError> {
        if planes.len() != CHANNELS
            || planes
                .iter()
                .any(|plane| plane.get(range.clone()).is_none())
        {
            return Err(FilterError::Shape);
        }
        let mut iter = planes.iter_mut();
        let ranges: [Option<&mut [f32]>; CHANNELS] =
            std::array::from_fn(|_| iter.next().and_then(|plane| plane.get_mut(range.clone())));
        if ranges.iter().any(Option::is_none) {
            return Err(FilterError::Shape);
        }
        Ok(ranges)
    }

    pub(in crate::filter) fn prepare_variable<'a, P: DerefMut<Target = [f32]>>(
        planes: &'a mut [P],
        range: Range<usize>,
        cutoffs: &[f64],
        rate: NonZeroU32,
        q: f64,
    ) -> Result<(PlaneSlices<'a, CHANNELS>, f64, f64), FilterError> {
        if cutoffs.len() != range.len() {
            return Err(FilterError::Shape);
        }
        let ranges = Self::prepare_fixed(planes, range)?;
        let maximum = SvfDesign::max_cutoff(rate);
        let rate = f64::from(rate.get());
        if !(q.is_finite() && q > 0.0)
            || !cutoffs
                .iter()
                .all(|cutoff| *cutoff > 0.0 && *cutoff <= maximum)
        {
            return Err(FilterError::Parameters);
        }
        Ok((ranges, rate, q.recip()))
    }

    /// Filters `range` of every plane in place with one cutoff in Hz per frame.
    /// # Errors
    /// [`FilterError::Shape`] if plane count mismatches, a plane misses
    /// `range`, or `cutoffs` length mismatches. [`FilterError::Parameters`] if
    /// `q` is non-positive or non-finite, or a cutoff is non-positive or >=
    /// Nyquist. Refused calls change nothing.
    pub fn process<P: DerefMut<Target = [f32]>>(
        &mut self,
        planes: &mut [P],
        range: Range<usize>,
        cutoffs: &[f64],
        rate: NonZeroU32,
        q: f64,
        response: Response,
    ) -> Result<(), FilterError> {
        route!(table::svf_process => (self, planes, range, cutoffs, (rate, q, response)))
    }

    /// Runs one prepared design, preserving the same state and quiet law.
    /// # Errors
    /// [`FilterError::Shape`] if plane count or range coverage differs from the prepared shape.
    pub fn process_fixed<P: DerefMut<Target = [f32]>>(
        &mut self,
        planes: &mut [P],
        range: Range<usize>,
        design: &SvfDesign,
    ) -> Result<(), FilterError> {
        route!(table::svf_fixed => (self, planes, range, design))
    }

    pub(crate) fn process_fixed_scalar<P: DerefMut<Target = [f32]>>(
        filter: &mut Self,
        planes: &mut [P],
        range: Range<usize>,
        design: &SvfDesign,
    ) -> Result<(), FilterError> {
        Self::process_fixed_loop(filter, planes, range, |filter, samples| {
            filter.frame_samples_scalar(
                samples,
                || design.coefficients,
                design.damping,
                design.tap,
            );
        })
    }

    pub(crate) fn process_fixed_simd<S: Simd, P: DerefMut<Target = [f32]>>(
        simd: S,
        filter: &mut Self,
        planes: &mut [P],
        range: Range<usize>,
        design: &SvfDesign,
    ) -> Result<(), FilterError> {
        simd.vectorize(
            #[inline(always)]
            || {
                Self::process_fixed_loop(filter, planes, range, |filter, samples| {
                    filter.frame_samples(
                        simd,
                        samples,
                        || design.coefficients,
                        design.damping,
                        design.tap,
                    );
                })
            },
        )
    }

    #[inline(always)]
    fn process_fixed_loop<P, Frame>(
        filter: &mut Self,
        planes: &mut [P],
        range: Range<usize>,
        mut frame: Frame,
    ) -> Result<(), FilterError>
    where
        P: DerefMut<Target = [f32]>,
        Frame: FnMut(&mut Self, &mut [Option<&mut f32>]),
    {
        let mut ranges = Self::prepare_fixed(planes, range.clone())?;
        let mut frames = ranges
            .each_mut()
            .map(|range| range.as_deref_mut().unwrap_or_default().iter_mut());
        for _ in range {
            let mut samples = frames.each_mut().map(Iterator::next);
            frame(filter, &mut samples);
        }
        Ok(())
    }

    pub(crate) fn process_scalar<P: DerefMut<Target = [f32]>>(
        filter: &mut Self,
        planes: &mut [P],
        range: Range<usize>,
        cutoffs: &[f64],
        (rate, q, response): (NonZeroU32, f64, Response),
    ) -> Result<(), FilterError> {
        Self::process_variable_chunks(
            planes,
            (range, cutoffs),
            (rate, q),
            |samples, gain, damping| {
                filter.frame_samples_scalar(
                    samples,
                    || coefficients(gain, damping),
                    damping,
                    Tap::Response(response),
                );
            },
        )
    }

    pub(crate) fn process_simd<S: Simd, P: DerefMut<Target = [f32]>>(
        simd: S,
        filter: &mut Self,
        planes: &mut [P],
        range: Range<usize>,
        cutoffs: &[f64],
        (rate, q, response): (NonZeroU32, f64, Response),
    ) -> Result<(), FilterError> {
        simd.vectorize(
            #[inline(always)]
            || {
                Self::process_variable_chunks(
                    planes,
                    (range, cutoffs),
                    (rate, q),
                    |samples, gain, damping| {
                        filter.frame_samples(
                            simd,
                            samples,
                            || coefficients(gain, damping),
                            damping,
                            Tap::Response(response),
                        );
                    },
                )
            },
        )
    }

    #[inline(always)]
    fn process_variable_chunks<P, F>(
        planes: &mut [P],
        (range, cutoffs): (Range<usize>, &[f64]),
        (rate, q): (NonZeroU32, f64),
        mut process_frame: F,
    ) -> Result<(), FilterError>
    where
        P: DerefMut<Target = [f32]>,
        F: FnMut(&mut [Option<&mut f32>; CHANNELS], f64, f64),
    {
        let (mut ranges, rate, damping) = Self::prepare_variable(planes, range, cutoffs, rate, q)?;
        let mut gains = [0.0; SVF_CHUNK_FRAMES];
        let mut planes = ranges.each_mut().map(|range| {
            range
                .as_deref_mut()
                .unwrap_or_default()
                .chunks_mut(SVF_CHUNK_FRAMES)
        });
        for chunk in cutoffs.chunks(SVF_CHUNK_FRAMES) {
            backend::svf_gains(chunk, rate, &mut gains);
            let mut frames = planes
                .each_mut()
                .map(|plane| plane.next().unwrap_or_default().iter_mut());
            for gain in gains.iter().take(chunk.len()) {
                let mut samples = frames.each_mut().map(Iterator::next);
                process_frame(&mut samples, *gain, damping);
            }
        }
        Ok(())
    }

    /// Clears the state without allocating.
    pub fn reset(&mut self) {
        self.quiet = 0;
        self.clear();
    }

    #[inline(always)]
    fn step_frame(
        &mut self,
        samples: &mut [Option<&mut f32>],
        coefficients: impl FnOnce() -> [f64; 3],
        mut step: impl FnMut(&mut [Option<&mut f32>], &mut [f64], &mut [f64], [f64; 3]) -> bool,
    ) {
        if self.reset_state
            && samples
                .iter()
                .all(|sample| sample.as_deref().is_none_or(|sample| sample.to_bits() == 0))
        {
            self.count(true);
            return;
        }
        let coeffs = coefficients();
        let mut frame_quiet = true;
        let [memory1, memory2] = &mut self.state;
        for ((samples, memory1), memory2) in samples
            .chunks_mut(2)
            .zip(memory1.chunks_mut(2))
            .zip(memory2.chunks_mut(2))
        {
            frame_quiet &= step(samples, memory1, memory2, coeffs);
        }
        self.reset_state = false;
        self.count(frame_quiet);
    }
}

#[cfg(test)]
mod tests {
    use std::{f64::consts::FRAC_1_SQRT_2, num::NonZeroU32, ops::DerefMut};

    use fearless_simd::{Level, Simd, dispatch};
    use kithara_test_utils::kithara;
    use num_traits::ToPrimitive;

    use super::{BandShape, FilterError, Response, StateVariableFilter, SvfBand, SvfDesign, Tap};
    use crate::consts;

    #[kithara::test]
    fn state_variable_design_ceiling_is_the_last_strict_cutoff() {
        for rate in [1, 8000, 32_000, 48_000, 768_000, u32::MAX] {
            let rate = NonZeroU32::new(rate).expect("rate");
            let maximum = SvfDesign::max_cutoff(rate);
            assert_eq!(maximum.next_up(), f64::from(rate.get()) / 2.0);
            assert!(SvfDesign::new(rate, maximum, FRAC_1_SQRT_2, Response::HighPass).is_ok());
            for cutoff in [maximum.next_up(), f64::INFINITY, f64::NAN] {
                assert!(matches!(
                    SvfDesign::new(rate, cutoff, FRAC_1_SQRT_2, Response::HighPass),
                    Err(FilterError::Parameters)
                ));
            }
        }
    }

    #[kithara::test]
    fn state_variable_design_has_no_holes_below_nyquist() {
        const STEPS: u32 = 65_536;
        for rate in [
            384_000, 768_000, 352_800, 705_600, 44_100, 48_000, 96_000, 192_000, 8_000, 326_461,
            326_462,
        ] {
            let rate = NonZeroU32::new(rate).expect("host rate");
            for step in 0..=STEPS {
                let cutoff = (20.0 * 1000.0_f64.powf(f64::from(step) / f64::from(STEPS)))
                    .to_f32()
                    .expect("cutoff fits f32");
                if f64::from(cutoff) < f64::from(rate.get()) / 2.0 {
                    assert!(
                        SvfDesign::new(rate, f64::from(cutoff), FRAC_1_SQRT_2, Response::HighPass)
                            .is_ok(),
                        "cutoff {cutoff} below Nyquist at {rate}"
                    );
                }
            }
        }
    }

    trait Frame {
        fn frame<S: Simd, P: DerefMut<Target = [f32]>>(
            &mut self,
            simd: S,
            planes: &mut [P],
            frame: usize,
            gain: f64,
            damping: f64,
            response: Response,
        );
    }

    impl<const CHANNELS: usize> Frame for StateVariableFilter<CHANNELS> {
        fn frame<S: Simd, P: DerefMut<Target = [f32]>>(
            &mut self,
            simd: S,
            planes: &mut [P],
            frame: usize,
            gain: f64,
            damping: f64,
            response: Response,
        ) {
            let mut planes = planes.iter_mut();
            let mut samples: [Option<&mut f32>; CHANNELS] =
                std::array::from_fn(|_| planes.next().and_then(|plane| plane.get_mut(frame)));
            self.frame_samples(
                simd,
                &mut samples,
                || super::coefficients(gain, damping),
                damping,
                Tap::Response(response),
            );
        }
    }

    struct Scalar<const CHANNELS: usize> {
        state: [[f64; 2]; CHANNELS],
        quiet: usize,
        reset: bool,
    }

    impl<const CHANNELS: usize> Scalar<CHANNELS> {
        fn frame(
            &mut self,
            planes: &mut [Vec<f32>],
            frame: usize,
            gain: f64,
            damping: f64,
            response: Response,
        ) {
            let mut quiet = true;
            if !(self.reset
                && planes
                    .iter()
                    .all(|plane| plane.get(frame).expect("oracle frame").to_bits() == 0))
            {
                let a1 = (1.0 + gain * (gain + damping)).recip();
                let a2 = gain * a1;
                let a3 = gain * a2;
                for (plane, state) in planes.iter_mut().zip(self.state.iter_mut()) {
                    let sample = plane.get_mut(frame).expect("oracle frame");
                    let input = *sample;
                    let x = f64::from(input);
                    let [s1, s2] = *state;
                    let v3 = x - s2;
                    let v1 = a1 * s1 + a2 * v3;
                    let v2 = s2 + a2 * s1 + a3 * v3;
                    *state = [2.0 * v1 - s1, 2.0 * v2 - s2];
                    let output = match response {
                        Response::LowPass => v2,
                        Response::HighPass => x - damping * v1 - v2,
                        Response::AllPass => x - 2.0 * damping * v1,
                    }
                    .to_f32()
                    .unwrap_or(f32::NAN);
                    quiet &=
                        input.abs() <= consts::SILENT_PEAK && output.abs() <= consts::SILENT_PEAK;
                    *sample = output;
                }
                self.reset = false;
            }
            self.quiet = if quiet {
                self.quiet.saturating_add(1).min(consts::SECTION_MEMORY)
            } else {
                0
            };
            if self.quiet == consts::SECTION_MEMORY {
                self.state.fill([0.0; 2]);
                self.reset = true;
            }
        }
    }

    fn ordered_recurrence<const CHANNELS: usize>(response: Response, damping: f64) {
        for level in [Level::fallback(), Level::new()] {
            let mut actual: Vec<Vec<f32>> = (0..CHANNELS)
                .map(|channel| {
                    let mut plane: Vec<_> = [0.0, -0.0, 0.75, -0.25, 1e-10, 0.0, 0.0]
                        .into_iter()
                        .cycle()
                        .take(513)
                        .collect();
                    if channel == 0 {
                        *plane.get_mut(257).expect("NaN witness frame") = f32::NAN;
                    }
                    plane
                })
                .collect();
            let mut expected = actual.clone();
            let mut filter = StateVariableFilter::<CHANNELS>::new();
            let mut scalar = Scalar {
                state: [[0.0; 2]; CHANNELS],
                quiet: 0,
                reset: true,
            };
            dispatch!(level, simd => {
                for (frame, gain) in [0.0, 1e-310, 0.01, 0.2, 1.0, 1e16]
                    .into_iter()
                    .cycle()
                    .take(513)
                    .enumerate()
                {
                    scalar.frame(&mut expected, frame, gain, damping, response);
                    filter.frame(simd, &mut actual, frame, gain, damping, response);
                    for (actual, expected) in actual.iter().zip(&expected) {
                        let (actual, expected) = (
                            actual.get(frame).expect("actual frame"),
                            expected.get(frame).expect("expected frame"),
                        );
                        if expected.is_nan() {
                            assert!(actual.is_nan(), "{response:?} at {frame}");
                        } else {
                            assert_eq!(actual.to_bits(), expected.to_bits(), "{response:?} at {frame}");
                        }
                    }
                    for (channel, expected) in scalar.state.iter().enumerate() {
                        for (actual, expected) in filter.state.iter().map(|plane| plane.get(channel).expect("state channel")).zip(expected) {
                            if expected.is_nan() {
                                assert!(actual.is_nan());
                            } else {
                                assert_eq!(actual.to_bits(), expected.to_bits());
                            }
                        }
                    }
                    assert_eq!(filter.quiet, scalar.quiet);
                    assert_eq!(filter.is_reset(), scalar.reset);
                }
            });
        }
    }

    #[kithara::test]
    #[case(Response::LowPass)]
    #[case(Response::HighPass)]
    #[case(Response::AllPass)]
    fn simd_recurrence_keeps_scalar_order_history_and_quiet_state(#[case] response: Response) {
        for damping in [0.1, 1.0, 10.0, f64::INFINITY] {
            ordered_recurrence::<1>(response, damping);
            ordered_recurrence::<2>(response, damping);
            ordered_recurrence::<3>(response, damping);
            ordered_recurrence::<6>(response, damping);
        }
    }

    #[kithara::test]
    fn every_routed_svf_form_keeps_bit_parity() {
        let rate = NonZeroU32::new(48_000).expect("rate");
        let ch0: Vec<f32> = [0.0, -0.0, 0.75, -0.25, 1e-10, 0.125]
            .into_iter()
            .cycle()
            .take(513)
            .collect();
        let ch1: Vec<f32> = ch0.iter().copied().rev().collect();
        let cutoffs = vec![2_000.0; 513];

        let responses = [Response::LowPass, Response::HighPass, Response::AllPass];
        let mut designs: Vec<_> = responses
            .map(|response| SvfDesign::new(rate, 2_000.0, FRAC_1_SQRT_2, response))
            .into_iter()
            .collect::<Result<_, _>>()
            .expect("valid designs");
        let band = SvfBand::new(rate, 2_000.0, FRAC_1_SQRT_2, BandShape::HighShelf);
        designs.push(
            band.expect("valid band")
                .raised(6.0)
                .expect("representable gain"),
        );
        for design in designs {
            let mut fixed_baseline: Option<[Vec<f32>; 2]> = None;
            for (name, run) in crate::backend::route::table::svf_fixed::routes() {
                let mut filter = StateVariableFilter::<2>::new();
                let mut planes = [ch0.clone(), ch1.clone()];
                {
                    let [p0, p1] = &mut planes;
                    let mut slices = [p0.as_mut_slice(), p1.as_mut_slice()];
                    run(&mut filter, &mut slices, 0..513, &design).expect("routed svf_fixed");
                }
                if let Some(want) = &fixed_baseline {
                    for (got, want) in planes.iter().flatten().zip(want.iter().flatten()) {
                        assert_eq!(got.to_bits(), want.to_bits(), "svf_fixed {name} {design:?}");
                    }
                } else {
                    fixed_baseline = Some(planes);
                }
            }
        }

        for response in responses {
            let mut var_baseline: Option<[Vec<f32>; 2]> = None;
            for (name, run) in crate::backend::route::table::svf_process::routes() {
                let mut filter = StateVariableFilter::<2>::new();
                let mut planes = [ch0.clone(), ch1.clone()];
                {
                    let [p0, p1] = &mut planes;
                    let mut slices = [p0.as_mut_slice(), p1.as_mut_slice()];
                    run(
                        &mut filter,
                        &mut slices,
                        0..513,
                        &cutoffs,
                        (rate, FRAC_1_SQRT_2, response),
                    )
                    .expect("routed svf_process");
                }
                if let Some(want) = &var_baseline {
                    for (got, want) in planes.iter().flatten().zip(want.iter().flatten()) {
                        assert_eq!(
                            got.to_bits(),
                            want.to_bits(),
                            "svf_process {name} {response:?}"
                        );
                    }
                } else {
                    var_baseline = Some(planes);
                }
            }
        }
    }
}
