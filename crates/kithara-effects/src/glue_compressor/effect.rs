use std::num::NonZeroU32;

use kithara_bufpool::PoolRegion;
use kithara_dsp::param::{MIN_SETTLE_RATIO, SmoothedParam64, SmootherConfig};
use num_traits::ToPrimitive;

use super::{Amount, GlueCompressorConfig, GlueCompressorParam, dynamics::Dynamics};
use crate::{DeckEffect, FxParamChange, FxParamDescriptor, FxParamMapping, FxParamUnit};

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
    #[error("glue compressor tempo must be finite and between 1 and 1000 BPM, got {0}")]
    Tempo(f64),
    #[error("glue compressor amount bounds do not form a valid native domain")]
    ParameterDomain,
}

/// Stereo bus compressor with a linked full-band detector, a 6 dB reduction
/// cap and slow power-matched automatic make-up. This processor has no lookahead
/// or limiting. The reduction meter measures attenuation before make-up.
/// Tempo defaults to 120 BPM; the caller supplies session tempo before a block.
/// Effective amount uses a 30 ms smoother, settling within 0.075 percent of
/// its span. Each frame advances and settles the amount before processing;
/// the first zero frame copies input bits and discards stale processing history.
#[derive(Debug)]
#[non_exhaustive]
pub struct GlueCompressor {
    sample_rate: NonZeroU32,
    max_rate: NonZeroU32,
    amount: SmoothedParam64,
    eighth_seconds: f64,
    dynamics: Dynamics,
    parameters: [FxParamDescriptor; 1],
}

impl<S> crate::FxSlot<S> for GlueCompressorConfig {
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
    /// Prepares fixed-size state for rates through `max_rate`, with 120 BPM context.
    ///
    /// # Errors
    /// Refuses a maximum below `rate` or an invalid native parameter domain.
    pub fn new(
        rate: NonZeroU32,
        max_rate: NonZeroU32,
        config: GlueCompressorConfig,
    ) -> Result<Self, GlueCompressorError> {
        if max_rate < rate {
            return Err(GlueCompressorError::SampleRate(max_rate));
        }
        let amount = FxParamDescriptor::checked(
            f64::from(Amount::MIN)..=f64::from(Amount::MAX),
            FxParamUnit::Ratio,
            Some(FxParamMapping::Linear),
        )
        .ok_or(GlueCompressorError::ParameterDomain)?;
        let eighth_seconds = 30.0 / 120.0;
        Ok(Self {
            sample_rate: rate,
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
            eighth_seconds,
            dynamics: Dynamics::new(rate, eighth_seconds),
            parameters: [amount],
        })
    }

    /// The one immutable native domain, indexed by [`GlueCompressorParam::Amount`].
    #[must_use]
    pub fn parameters(&self) -> &[FxParamDescriptor] {
        &self.parameters
    }

    /// Retargets effective amount without a step in gain. Reaching zero discards
    /// detector and power history at the first bypass frame.
    ///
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

    /// Supplies session context before processing a block, including mid-release
    /// tempo changes. The new eighth-note release preserves the current envelope.
    ///
    /// # Errors
    /// Refuses non-finite BPM or values outside 1..=1000 without changing timing.
    pub fn set_tempo_bpm(&mut self, bpm: f64) -> Result<(), GlueCompressorError> {
        if !bpm.is_finite() || !(1.0..=1000.0).contains(&bpm) {
            return Err(GlueCompressorError::Tempo(bpm));
        }
        self.eighth_seconds = 30.0 / bpm;
        self.dynamics.retune(self.sample_rate, self.eighth_seconds);
        Ok(())
    }

    /// Largest compression attenuation in dB since the last call; consumes the report.
    #[must_use]
    pub fn take_gain_reduction_db(&mut self) -> f64 {
        self.dynamics.take_reduction_db()
    }

    /// Retunes timing while preserving the envelope, meter and loudness estimate.
    ///
    /// # Errors
    /// Refuses rates above the prepared maximum without changing state.
    pub fn retune(&mut self, rate: NonZeroU32) -> Result<(), GlueCompressorError> {
        if rate > self.max_rate {
            return Err(GlueCompressorError::SampleRate(rate));
        }
        self.sample_rate = rate;
        self.amount.update_sample_rate(rate);
        self.dynamics.retune(rate, self.eighth_seconds);
        Ok(())
    }

    /// Writes linked stereo compression. The first zero effective-amount frame
    /// copies every input bit, independently of residual detector state.
    /// Non-finite active frames become stereo silence without poisoning history.
    ///
    /// # Errors
    /// Refuses unequal lengths before changing output, timing or the meter.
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
            if amount == 0.0 {
                self.dynamics.bypass();
                *l = a;
                *r = b;
                continue;
            }
            let (a, b) = if a.is_finite() && b.is_finite() {
                (f64::from(a), f64::from(b))
            } else {
                (0.0, 0.0)
            };
            let peak = a.abs().max(b.abs());
            let gain = self.dynamics.gain(peak, (a * a + b * b) * 0.5, amount);
            let gain = if peak * gain > f64::from(f32::MAX) {
                f64::from(f32::MAX) / peak
            } else {
                gain
            };
            *l = (a * gain).to_f32().unwrap_or(0.0);
            *r = (b * gain).to_f32().unwrap_or(0.0);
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

    fn set(&mut self, change: FxParamChange) {
        let _ = Self::set(self, change);
    }

    fn tail_exhausted(&self) -> bool {
        true
    }

    fn update_sample_rate(&mut self, sample_rate: NonZeroU32) {
        let _ = self.retune(sample_rate);
    }
}
