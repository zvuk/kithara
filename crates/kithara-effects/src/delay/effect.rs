use std::{
    f64::consts::FRAC_1_SQRT_2,
    num::{NonZeroU32, NonZeroUsize},
};

use kithara_bufpool::{HasPool, PoolError, PoolRegion};
use kithara_dsp::{
    delay::DelayLine,
    filter::{Response, SvfDesign},
};
use num_traits::{AsPrimitive, ToPrimitive};

use super::{DelayTime, Feedback, FeedbackDelayConfig, FeedbackHighPass, comb::FeedbackComb};
use crate::{DeckEffect, FxParamChange, FxParamDescriptor, FxParamMapping, FxParamUnit, consts};

/// Stereo deck FX delay: unfiltered first echo, then a Butterworth high-pass on each repeat.
/// Time/capacity count frames; time changes cross over 20 ms.
/// Retunes keep history and requested controls; ring-out ends the tail.
#[derive(Debug)]
pub struct FeedbackDelay {
    comb: FeedbackComb<{ consts::STEREO.get() }>,
    parameters: [FxParamDescriptor; 3],
    high_pass: FeedbackHighPass,
    sample_rate: NonZeroU32,
}

impl<S: HasPool<f32>> crate::FxSlot<S> for FeedbackDelayConfig {
    fn parameters(&self) -> Vec<crate::FxSlotParam> {
        let domains = parameter_domains(self.capacity());
        let values = [
            f64::from(self.time()),
            f64::from(f32::from(self.feedback())),
            f64::from(f32::from(self.high_pass())),
        ];
        domains
            .into_iter()
            .zip(values)
            .map(|(descriptor, initial)| {
                crate::FxSlotParam::checked(descriptor, initial)
                    .expect("validated delay config initial values fit declared domains")
            })
            .collect()
    }

    fn prepare(
        &self,
        rate: NonZeroU32,
        _: NonZeroU32,
        pools: &PoolRegion<S>,
    ) -> Result<Box<dyn DeckEffect>, crate::FxPrepareError> {
        Ok(Box::new(FeedbackDelay::new(rate, *self, pools)?))
    }
}

fn parameter_domains(capacity: NonZeroUsize) -> [FxParamDescriptor; 3] {
    let capacity: f64 = capacity.get().as_();
    [
        (
            f64::from(DelayTime::MIN)..=capacity.min(f64::from(DelayTime::MAX)),
            FxParamUnit::Frames,
            FxParamMapping::Linear,
        ),
        (
            f64::from(f32::from(Feedback::MIN))..=f64::from(f32::from(Feedback::MAX)),
            FxParamUnit::Ratio,
            FxParamMapping::Linear,
        ),
        (
            f64::from(f32::from(FeedbackHighPass::MIN))
                ..=f64::from(f32::from(FeedbackHighPass::MAX)),
            FxParamUnit::Hertz,
            FxParamMapping::Log,
        ),
    ]
    .map(|(range, unit, mapping)| {
        FxParamDescriptor::checked(range, unit, Some(mapping)).expect("prepared parameter domain")
    })
}

impl FeedbackDelay {
    /// Prepares the delay `config` asks for, its history taken from `pools`.
    ///
    /// # Errors
    /// [`PoolError`] when the history does not fit `pools`.
    ///
    /// # Panics
    /// If an internally declared parameter domain violates its checked bounds, or
    /// `config` was not built through its validating builder.
    pub fn new<S: HasPool<f32>>(
        sample_rate: NonZeroU32,
        config: FeedbackDelayConfig,
        pools: &PoolRegion<S>,
    ) -> Result<Self, PoolError> {
        let parameters = parameter_domains(config.capacity());
        let line = DelayLine::new(consts::STEREO, config.capacity(), pools)?;
        let tap = line
            .tap(f64::from(config.time()))
            .expect("invariant: config validates time against capacity");
        let comb = FeedbackComb::new(
            line,
            tap,
            cross_frames(sample_rate),
            high_pass(sample_rate, config.high_pass()),
            f32::from(config.feedback()),
        );
        Ok(Self {
            comb,
            parameters,
            sample_rate,
            high_pass: config.high_pass(),
        })
    }

    /// Requested cutoff, retained when the design saturates at a lower rate.
    #[must_use]
    pub fn high_pass(&self) -> FeedbackHighPass {
        self.high_pass
    }

    fn tune(&mut self, cutoff: FeedbackHighPass) {
        self.comb.retune(high_pass(self.sample_rate, cutoff));
        self.high_pass = cutoff;
    }
}

impl DeckEffect for FeedbackDelay {
    fn parameters(&self) -> &[FxParamDescriptor] {
        &self.parameters
    }

    fn process(&mut self, input: [&[f32]; 2], mut wet: [&mut [f32]; 2]) {
        let frames = input
            .iter()
            .map(|plane| plane.len())
            .chain(wet.iter().map(|plane| plane.len()))
            .min()
            .unwrap_or(0);
        if self.comb.process(&input, &mut wet, 0..frames).is_err() {
            for plane in &mut wet {
                plane.fill(0.0);
            }
        }
    }

    fn set(&mut self, change: FxParamChange) {
        match change.index {
            0 => {
                if let Some(delay) = DelayTime::checked(change.value)
                    .and_then(|time| self.comb.tap(f64::from(time)).ok())
                {
                    self.comb.retime(delay);
                }
            }
            1 => {
                if let Some(feedback) = change.value.to_f32().and_then(Feedback::checked) {
                    self.comb.set_gain(f32::from(feedback));
                }
            }
            2 => {
                if let Some(cutoff) = change.value.to_f32().and_then(FeedbackHighPass::checked) {
                    self.tune(cutoff);
                }
            }
            _ => {}
        }
    }

    /// Keeps the history, the delay time in frames and the feedback, and
    /// retunes the high-pass, the cross length and the tail window to
    /// `sample_rate`; only the design cutoff saturates at the DSP ceiling.
    /// A cross already past its new length ends here.
    fn update_sample_rate(&mut self, sample_rate: NonZeroU32) {
        if sample_rate == self.sample_rate {
            return;
        }
        self.sample_rate = sample_rate;
        self.comb.set_cross(cross_frames(sample_rate));
        self.tune(self.high_pass);
    }

    delegate::delegate! {
        to self.comb {
            #[call(rung_out)]
            fn tail_exhausted(&self) -> bool;
        }
    }
}

fn cross_frames(sample_rate: NonZeroU32) -> NonZeroUsize {
    (f64::from(sample_rate.get()) * consts::DELAY_RAMP_SECONDS)
        .round()
        .to_usize()
        .and_then(NonZeroUsize::new)
        .unwrap_or(NonZeroUsize::MIN)
}

fn high_pass(sample_rate: NonZeroU32, cutoff: FeedbackHighPass) -> SvfDesign {
    let cutoff = f64::from(f32::from(cutoff)).min(SvfDesign::max_cutoff(sample_rate));
    SvfDesign::new(sample_rate, cutoff, FRAC_1_SQRT_2, Response::HighPass)
        .expect("bounded Butterworth design")
}
