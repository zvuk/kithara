use std::num::NonZeroU32;

use kithara_bufpool::PoolRegion;
use kithara_dsp::{StatefulSample, filter::StatefulError};
use num_traits::ToPrimitive;

use super::{
    Damping, Decay, Geometry, ReverbConfig, ReverbError, ReverbParam, Width, feedback_ratio,
    parameter_domains, ring_out,
};
use crate::{
    DeckEffect, FxParamChange, FxParamDescriptor, FxPrepareError, FxSlot, FxSlotParam, TypedSlot,
    consts, deck_effect::stereo_frame_count, dsp::Ring,
};

struct Channel<T: StatefulSample> {
    combs: Vec<Ring<T, 1>>,
    diffusers: Vec<Ring<T, 1>>,
    damping: [T::History; consts::REVERB_COMBS],
}

struct Tuning<T: StatefulSample> {
    geometry: Geometry,
    gains: [[T::History; 2]; consts::REVERB_COMBS],
}

struct Network<T: StatefulSample> {
    channels: [Channel<T>; 2],
    tuning: [Tuning<T>; 2],
    parameters: [FxParamDescriptor; 3],
    rate: NonZeroU32,
    max_rate: NonZeroU32,
    decay: Decay,
    damping: f64,
    width: f64,
    age: u64,
    bound: u64,
    pending: bool,
}

impl<T: StatefulSample> Channel<T> {
    fn new(rate: NonZeroU32, channel: usize) -> Result<Self, FxPrepareError> {
        let geometry = Geometry::new(rate, channel)?;
        let lines = |lengths: &[std::num::NonZeroUsize]| {
            lengths
                .iter()
                .map(|n| Ring::<T, 1>::new(n.get()))
                .collect::<Result<Vec<_>, _>>()
        };
        Ok(Self {
            combs: lines(&geometry.combs)?,
            diffusers: lines(&geometry.diffusers)?,
            damping: [T::ZERO; consts::REVERB_COMBS],
        })
    }

    fn frame(
        &mut self,
        input: T::History,
        tuning: &Tuning<T>,
        damping: f64,
    ) -> Result<T::History, StatefulError> {
        let unity = T::coefficient(1.0)?;
        let mut wet = T::ZERO;
        for (i, line) in self.combs.iter_mut().enumerate() {
            let [tap] = line.behind(tuning.geometry.combs[i].get());
            wet = T::weighted(&[wet, tap], &[unity, unity])?;
            let filtered = T::lerp(tap, self.damping[i], damping)?;
            self.damping[i] = filtered;
            line.write([T::weighted(&[filtered, input], &tuning.gains[i])?]);
        }
        let diffusion = T::coefficient(f64::from(consts::REVERB_DIFFUSION))?;
        let negative = T::coefficient(-1.0)?;
        for (line, length) in self.diffusers.iter_mut().zip(tuning.geometry.diffusers) {
            let [tap] = line.behind(length.get());
            line.write([T::weighted(&[wet, tap], &[unity, diffusion])?]);
            wet = T::weighted(&[tap, wet], &[unity, negative])?;
        }
        Ok(wet)
    }
}

impl<T: StatefulSample> Tuning<T> {
    fn new(rate: NonZeroU32, channel: usize, decay: Decay) -> Result<Self, FxPrepareError> {
        let geometry = Geometry::new(rate, channel)?;
        let mut gains = [[T::ZERO; 2]; consts::REVERB_COMBS];
        let count = consts::REVERB_COMBS.to_f64().ok_or(ReverbError::Geometry(rate))?;
        for (gain, length) in gains.iter_mut().zip(geometry.combs) {
            let feedback = feedback_ratio(rate, length.get(), decay)?;
            *gain = [T::coefficient(feedback)?, T::coefficient((1.0 - feedback) / count)?];
        }
        Ok(Self { geometry, gains })
    }

    fn pair(rate: NonZeroU32, decay: Decay) -> Result<([Self; 2], u64), FxPrepareError> {
        let left = Self::new(rate, 0, decay)?;
        let right = Self::new(rate, 1, decay)?;
        let bound = ring_out(
            rate,
            decay,
            left.geometry.longest_comb.max(right.geometry.longest_comb),
            left.geometry.diffuser_tail.max(right.geometry.diffuser_tail),
        )?;
        Ok(([left, right], bound))
    }
}

