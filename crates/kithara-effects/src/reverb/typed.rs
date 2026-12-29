use std::num::NonZeroU32;

use kithara_bufpool::{HasPool, PoolRegion};
use kithara_dsp::{StatefulSample, filter::StatefulError};
use kithara_signal::Sample;
use num_traits::{FromBytes, ToBytes, ToPrimitive};

use super::{
    Damping, Decay, ReverbConfig, ReverbError, Width,
    effect::{Geometry, feedback_ratio, parameter_domains, ring_out},
    parameters::ReverbParam,
};
use crate::{
    DeckEffect, FxParamChange, FxParamDescriptor, FxPrepareError, FxSlot, FxSlotParam, TypedSlot,
    consts, dsp::Ring,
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

impl<T: StatefulSample> Channel<T>
where
    T::History: ToBytes + FromBytes<Bytes: Default>,
{
    fn try_new<S: HasPool<u8>>(
        rate: NonZeroU32,
        channel: usize,
        pools: &PoolRegion<S>,
    ) -> Result<Self, FxPrepareError> {
        let geometry = Geometry::try_new(rate, channel)?;
        let lines = |lengths: &[std::num::NonZeroUsize]| {
            lengths
                .iter()
                .map(|&n| Ring::<T, 1>::try_new(n, pools))
                .collect::<Result<Vec<_>, _>>()
        };
        Ok(Self {
            combs: lines(&geometry.combs)?,
            diffusers: lines(&geometry.diffusers)?,
            damping: [T::ZERO; consts::REVERB_COMBS],
        })
    }

    fn frame(&mut self, x: T::History, t: &Tuning<T>, d: f64) -> Result<T::History, StatefulError> {
        let unity = T::coefficient(1.0)?;
        let mut wet = T::ZERO;
        for (i, line) in self.combs.iter_mut().enumerate() {
            let [tap] = line.behind(t.geometry.combs[i].get());
            wet = T::weighted(&[wet, tap], &[unity, unity])?;
            let filtered = T::lerp(tap, self.damping[i], d)?;
            self.damping[i] = filtered;
            line.write([T::weighted(&[filtered, x], &t.gains[i])?]);
        }
        let diffusion = T::coefficient(f64::from(consts::REVERB_DIFFUSION))?;
        let negative = T::coefficient(-1.0)?;
        for (line, length) in self.diffusers.iter_mut().zip(t.geometry.diffusers) {
            let [tap] = line.behind(length.get());
            line.write([T::weighted(&[wet, tap], &[unity, diffusion])?]);
            wet = T::weighted(&[tap, wet], &[unity, negative])?;
        }
        Ok(wet)
    }
}

impl<T: StatefulSample> Tuning<T> {
    fn try_new(rate: NonZeroU32, channel: usize, decay: Decay) -> Result<Self, FxPrepareError> {
        let geometry = Geometry::try_new(rate, channel)?;
        let mut gains = [[T::ZERO; consts::STEREO.get()]; consts::REVERB_COMBS];
        let count = consts::REVERB_COMBS
            .to_f64()
            .ok_or(ReverbError::Geometry(rate))?;
        for (gain, length) in gains.iter_mut().zip(geometry.combs) {
            let feedback = feedback_ratio(rate, length.get(), decay)?;
            *gain = [
                T::coefficient(feedback)?,
                T::coefficient((1.0 - feedback) / count)?,
            ];
        }
        Ok(Self { geometry, gains })
    }

    fn pair(rate: NonZeroU32, decay: Decay) -> Result<([Self; 2], u64), FxPrepareError> {
        let (l, r) = (
            Self::try_new(rate, 0, decay)?,
            Self::try_new(rate, 1, decay)?,
        );
        let comb = l.geometry.longest_comb.max(r.geometry.longest_comb);
        let diff = l.geometry.diffuser_tail.max(r.geometry.diffuser_tail);
        Ok(([l, r], ring_out(rate, decay, comb, diff)?))
    }
}

impl<S: HasPool<u8>, T> FxSlot<S, Sample<T>> for TypedSlot<T, ReverbConfig>
where
    T: StatefulSample,
    T::History: Send + PartialEq + ToBytes + FromBytes<Bytes: Default>,
{
    fn parameters(&self) -> Vec<FxSlotParam> {
        self.config.declarations()
    }

    fn prepare(
        &self,
        rate: NonZeroU32,
        max_rate: NonZeroU32,
        pools: &PoolRegion<S>,
    ) -> Result<Box<dyn DeckEffect<Sample<T>>>, FxPrepareError> {
        if rate > max_rate {
            return Err(ReverbError::Geometry(max_rate).into());
        }
        let decay = self.config.decay();
        let (tuning, bound) = Tuning::<T>::pair(rate, decay)?;
        Ok(Box::new(Network::<T> {
            channels: [
                Channel::try_new(max_rate, 0, pools)?,
                Channel::try_new(max_rate, 1, pools)?,
            ],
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

impl<T> DeckEffect<Sample<T>> for Network<T>
where
    T: StatefulSample,
    T::History: Send + PartialEq + ToBytes + FromBytes<Bytes: Default>,
{
    fn parameters(&self) -> &[FxParamDescriptor] {
        &self.parameters
    }

    fn process(&mut self, input: [&[T::History]; 2], wet: [&mut [T::History]; 2]) {
        crate::deck_effect::process_working::<T, _, _>(self, input, wet, |e, dry| {
            let silent = dry == [T::ZERO; consts::STEREO.get()];
            if silent && e.tail_exhausted() {
                return Ok(dry);
            }
            let tap = |i, b: &mut Channel<T>| b.frame(dry[i], &e.tuning[i], e.damping);
            let (left, right) = (tap(0, &mut e.channels[0])?, tap(1, &mut e.channels[1])?);
            let cross = (1.0 - e.width) * 0.5;
            let l = T::lerp(left, right, cross)?;
            let r = if e.width == 0.0 {
                l
            } else {
                T::lerp(right, left, cross)?
            };
            e.age = if silent && !e.pending { e.age + 1 } else { 0 };
            e.pending = false;
            if e.tail_exhausted() {
                e.reset();
            }
            Ok([l, r])
        });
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
            let next = u64::try_from(elapsed).unwrap_or(u64::MAX);
            self.age = if self.tail_exhausted() { bound } else { next };
            self.tuning = tuning;
            self.bound = bound;
            self.rate = rate;
            if self.tail_exhausted() {
                self.reset();
            }
        }
    }
}
