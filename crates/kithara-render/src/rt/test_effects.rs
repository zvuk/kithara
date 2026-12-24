//! Effects the render tests run through the FX units.

use std::num::{NonZeroU32, NonZeroUsize};

use kithara_effects::{
    DeckEffect, FxParamChange, FxParamDescriptor, FxPrepareError, FxSlot,
    delay::{DelayTime, Feedback, FeedbackDelayConfig, FeedbackHighPass},
};
use kithara_platform::sync::{Arc, Mutex};
use num_traits::ToPrimitive;

use crate::test_pools::{Pools, TestPools, pools};

/// The left input an effect has heard, in order.
pub(crate) type Heard = Arc<Mutex<Vec<f32>>>;

/// Frames a route transition takes at 44.1 kHz: 5 ms, rounded up.
pub(crate) const TRANSITION: usize = 221;

pub(crate) fn heard() -> Heard {
    Arc::new(Mutex::new(Vec::new()))
}

/// A memoryless effect whose wet signal is its input times `gain`; it keeps
/// the left input it hears.
#[derive(Clone)]
pub(crate) struct Scaled {
    gain: f32,
    heard: Heard,
}

pub(crate) fn prepare(slot: &dyn FxSlot<TestPools>) -> Box<dyn DeckEffect> {
    let rate = NonZeroU32::new(44_100).expect("fixture rate");
    slot.prepare(rate, rate, &pools())
        .expect("test processor fits")
}

impl Scaled {
    pub(crate) fn boxed(gain: f32, heard: &Heard) -> Box<dyn DeckEffect> {
        prepare(&Self {
            gain,
            heard: heard.clone(),
        })
    }
}

impl FxSlot<TestPools> for Scaled {
    fn prepare(
        &self,
        _: NonZeroU32,
        _: NonZeroU32,
        _: &Pools,
    ) -> Result<Box<dyn DeckEffect>, FxPrepareError> {
        Ok(Box::new(self.clone()))
    }
}

impl DeckEffect for Scaled {
    fn parameters(&self) -> &[FxParamDescriptor] {
        &[]
    }

    fn process(&mut self, input: [&[f32]; 2], wet: [&mut [f32]; 2]) {
        self.heard.lock().extend_from_slice(input[0]);
        for (input, wet) in input.into_iter().zip(wet) {
            for (sample, out) in input.iter().zip(wet) {
                *out = self.gain * *sample;
            }
        }
    }

    fn reset(&mut self) {}

    fn set(&mut self, _: FxParamChange) {}

    fn tail_exhausted(&self) -> bool {
        true
    }

    fn update_sample_rate(&mut self, _: NonZeroU32) {}
}

/// A delay of `time` frames at 44.1 kHz feeding `feedback` of each echo back.
pub(crate) fn feedback_delay(time: usize, feedback: f32) -> Box<dyn DeckEffect> {
    prepare(
        &FeedbackDelayConfig::builder()
            .capacity(NonZeroUsize::new(2048).expect("capacity"))
            .time(DelayTime::checked(time.to_f64().expect("frames")).expect("a delay time"))
            .feedback(Feedback::checked(feedback).expect("a feedback"))
            .high_pass(FeedbackHighPass::MIN)
            .build()
            .expect("initial delay fits its capacity"),
    )
}
