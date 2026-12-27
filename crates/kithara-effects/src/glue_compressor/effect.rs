use std::num::NonZeroU32;

use kithara_bufpool::PoolRegion;
use kithara_dsp::{
    envelope::PeakHold,
    filter::FilterError,
    multiply_in_place,
    param::{MIN_SETTLE_RATIO, SmoothedParam64, SmootherConfig},
};

use super::{Amount, GlueCompressorConfig, GlueCompressorParam, dynamics::Dynamics};
use crate::{
    DeckEffect, FxParamChange, FxParamDescriptor, FxParamMapping, FxParamUnit, FxSlotParam,
};

/// Why preparation, a buffer shape, or a control change was refused.
#[derive(Clone, Debug, thiserror::Error)]
#[non_exhaustive]
pub enum GlueCompressorError {
    #[error("glue compressor cannot run at {0} Hz")]
    SampleRate(NonZeroU32),
    #[error("glue compressor requires equal stereo input and output lengths")]
    Shape,
    #[error("glue compressor parameter {index} rejects value {value}")]
    Parameter { index: usize, value: f64 },
    #[error(transparent)]
    Filter(#[from] FilterError),
    #[error("glue compressor amount bounds do not form a valid native domain")]
    ParameterDomain,
}

/// Stereo bus compressor with a linked detector, a 30 ms attack, half-beat
/// release on the master (250 ms elsewhere) and a 6 dB reduction cap.
/// Make-up averages reduction over one second and weights quiet starts by the request.
/// Amount changes glide over 30 ms. Exact bypass resumes once
/// Amount is zero and both reduction and make-up are below 0.01 dB.
#[derive(Debug)]
#[non_exhaustive]
pub struct GlueCompressor {
    max_rate: NonZeroU32,
    amount: SmoothedParam64,
    dynamics: Dynamics,
    parameters: [FxParamDescriptor; 1],
}

impl<S> crate::FxSlot<S> for GlueCompressorConfig {
    fn parameters(&self) -> Vec<FxSlotParam> {
        let domains = parameter_domains().expect("the Amount bounds are a finite ordered range");
        FxSlotParam::from_domains(domains, [f64::from(self.amount())])
    }

    fn prepare(
        &self,
        rate: NonZeroU32,
        max_rate: NonZeroU32,
        _pools: &PoolRegion<S>,
    ) -> Result<Box<dyn DeckEffect>, crate::FxPrepareError> {
        Ok(Box::new(GlueCompressor::new(rate, max_rate, *self)?))
    }
}

impl GlueCompressor {
    /// Prepares fixed-size state for rates through `max_rate`.
    /// # Errors
    /// Refuses a maximum below `rate`, an invalid native parameter domain, or
    /// a rate whose make-up coefficient cannot be represented below unity.
    pub fn new(
        rate: NonZeroU32,
        max_rate: NonZeroU32,
        config: GlueCompressorConfig,
    ) -> Result<Self, GlueCompressorError> {
        if max_rate < rate {
            return Err(GlueCompressorError::SampleRate(max_rate));
        }
        Ok(Self {
            max_rate,
            amount: SmoothedParam64::new(
                f64::from(config.amount()),
                1.0,
                SmootherConfig {
                    smooth_seconds: 0.030,
                    settle_ratio: MIN_SETTLE_RATIO,
                },
                rate,
            ),
            dynamics: Dynamics::new(rate)?,
            parameters: parameter_domains()?,
        })
    }

    /// The one immutable native domain, indexed by [`GlueCompressorParam::Amount`].
    #[must_use]
    pub fn parameters(&self) -> &[FxParamDescriptor] {
        &self.parameters
    }

    /// Retargets effective amount without a step in gain.
    /// # Errors
    /// Refuses undeclared indices or non-finite/out-of-range amounts unchanged.
    pub fn set(&mut self, change: FxParamChange) -> Result<(), GlueCompressorError> {
        let invalid = || GlueCompressorError::Parameter {
            index: change.index,
            value: change.value,
        };
        match GlueCompressorParam::try_from(change.index).map_err(|_| invalid())? {
            GlueCompressorParam::Amount => {
                let amount = Amount::checked(change.value).ok_or_else(invalid)?;
                self.amount.set_value(f64::from(amount));
            }
        }
        Ok(())
    }

    /// Clears detector and make-up history and settles Amount at its target.
    pub fn reset(&mut self) {
        self.dynamics.reset();
        self.amount.reset_to_target();
    }

    /// Retunes timing while preserving the envelope, make-up history and Amount target.
    /// # Errors
    /// Refuses rates above the prepared maximum or unrepresentable filter
    /// coefficients without changing state.
    pub fn retune(&mut self, rate: NonZeroU32) -> Result<(), GlueCompressorError> {
        if rate > self.max_rate {
            return Err(GlueCompressorError::SampleRate(rate));
        }
        self.dynamics.retune(rate)?;
        self.amount.update_sample_rate(rate);
        Ok(())
    }

