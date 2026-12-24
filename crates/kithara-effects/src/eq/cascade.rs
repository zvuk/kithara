use std::num::NonZeroU32;

use kithara_dsp::filter::{BandShape, FilterError, StateVariableFilter, SvfBand};

use super::{EqBandConfig, FilterKind, Glide};
use crate::consts;

/// Stereo EQ bands in series, each with a gain that glides frame by frame.
///
/// A band settled at 0 dB, or with its centre at or above Nyquist, passes the
/// signal bit for bit and holds no history.
pub(crate) struct Cascade<const N: usize>([Band; N]);

/// One band and the filter that shapes it.
struct Band {
    config: EqBandConfig,
    /// `None` at a rate that puts the centre at or above Nyquist.
    shape: Option<SvfBand>,
    gain: Glide,
    filter: StateVariableFilter<{ consts::STEREO.get() }>,
}

impl<const N: usize> Cascade<N> {
    pub(crate) fn new(bands: [EqBandConfig; N], rate: NonZeroU32) -> Self {
        Self(bands.map(|config| Band {
            config,
            shape: shape(&config, rate),
            gain: Glide::new(0.0, consts::EQ_BAND_SPAN_DB, rate),
            filter: StateVariableFilter::new(),
        }))
    }

    pub(crate) fn is_at_rest(&self) -> bool {
        let rests = |band: &Band| band.gain.has_settled() && band.filter.is_reset();
        self.0.iter().all(rests)
    }

    pub(crate) fn reset(&mut self) {
        for band in &mut self.0 {
            band.filter.reset();
            band.gain.reset_to_target();
        }
    }

    pub(crate) fn process(&mut self, [left, right]: [&mut [f32]; 2]) -> Result<(), FilterError> {
        let mut bands = self.0.iter_mut();
        bands.try_for_each(|band| band.process([&mut *left, &mut *right]))
    }

    /// Moves every band to `rate`. The glides continue, and so does the
    /// history of a band that still shapes the signal.
    pub(crate) fn retune(&mut self, rate: NonZeroU32) {
        for band in &mut self.0 {
            band.gain.update_sample_rate(rate);
            band.shape = shape(&band.config, rate);
            if band.shape.is_none() {
                band.filter.reset();
            }
        }
    }

    pub(crate) fn set(&mut self, index: usize, gain: f64) -> Result<(), FilterError> {
        let band = self.0.get_mut(index).ok_or(FilterError::Shape)?;
        band.gain.set_value(gain);
        Ok(())
    }
}

impl Band {
    fn process(&mut self, mut planes: [&mut [f32]; 2]) -> Result<(), FilterError> {
        let frames = planes[0].len();
        let mut start = 0;
        while start < frames {
            let end = if self.gain.has_settled() {
                frames
            } else {
                self.gain.next_smoothed();
                start + 1
            };
            let gain = self.gain.current_value();
            if gain == 0.0 && self.gain.has_settled() {
                self.filter.reset();
            } else if let Some(shape) = &self.shape {
                let design = shape.raised(gain);
                self.filter
                    .process_fixed(&mut planes, start..end, &design)?;
            }
            start = end;
        }
        Ok(())
    }
}

fn shape(config: &EqBandConfig, rate: NonZeroU32) -> Option<SvfBand> {
    let shape = match config.kind() {
        FilterKind::LowShelf => BandShape::LowShelf,
        FilterKind::Peaking => BandShape::Bell,
        FilterKind::HighShelf => BandShape::HighShelf,
    };
    let [centre, q] = [config.frequency(), config.q_factor()].map(f64::from);
    SvfBand::new(rate, centre, q, shape).ok()
}
