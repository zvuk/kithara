use std::num::{NonZeroU32, NonZeroUsize};

use kithara_dsp::{
    StatefulSample,
    filter::{Coefficients, StatefulError, Type, TypedFilter},
};
use num_traits::ToPrimitive;

use super::{EqBandConfig, FilterKind, Glide};
use crate::{
    consts,
    dsp::{filter::hertz, full_scale},
};

const QUIET_FRAMES: usize = 2;

/// Stereo EQ bands in series on unpacked working planes.
/// Shared [`Glide`] controls match [`super::Cascade`]. A settled 0 dB band, or
/// a centre at or above Nyquist, leaves every sample unchanged.
pub(crate) struct TypedCascade<T: StatefulSample, const N: usize>([Band<T>; N]);

struct Band<T: StatefulSample> {
    config: EqBandConfig,
    rate: NonZeroU32,
    floor: f64,
    gain: Glide,
    filter: TypedFilter<T>,
    quiet: usize,
    reset: bool,
}

impl<T: StatefulSample, const N: usize> TypedCascade<T, N> {
    pub(crate) fn new(bands: [EqBandConfig; N], rate: NonZeroU32) -> Result<Self, StatefulError> {
        let bands = bands
            .into_iter()
            .map(|config| Band::<T>::new(config, rate))
            .collect::<Result<Vec<_>, _>>()?
            .try_into()
            .map_err(|_| StatefulError::Shape)?;
        Ok(Self(bands))
    }

    pub(crate) fn is_at_rest(&self) -> bool {
        self.0
            .iter()
            .all(|band| band.gain.has_settled() && band.reset)
    }

    pub(crate) fn process(
        &mut self,
        left: &mut [T::History],
        right: &mut [T::History],
    ) -> Result<(), StatefulError>
    where
        T::History: ToPrimitive,
    {
        if left.len() != right.len() {
            return Err(StatefulError::Shape);
        }
        for band in &mut self.0 {
            band.process(left, right)?;
        }
        Ok(())
    }

    pub(crate) fn reset(&mut self) {
        for band in &mut self.0 {
            band.clear();
            band.gain.reset_to_target();
        }
    }

    pub(crate) fn retune(&mut self, rate: NonZeroU32) {
        for band in &mut self.0 {
            band.gain.update_sample_rate(rate);
            band.rate = rate;
            if !band.audible() {
                band.clear();
            }
        }
    }

    pub(crate) fn set(&mut self, index: usize, gain: f64) -> Result<(), StatefulError> {
        let band = self.0.get_mut(index).ok_or(StatefulError::Shape)?;
        band.gain.set_value(gain);
        Ok(())
    }
}

impl<T: StatefulSample> Band<T> {
    fn new(config: EqBandConfig, rate: NonZeroU32) -> Result<Self, StatefulError> {
        Ok(Self {
            config,
            rate,
            floor: full_scale::<T>() * 1.0e-9,
            gain: Glide::new(0.0, consts::EQ_BAND_SPAN_DB, rate),
            filter: TypedFilter::new(consts::STEREO, NonZeroUsize::MIN, identity())?,
            quiet: 0,
            reset: true,
        })
    }

    fn audible(&self) -> bool {
        f64::from(self.config.frequency()) < f64::from(self.rate.get()) * 0.5
    }

    fn process(
        &mut self,
        left: &mut [T::History],
        right: &mut [T::History],
    ) -> Result<(), StatefulError>
    where
        T::History: ToPrimitive,
    {
        let mut armed = false;
        for (left, right) in left.iter_mut().zip(right) {
            let settled = self.gain.has_settled();
            if !settled {
                self.gain.next_smoothed();
            }
            let gain = self.gain.current_value();
            if !self.audible() || (gain == 0.0 && self.gain.has_settled()) {
                self.clear();
                if self.gain.has_settled() {
                    break;
                }
                continue;
            }
            if !armed {
                let kind = match self.config.kind() {
                    FilterKind::Peaking => Type::PeakingEQ(gain),
                    FilterKind::LowShelf => Type::LowShelf(gain),
                    FilterKind::HighShelf => Type::HighShelf(gain),
                };
                let coeff = Coefficients::from_params(
                    kind,
                    hertz(f64::from(self.rate.get())),
                    hertz(f64::from(self.config.frequency())),
                    f64::from(self.config.q_factor()),
                )
                .map_err(|_| StatefulError::Parameters)?;
                self.filter.retune(coeff)?;
                armed = self.gain.has_settled();
            }
            self.tick(left, right)?;
        }
        Ok(())
    }

    fn tick(
        &mut self,
        left: &mut T::History,
        right: &mut T::History,
    ) -> Result<(), StatefulError>
    where
        T::History: ToPrimitive,
    {
        let floor = self.floor;
        let silent = |x: T::History| x.to_f64().is_some_and(|x| x.abs() <= floor);
        let input_quiet = silent(*left) && silent(*right);
        self.filter.process_working(
            &mut [std::slice::from_mut(left), std::slice::from_mut(right)],
            0..1,
        )?;
        self.reset = false;
        if input_quiet && silent(*left) && silent(*right) {
            self.quiet = self.quiet.saturating_add(1).min(QUIET_FRAMES);
            if self.quiet == QUIET_FRAMES {
                self.clear();
            }
        } else {
            self.quiet = 0;
        }
        Ok(())
    }

    fn clear(&mut self) {
        self.filter.reset();
        self.quiet = 0;
        self.reset = true;
    }
}

fn identity() -> Coefficients<f64> {
    Coefficients {
        b0: 1.0,
        b1: 0.0,
        b2: 0.0,
        a1: 0.0,
        a2: 0.0,
    }
}
