use std::{
    f64::consts::FRAC_1_SQRT_2,
    num::{NonZeroU32, NonZeroUsize},
};

use kithara_bufpool::PoolRegion;
use kithara_dsp::{
    StatefulSample,
    filter::{self, Coefficients, Response, StatefulError, SvfDesign, TypedFilter},
};
use num_traits::ToPrimitive;

use super::{FeedbackDelayConfig, delay_ramp_frames, effect::parameter_domains, param::DelayParam};
use crate::{
    DeckEffect, FxParamChange, FxParamDescriptor, FxPrepareError, FxSlot, FxSlotParam, TypedSlot,
    consts,
    deck_effect::stereo_frame_count,
    dsp::{Ring, full_scale},
};

struct Delay<T: StatefulSample> {
    ring: Ring<T>,
    filter: TypedFilter<T>,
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

impl<S, T> FxSlot<S, T::History> for TypedSlot<T, FeedbackDelayConfig>
where
    T: StatefulSample + Send,
    T::Storage: Send,
    T::DefaultPolicy: Send,
    T::History: Send + ToPrimitive,
{
    fn parameters(&self) -> Vec<FxSlotParam> {
        self.config.declarations()
    }

    fn prepare(
        &self,
        rate: NonZeroU32,
        _: NonZeroU32,
        _: &PoolRegion<S>,
    ) -> Result<Box<dyn DeckEffect<T::History>>, FxPrepareError> {
        let config = self.config;
        let capacity = config.capacity().get();
        let cutoff = f64::from(f32::from(config.high_pass()));
        let filter = TypedFilter::<T>::new(consts::STEREO, NonZeroUsize::MIN, design(rate, cutoff)?)?;
        Ok(Box::new(Delay::<T> {
            ring: Ring::new(capacity)?,
            filter,
            gains: [
                T::coefficient(1.0)?,
                T::coefficient(f64::from(f32::from(config.feedback())))?,
            ],
            parameters: parameter_domains(config.capacity()),
            rate,
            cutoff,
            time: f64::from(config.time()),
            cross: None,
            pending: None,
            ramp: delay_ramp_frames(rate).get(),
            quiet: usize::MAX,
            window: window(capacity, rate, cutoff),
            floor: full_scale::<T>() * f64::from(consts::COMB_FLOOR),
        }))
    }
}

fn window(capacity: usize, rate: NonZeroU32, cutoff: f64) -> usize {
    let cutoff = cutoff.min(SvfDesign::max_cutoff(rate));
    let design = SvfDesign::new(rate, cutoff, FRAC_1_SQRT_2, Response::HighPass)
        .expect("validated cutoff below Nyquist");
    capacity.saturating_add(filter::decay_frames(design, f64::from(consts::COMB_FLOOR)))
}

fn design(rate: NonZeroU32, cutoff: f64) -> Result<Coefficients<f64>, StatefulError> {
    crate::dsp::filter::butterworth_high_pass(rate, cutoff.min(SvfDesign::max_cutoff(rate)))
}

impl<T: StatefulSample> Delay<T>
where
    T::History: ToPrimitive,
{
    fn tune(&mut self, rate: NonZeroU32, cutoff: f64) -> Result<(), StatefulError> {
        self.filter.retune(design(rate, cutoff)?)?;
        self.rate = rate;
        self.cutoff = cutoff;
        self.window = window(self.ring.capacity(), rate, cutoff);
        self.ramp = delay_ramp_frames(rate).get();
        self.advance(0);
        Ok(())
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
        if let Some((_, done)) = &mut self.cross {
            *done += frames;
            if *done >= self.ramp {
                self.cross = None;
                if let Some(time) = self.pending.take() {
                    self.retime(time);
                }
            }
        }
    }

    fn frame(&mut self, dry: [T::History; 2]) -> Result<[T::History; 2], StatefulError> {
        let mut wet = self.ring.read(self.time)?;
        if let Some((from, done)) = self.cross {
            let step = (done + 1).to_f64().ok_or(StatefulError::Shape)?;
            let length = self.ramp.to_f64().ok_or(StatefulError::Shape)?;
            wet = interpolate::<T>(self.ring.read(from)?, wet, step / length)?;
        }
        let [mut left, mut right] = wet;
        self.filter.process_working(
            &mut [std::slice::from_mut(&mut left), std::slice::from_mut(&mut right)],
            0..1,
        )?;
        let write = if T::coefficient_value(self.gains[1]) == 0.0 {
            dry
        } else {
            [
                T::weighted(&[dry[0], left], &self.gains)?,
                T::weighted(&[dry[1], right], &self.gains)?,
            ]
        };
        self.ring.write(write);
        self.advance(1);
        let loud = write.iter().any(|x| x.to_f64().is_none_or(|x| x.abs() > self.floor));
        self.quiet = if loud { 0 } else { self.quiet.saturating_add(1) };
        Ok(wet)
    }
}

fn interpolate<T: StatefulSample>(
    a: [T::History; 2],
    b: [T::History; 2],
    share: f64,
) -> Result<[T::History; 2], StatefulError> {
    Ok([T::lerp(a[0], b[0], share)?, T::lerp(a[1], b[1], share)?])
}

impl<T> DeckEffect<T::History> for Delay<T>
where
    T: StatefulSample + Send,
    T::Storage: Send,
    T::DefaultPolicy: Send,
    T::History: Send + ToPrimitive,
{
    fn parameters(&self) -> &[FxParamDescriptor] {
        &self.parameters
    }

    fn process(&mut self, input: [&[T::History]; 2], wet: [&mut [T::History]; 2]) {
        if stereo_frame_count(input, &wet).is_none() {
            for plane in wet {
                plane.fill(T::ZERO);
            }
            return;
        }
        let [left, right] = wet;
        let [a, b] = input;
        for (((&a, &b), l), r) in a.iter().zip(b).zip(&mut *left).zip(&mut *right) {
            let Ok([x, y]) = self.frame([a, b]) else {
                self.reset();
                left.fill(T::ZERO);
                right.fill(T::ZERO);
                return;
            };
            (*l, *r) = (x, y);
        }
    }

    fn reset(&mut self) {
        self.filter.reset();
        self.ring.reset();
        self.cross = None;
        self.time = self.pending.take().unwrap_or(self.time);
        self.quiet = usize::MAX;
    }

    fn set(&mut self, change: FxParamChange) {
        let value = change.value;
        if !self.parameters.get(change.index).is_some_and(|p| p.contains(value)) {
            return;
        }
        match DelayParam::try_from(change.index) {
            Ok(DelayParam::Time) => self.retime(value),
            Ok(DelayParam::Feedback) => {
                if let Ok(gain) = T::coefficient(value) {
                    self.gains[1] = gain;
                }
            }
            Ok(DelayParam::HighPass) => {
                let _ = self.tune(self.rate, value);
            }
            Err(()) => {}
        }
    }

    fn tail_exhausted(&self) -> bool {
        self.quiet >= self.window && self.cross.is_none()
    }

    fn update_sample_rate(&mut self, rate: NonZeroU32) {
        let _ = self.tune(rate, self.cutoff);
    }
}
