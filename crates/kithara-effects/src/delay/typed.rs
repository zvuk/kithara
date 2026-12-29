use std::{
    f64::consts::FRAC_1_SQRT_2,
    num::{NonZeroU32, NonZeroUsize},
};

use kithara_bufpool::{HasPool, PoolRegion};
use kithara_dsp::{
    StatefulSample,
    filter::{self, Response, StatefulError, SvfDesign},
};
use num_traits::{FromBytes, ToBytes, ToPrimitive};

use super::{FeedbackDelayConfig, delay_ramp_frames, effect::parameter_domains, param::DelayParam};
use crate::{
    DeckEffect, FxParamChange, FxParamDescriptor, FxPrepareError, FxSlot, FxSlotParam, TypedSlot,
    consts,
    dsp::{Ring, filter::Section, residual, scale_progress},
};

struct Delay<T: StatefulSample> {
    ring: Ring<T>,
    filters: [Section<T, 1>; 2],
    gains: [T::History; 2],
    parameters: [FxParamDescriptor; 3],
    rate: NonZeroU32,
    cutoff: f64,
    time: f64,
    cross: Option<(f64, usize)>,
    pending: Option<f64>,
    ramp: usize,
    quiet: usize,
    window: usize,
    floor: f64,
}

impl<S: HasPool<u8>, T> FxSlot<S, kithara_signal::Sample<T>> for TypedSlot<T, FeedbackDelayConfig>
where
    T: StatefulSample,
    T::History: Send + ToPrimitive + PartialEq + ToBytes + FromBytes<Bytes: Default>,
{
    fn parameters(&self) -> Vec<FxSlotParam> {
        self.config.declarations()
    }

    fn prepare(
        &self,
        rate: NonZeroU32,
        _: NonZeroU32,
        pools: &PoolRegion<S>,
    ) -> Result<Box<dyn DeckEffect<kithara_signal::Sample<T>>>, FxPrepareError> {
        let config = self.config;
        let cutoff = f64::from(f32::from(config.high_pass()));
        let fb = f64::from(f32::from(config.feedback()));
        Ok(Box::new(Delay::<T> {
            ring: Ring::try_new(config.capacity(), pools)?,
            filters: std::array::from_fn(|_| Section::high_pass(rate, cutoff)),
            gains: [T::coefficient(1.0)?, T::coefficient(fb)?],
            parameters: parameter_domains(config.capacity()),
            rate,
            cutoff,
            time: f64::from(config.time()),
            cross: None,
            pending: None,
            ramp: delay_ramp_frames(rate).get(),
            quiet: usize::MAX,
            window: window(config.capacity().get(), rate, cutoff),
            floor: residual::<T>(f64::from(consts::COMB_FLOOR), consts::DELAY_RESIDUAL_UNITS),
        }))
    }
}

fn window(capacity: usize, rate: NonZeroU32, cutoff: f64) -> usize {
    let cutoff = cutoff.min(SvfDesign::max_cutoff(rate));
    let design = SvfDesign::new(rate, cutoff, FRAC_1_SQRT_2, Response::HighPass)
        .expect("invariant: validated cutoff below Nyquist");
    capacity.saturating_add(filter::decay_frames(design, f64::from(consts::COMB_FLOOR)))
}