impl<S, T> FxSlot<S, T::History> for TypedSlot<T, ReverbConfig>
where
    T: StatefulSample,
    T::History: Send + PartialEq,
{
    fn parameters(&self) -> Vec<FxSlotParam> {
        self.config.declarations()
    }

    fn prepare(
        &self,
        rate: NonZeroU32,
        max_rate: NonZeroU32,
        _: &PoolRegion<S>,
    ) -> Result<Box<dyn DeckEffect<T::History>>, FxPrepareError> {
        if rate > max_rate {
            return Err(ReverbError::Geometry(max_rate).into());
        }
        let decay = self.config.decay();
        let (tuning, bound) = Tuning::<T>::pair(rate, decay)?;
        Ok(Box::new(Network::<T> {
            channels: [Channel::new(max_rate, 0)?, Channel::new(max_rate, 1)?],
            tuning,
            parameters: parameter_domains()?,
            rate,
            max_rate,
            decay,
            damping: consts::REVERB_DAMPING_SCALE * f64::from(self.config.damping()),
            width: f64::from(self.config.width()),
            age: bound,
            bound,
            pending: false,
        }))
    }
}

impl<T> DeckEffect<T::History> for Network<T>
where
    T: StatefulSample,
    T::History: Send + PartialEq,
{
    fn parameters(&self) -> &[FxParamDescriptor] {
        &self.parameters
    }

    fn process(&mut self, input: [&[T::History]; 2], wet: [&mut [T::History]; 2]) {
        let Some(frames) = stereo_frame_count(input, &wet) else {
            for plane in wet {
                plane.fill(T::ZERO);
            }
            return;
        };
        let [left, right] = wet;
        for i in 0..frames {
            let dry = input.map(|plane| plane[i]);
            let silent = dry == [T::ZERO; 2];
            if silent && self.tail_exhausted() {
                left[i] = T::ZERO;
                right[i] = T::ZERO;
                continue;
            }
            let Ok([l, r]) = self.frame(dry) else {
                self.reset();
                left.fill(T::ZERO);
                right.fill(T::ZERO);
                return;
            };
            left[i] = l;
            right[i] = r;
            self.age = if silent && !self.pending { self.age + 1 } else { 0 };
            self.pending = false;
            if self.tail_exhausted() {
                self.reset();
            }
        }
    }

    fn reset(&mut self) {
        for channel in &mut self.channels {
            channel.damping.fill(T::ZERO);
            for line in channel.combs.iter_mut().chain(&mut channel.diffusers) {
                line.reset();
            }
        }
        self.age = self.bound;
        self.pending = false;
    }

    fn set(&mut self, change: FxParamChange) {
        match ReverbParam::try_from(change.index) {
            Ok(ReverbParam::Decay) => {
                if let Some(decay) = Decay::checked(change.value)
                    && decay != self.decay
                    && let Ok((tuning, bound)) = Tuning::<T>::pair(self.rate, decay)
                {
                    self.pending = !self.tail_exhausted();
                    self.age = if self.pending { 0 } else { bound };
                    self.tuning = tuning;
                    self.decay = decay;
                    self.bound = bound;
                }
            }
            Ok(ReverbParam::Damping) => {
                if let Some(damping) = Damping::checked(change.value) {
                    self.damping = consts::REVERB_DAMPING_SCALE * f64::from(damping);
                }
            }
            Ok(ReverbParam::Width) => {
                if let Some(width) = Width::checked(change.value) {
                    self.width = f64::from(width);
                }
            }
            Err(()) => {}
        }
    }

    fn tail_exhausted(&self) -> bool {
        self.age >= self.bound
    }

    fn update_sample_rate(&mut self, rate: NonZeroU32) {
        if rate > self.max_rate || rate == self.rate {
            return;
        }
        if let Ok((tuning, bound)) = Tuning::<T>::pair(rate, self.decay) {
            let elapsed = (u128::from(self.age) * u128::from(rate.get()))
                .div_ceil(u128::from(self.rate.get()));
            self.age = if self.tail_exhausted() {
                bound
            } else {
                u64::try_from(elapsed).unwrap_or(u64::MAX)
            };
            self.tuning = tuning;
            self.bound = bound;
            self.rate = rate;
            if self.tail_exhausted() {
                self.reset();
            }
        }
    }
}

impl<T: StatefulSample> Network<T> {
    fn frame(&mut self, input: [T::History; 2]) -> Result<[T::History; 2], StatefulError> {
        let left = self.channels[0].frame(input[0], &self.tuning[0], self.damping)?;
        let right = self.channels[1].frame(input[1], &self.tuning[1], self.damping)?;
        let cross = (1.0 - self.width) * 0.5;
        Ok([T::lerp(left, right, cross)?, T::lerp(right, left, cross)?])
    }
}