    /// Writes linked stereo compression. Non-finite detector inputs independently
    /// count as zero; the shared gain applies to the original samples.
    /// # Errors
    /// Refuses unequal lengths before changing output or timing.
    pub fn process(
        &mut self,
        input: [&[f32]; 2],
        output: [&mut [f32]; 2],
    ) -> Result<(), GlueCompressorError> {
        let [first, second] = input;
        let [left, right] = output;
        if second.len() != first.len() || left.len() != first.len() || right.len() != first.len() {
            return Err(GlueCompressorError::Shape);
        }
        for (((&a, &b), l), r) in first.iter().zip(second).zip(left).zip(right) {
            self.amount.next_smoothed();
            self.amount.settle();
            let amount = self.amount.current_value();
            let detector = [a, b].map(|sample| {
                if sample.is_finite() {
                    sample.abs()
                } else {
                    0.0
                }
            });
            let mut peak = [detector[0]];
            PeakHold::link(&detector[1..], &mut peak);
            let gain = self.dynamics.gain(f64::from(peak[0]), amount)?;
            *l = a;
            *r = b;
            if let Some(gain) = gain {
                multiply_in_place(std::slice::from_mut(l), &[gain]);
                multiply_in_place(std::slice::from_mut(r), &[gain]);
            } else {
                self.reset();
            }
        }
        Ok(())
    }
}

impl DeckEffect for GlueCompressor {
    fn parameters(&self) -> &[FxParamDescriptor] {
        Self::parameters(self)
    }

    fn process(&mut self, input: [&[f32]; 2], wet: [&mut [f32]; 2]) {
        let [left, right] = wet;
        if Self::process(self, input, [&mut *left, &mut *right]).is_err() {
            left.fill(0.0);
            right.fill(0.0);
        }
    }

    fn reset(&mut self) {
        Self::reset(self);
    }

    fn set(&mut self, change: FxParamChange) {
        let _ = Self::set(self, change);
    }

    fn set_half_beat(&mut self, seconds: f64) {
        self.dynamics.set_half_beat(seconds);
    }

    fn tail_exhausted(&self) -> bool {
        self.amount.has_settled() && self.dynamics.tail_exhausted()
    }

    fn update_sample_rate(&mut self, sample_rate: NonZeroU32) {
        let _ = self.retune(sample_rate);
    }
}

fn parameter_domains() -> Result<[FxParamDescriptor; 1], GlueCompressorError> {
    let amount = FxParamDescriptor::checked(
        f64::from(Amount::MIN)..=f64::from(Amount::MAX),
        FxParamUnit::Ratio,
        Some(FxParamMapping::Linear),
    )
    .ok_or(GlueCompressorError::ParameterDomain)?;
    Ok([amount])
}

struct WorkingGlue<T> {
    compressor: GlueCompressor,
    scale: f64,
    sample: std::marker::PhantomData<fn() -> T>,
}

impl<S, T> crate::FxSlot<S, T::History> for crate::TypedSlot<T, GlueCompressorConfig>
where
    T: kithara_dsp::StatefulSample,
    T::History: num_traits::ToPrimitive,
{
    fn parameters(&self) -> Vec<FxSlotParam> {
        crate::FxSlot::<S>::parameters(&self.config)
    }

    fn prepare(
        &self,
        rate: NonZeroU32,
        max_rate: NonZeroU32,
        _: &PoolRegion<S>,
    ) -> Result<Box<dyn DeckEffect<T::History>>, crate::FxPrepareError> {
        Ok(Box::new(WorkingGlue::<T> {
            compressor: GlueCompressor::new(rate, max_rate, self.config)?,
            scale: crate::dsp::full_scale::<T>(),
            sample: std::marker::PhantomData,
        }))
    }
}

impl<T> DeckEffect<T::History> for WorkingGlue<T>
where
    T: kithara_dsp::StatefulSample,
    T::History: num_traits::ToPrimitive,
{
    fn process(&mut self, input: [&[T::History]; 2], wet: [&mut [T::History]; 2]) {
        use num_traits::ToPrimitive;

        if crate::deck_effect::stereo_frame_count(input, &wet).is_none() {
            for plane in wet {
                plane.fill(T::ZERO);
            }
            return;
        }
        let [a, b] = input;
        let [left, right] = wet;
        let state = &mut self.compressor;
        for (((&a, &b), l), r) in a.iter().zip(b).zip(left).zip(right) {
            state.amount.next_smoothed();
            state.amount.settle();
            let peak = [a, b]
                .into_iter()
                .filter_map(|x| x.to_f64().filter(|v| v.is_finite()))
                .fold(0.0_f64, |peak, x| peak.max(x.abs()));
            let amount = state.amount.current_value();
            match state.dynamics.working_gain(peak / self.scale, amount) {
                Ok(None) => {
                    state.reset();
                    (*l, *r) = (a, b);
                }
                Ok(Some(gain)) => {
                    let Ok(gain) = T::coefficient(gain) else {
                        (*l, *r) = (T::ZERO, T::ZERO);
                        continue;
                    };
                    let scale = |x| T::weighted(&[x], &[gain]).unwrap_or(T::ZERO);
                    (*l, *r) = (scale(a), scale(b));
                }
                Err(_) => (*l, *r) = (T::ZERO, T::ZERO),
            }
        }
    }

    fn parameters(&self) -> &[FxParamDescriptor] {
        self.compressor.parameters()
    }

    fn reset(&mut self) {
        self.compressor.reset();
    }

    fn set(&mut self, change: FxParamChange) {
        let _ = self.compressor.set(change);
    }

    fn set_half_beat(&mut self, seconds: f64) {
        self.compressor.set_half_beat(seconds);
    }

    fn tail_exhausted(&self) -> bool {
        self.compressor.tail_exhausted()
    }

    fn update_sample_rate(&mut self, rate: NonZeroU32) {
        self.compressor.update_sample_rate(rate);
    }
}