impl<T: StatefulSample> Delay<T>
where
    T::History: Send + ToPrimitive + PartialEq + ToBytes + FromBytes<Bytes: Default>,
{
    fn tune(&mut self, rate: NonZeroU32, cutoff: f64) {
        if self.rate == rate && self.cutoff == cutoff {
            return;
        }
        for filter in &mut self.filters {
            filter.retune(rate, cutoff);
        }
        self.rate = rate;
        self.cutoff = cutoff;
        self.window = window(self.ring.capacity(), rate, cutoff);
        let next = delay_ramp_frames(rate);
        if let Some((from, done)) = self.cross
            && let Some(old) = NonZeroUsize::new(self.ramp)
        {
            let scaled = scale_progress(done, old, next);
            self.cross = (scaled < next.get()).then_some((from, scaled));
        }
        self.ramp = next.get();
        self.advance(0);
    }

    fn retime(&mut self, time: f64) {
        if self.cross.is_some() {
            self.pending = Some(time);
        } else if time != self.time {
            self.cross = Some((self.time, 0));
            self.time = time;
        }
    }

    fn advance(&mut self, frames: usize) {
        if let Some((from, done)) = self.cross {
            let next = done + frames;
            self.cross = (next < self.ramp).then_some((from, next));
        }
        if self.cross.is_none()
            && let Some(time) = self.pending.take()
        {
            self.retime(time);
        }
    }

    fn filters_active(&self) -> bool {
        let limit = self.filters[0].floor.max(residual::<T>(0.0, self.floor));
        let above = |x: &T::History| x.to_f64().is_none_or(|v| v.abs() > limit);
        self.filters.iter().any(|f| f.has_energy(above))
    }

    fn read_wet(&self) -> Result<[T::History; 2], StatefulError> {
        let mut wet = self.ring.read(self.time)?;
        if let Some((from, done)) = self.cross.filter(|&(_, done)| done + 1 < self.ramp) {
            let step = (done + 1).to_f64().ok_or(StatefulError::Shape)?;
            let length = self.ramp.to_f64().ok_or(StatefulError::Shape)?;
            for (sample, old) in wet.iter_mut().zip(self.ring.read(from)?) {
                *sample = T::lerp(old, *sample, step / length)?;
            }
        }
        Ok(wet)
    }

    fn retire_if_quiet(&mut self) {
        if self.quiet != usize::MAX && self.cross.is_none() {
            if self.gains[1] == T::ZERO {
                if self.quiet >= self.ring.capacity() {
                    self.quiet = usize::MAX;
                }
            } else if self.quiet >= self.window && !self.filters_active() {
                self.reset();
            }
        }
    }

    fn frame(&mut self, dry: [T::History; 2]) -> Result<[T::History; 2], StatefulError> {
        let wet = self.read_wet()?;
        let mut write = dry;
        for (i, filter) in self.filters.iter_mut().enumerate() {
            let filtered = filter.frame([wet[i]]);
            if self.gains[1] != T::ZERO {
                write[i] = T::weighted(&[dry[i], filtered?[0]], &self.gains)?;
            } else if filtered.is_err() {
                filter.reset();
            }
        }
        self.ring.write(write);
        let floor = self.floor.max(self.filters[0].floor);
        let loud = dry.iter().any(|x| x.to_f64().is_none_or(|v| v != 0.0))
            || write
                .iter()
                .any(|x| x.to_f64().is_none_or(|x| x.abs() > floor));
        let q = self.quiet.saturating_add(1);
        self.quiet = if loud { 0 } else { q };
        self.advance(1);
        self.retire_if_quiet();
        Ok(wet)
    }
}

impl<T> DeckEffect<kithara_signal::Sample<T>> for Delay<T>
where
    T: StatefulSample,
    T::History: Send + ToPrimitive + PartialEq + ToBytes + FromBytes<Bytes: Default>,
{
    fn parameters(&self) -> &[FxParamDescriptor] {
        &self.parameters
    }

    fn process(&mut self, input: [&[T::History]; 2], wet: [&mut [T::History]; 2]) {
        crate::deck_effect::process_working::<T, _, _>(self, input, wet, Self::frame);
    }

    fn reset(&mut self) {
        for filter in &mut self.filters {
            filter.reset();
        }
        self.ring.reset();
        self.cross = None;
        self.time = self.pending.take().unwrap_or(self.time);
        self.quiet = usize::MAX;
    }

    fn set(&mut self, change: FxParamChange) {
        let value = change.value;
        if !self
            .parameters
            .get(change.index)
            .is_some_and(|p| p.contains(value))
        {
            return;
        }
        match DelayParam::try_from(change.index) {
            Ok(DelayParam::Time) => self.retime(value),
            Ok(DelayParam::Feedback) => {
                let next = T::coefficient(value).unwrap_or(self.gains[1]);
                let silent = self.gains[1] == T::ZERO && self.quiet == usize::MAX;
                if silent && next != T::ZERO && self.filters_active() {
                    self.quiet = 0;
                }
                self.gains[1] = next;
            }
            Ok(DelayParam::HighPass) => self.tune(self.rate, value),
            Err(()) => {}
        }
    }

    fn tail_exhausted(&self) -> bool {
        self.quiet == usize::MAX && self.cross.is_none()
    }

    fn update_sample_rate(&mut self, rate: NonZeroU32) {
        self.tune(rate, self.cutoff);
    }
}
