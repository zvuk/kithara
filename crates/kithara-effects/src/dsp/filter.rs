use std::{
    f64::consts::{FRAC_1_SQRT_2, PI},
    num::{NonZeroU32, NonZeroUsize},
};

use kithara_dsp::{
    StatefulSample,
    filter::{Crossover, FilterError, Hertz, StatefulError, SvfDesign},
};
use num_traits::ToPrimitive;

pub(crate) fn build_crossover(
    channels: NonZeroUsize,
    frequencies: &[f32],
    sample_rate: u32,
) -> Result<(Crossover, usize), FilterError> {
    validate_frequencies(frequencies.iter().copied())?;
    let active_bands = active_band_count(frequencies, sample_rate);
    let nyquist = f64::from(sample_rate.max(1)) * 0.5;
    let frequencies: Vec<_> = frequencies
        .iter()
        .copied()
        .map(f64::from)
        .filter(|frequency| *frequency < nyquist)
        .map(hertz_checked)
        .collect::<Result<_, _>>()?;
    let filters = Crossover::new(
        channels,
        &frequencies,
        hertz_checked(f64::from(sample_rate.max(1)))?,
    )?;
    Ok((filters, active_bands))
}

pub(crate) fn validate_frequencies(
    frequencies: impl Iterator<Item = f32>,
) -> Result<(), FilterError> {
    let mut previous = 0.0;
    for frequency in frequencies {
        if !frequency.is_finite() || frequency <= previous {
            return Err(FilterError::Parameters);
        }
        previous = frequency;
    }
    Ok(())
}

pub(crate) fn active_band_count(frequencies: &[f32], sample_rate: u32) -> usize {
    let nyquist = f64::from(sample_rate.max(1)) * 0.5;
    frequencies
        .iter()
        .filter(|frequency| f64::from(**frequency) < nyquist)
        .count()
        .saturating_add(1)
}

pub(crate) fn hertz(value: f64) -> Hertz<f64> {
    Hertz::from_hz(value).unwrap_or_else(|error| panic!("validated EQ hertz value: {error:?}"))
}

fn hertz_checked(value: f64) -> Result<Hertz<f64>, FilterError> {
    Hertz::from_hz(value).map_err(|_| FilterError::Parameters)
}

/// Trapezoidal integrators retain their state across cutoff and rate changes.
pub(crate) struct Section<T: StatefulSample, const N: usize> {
    state: [[T::History; 2]; N],
    coefficients: [T::History; 3],
    mix: [T::History; 4],
    quiet: u8,
    pub(crate) floor: f64,
}

impl<T: StatefulSample, const N: usize> Section<T, N> {
    pub(crate) fn new() -> Self {
        Self {
            state: [[T::ZERO; 2]; N],
            coefficients: [T::ZERO; 3],
            mix: [T::ZERO; 4],
            quiet: 2,
            floor: 0.0,
        }
    }

    pub(crate) fn high_pass(rate: NonZeroU32, cutoff: f64) -> Self {
        let mut section = Self::new();
        section.retune(rate, cutoff);
        section
    }

    pub(crate) fn retune(&mut self, rate: NonZeroU32, cutoff: f64) {
        let g = (PI * cutoff.min(SvfDesign::max_cutoff(rate)) / f64::from(rate.get())).tan();
        let k = FRAC_1_SQRT_2.recip();
        self.tune(g, k, [1.0, -k, -1.0]);
    }

    pub(crate) fn tune(&mut self, g: f64, k: f64, [direct, band, low]: [f64; 3]) {
        let a = (1.0 + g * (g + k)).recip();
        let gain = |x| T::coefficient(x).expect("bounded section gain");
        self.coefficients = [a, g * a, g * (g * a)].map(gain);
        let first = band.clamp(-8.0, 8.0);
        self.mix = [direct, first, low, band - first].map(gain);
        // Rounded integrators can stall near DC or alternate near Nyquist.
        let units = (1.0 + k.max(k.recip())) * (g + g.recip());
        self.floor = super::residual::<T>(1e-9, units.min(16_384.0));
    }

    pub(crate) fn reset(&mut self) {
        self.state.fill([T::ZERO; 2]);
        self.quiet = 2;
    }

    pub(crate) fn is_reset(&self) -> bool {
        self.quiet == 2
    }

    pub(crate) fn has_energy(&self) -> bool
    where
        T::History: ToPrimitive,
    {
        self.state.iter().flatten().any(|x| x.to_f64().is_none_or(|v| v.abs() > self.floor))
    }

    pub(crate) fn frame(
        &mut self,
        mut samples: [T::History; N],
    ) -> Result<[T::History; N], StatefulError>
    where
        T::History: ToPrimitive + PartialEq,
    {
        let mut quiet = samples == [T::ZERO; N];
        if quiet && self.is_reset() {
            return Ok(samples);
        }
        let [a, b, c] = self.coefficients;
        let below = |x: &T::History| x.to_f64().is_some_and(|x| x.abs() <= self.floor);
        let (one, neg, two) = (T::coefficient(1.0)?, T::coefficient(-1.0)?, T::coefficient(2.0)?);
        for (x, state) in samples.iter_mut().zip(&mut self.state) {
            let [s1, s2] = *state;
            let v = T::weighted(&[*x, s2], &[one, neg])?;
            let band = T::weighted(&[s1, v], &[a, b])?;
            let low = T::weighted(&[s2, s1, v], &[one, b, c])?;
            let stalled = [band, low] == *state || [band, low] == [T::ZERO; 2];
            *state = [
                T::weighted(&[band, s1], &[two, neg])?,
                T::weighted(&[low, s2], &[two, neg])?,
            ];
            *x = T::weighted(&[*x, band, low, band], &self.mix)?;
            quiet = quiet && (stalled || (below(x) && state.iter().all(below)));
        }
        if quiet {
            self.quiet += 1;
            if self.is_reset() {
                self.reset();
            }
        } else {
            self.quiet = 0;
        }
        Ok(samples)
    }
}
