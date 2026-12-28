use std::{f64::consts::PI, num::NonZeroU32};

use kithara_dsp::{StatefulSample, filter::StatefulError};
use kithara_signal::Sample;
use num_traits::ToPrimitive;

use super::{EqBandConfig, FilterKind, Glide};
use crate::{
    DeckEffect, FxParamChange, FxParamDescriptor, consts,
    dsp::{
        filter::Section,
        gain::{amplitude, decibels},
    },
};

pub(crate) struct TypedCascade<T: StatefulSample, const N: usize> {
    bands: [Band<T>; N],
    preamp: Option<Glide>,
    parameters: Box<[FxParamDescriptor]>,
}

struct Band<T: StatefulSample> {
    config: EqBandConfig,
    warp: Option<f64>,
    gain: Glide,
    filter: Section<T, 2>,
}

impl<T: StatefulSample, const N: usize> TypedCascade<T, N> {
    pub(crate) fn new<const M: usize>(
        rate: NonZeroU32,
        configs: [EqBandConfig; N],
        parameters: [FxParamDescriptor; M],
    ) -> Self {
        let preamp = (M == N + 1).then(|| {
            let range = consts::GRAPHIC_EQ_RANGE_DB;
            Glide::new(1.0, amplitude(range) - amplitude(-range), rate)
        });
        Self {
            bands: configs.map(|config| Band {
                config,
                warp: warp(config, rate),
                gain: Glide::new(0.0, consts::EQ_BAND_SPAN_DB, rate),
                filter: Section::unconfigured(),
            }),
            preamp,
            parameters: Box::new(parameters),
        }
    }
}

fn warp(config: EqBandConfig, rate: NonZeroU32) -> Option<f64> {
    let relative = f64::from(config.frequency()) / f64::from(rate.get());
    (relative < consts::NYQUIST_RATIO).then(|| (PI * relative).tan())
}

impl<T: StatefulSample> Band<T> {
    fn tune(&mut self) {
        let db = self.gain.current_value();
        let Some(g) = self.warp.filter(|_| db != 0.0 || !self.gain.has_settled()) else {
            self.filter.reset();
            return;
        };
        let k = f64::from(self.config.q_factor()).recip();
        let quarter = (db * consts::EQ_QUARTER_DB_SCALE).exp();
        let root = quarter * quarter;
        let excess = root * root - 1.0;
        match self.config.kind() {
            FilterKind::Peaking => {
                let k = k / root;
                self.filter.tune(g, k, [1.0, k * excess, 0.0]);
            }
            FilterKind::LowShelf => {
                self.filter
                    .tune(g / quarter, k, [1.0, k * (root - 1.0), excess]);
            }
            FilterKind::HighShelf => self.filter.tune(
                g * quarter,
                k,
                [1.0 + excess, k * (1.0 - root) * root, -excess],
            ),
        }
    }

    fn frame(&mut self, pair: [T::History; 2]) -> Result<[T::History; 2], StatefulError>
    where
        T::History: PartialEq + ToPrimitive,
    {
        if !self.gain.has_settled() {
            self.gain.next_smoothed();
            self.tune();
        }
        if self.warp.is_none() || (self.gain.has_settled() && self.gain.current_value() == 0.0) {
            return Ok(pair);
        }
        self.filter.frame(pair)
    }
}

impl<T: StatefulSample, const N: usize> DeckEffect<Sample<T>> for TypedCascade<T, N>
where
    T::History: Send + PartialEq + ToPrimitive,
{
    fn parameters(&self) -> &[FxParamDescriptor] {
        &self.parameters
    }

    fn process(&mut self, input: [&[T::History]; 2], wet: [&mut [T::History]; 2]) {
        crate::deck_effect::process_working::<T, _, _>(self, input, wet, |eq, mut pair| {
            if let Some(preamp) = &mut eq.preamp {
                if !preamp.has_settled() {
                    preamp.next_smoothed();
                }
                if preamp.current_value() != 1.0 {
                    let gain = T::coefficient(preamp.current_value())?;
                    for x in &mut pair {
                        *x = T::weighted(&[*x], &[gain])?;
                    }
                }
            }
            eq.bands
                .iter_mut()
                .try_fold(pair, |frame, band| band.frame(frame))
        });
    }

    fn reset(&mut self) {
        if let Some(preamp) = &mut self.preamp {
            preamp.reset_to_target();
        }
        for band in &mut self.bands {
            band.gain.reset_to_target();
            band.filter.reset();
            band.tune();
        }
    }

    fn set(&mut self, change: FxParamChange) {
        let FxParamChange { index, value } = change;
        if !self
            .parameters
            .get(index)
            .is_some_and(|p| p.contains(value))
        {
            return;
        }
        match &mut self.preamp {
            Some(preamp) if index == 0 => preamp.set_value(amplitude(value)),
            Some(_) => self.bands[index - 1].gain.set_value(value),
            None => self.bands[index].gain.set_value(decibels(value)),
        }
    }

    fn tail_exhausted(&self) -> bool {
        self.preamp.as_ref().is_none_or(Glide::has_settled)
            && self
                .bands
                .iter()
                .all(|b| b.gain.has_settled() && b.filter.is_reset())
    }

    fn update_sample_rate(&mut self, rate: NonZeroU32) {
        if let Some(preamp) = &mut self.preamp {
            preamp.update_sample_rate(rate);
        }
        for band in &mut self.bands {
            band.gain.update_sample_rate(rate);
            band.warp = warp(band.config, rate);
            band.tune();
        }
    }
}
