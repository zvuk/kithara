use core::num::NonZeroU32;

use kithara_dsp::param::SmoothedParam64;
use num_traits::ToPrimitive;

use super::Ceiling;
use crate::consts;

/// A limiter ceiling on its way to its target, frame by frame: the ceiling a
/// [`PeakLimiter`](super::PeakLimiter) holds each output frame under, for any
/// signal that follows it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CeilingGlide {
    value: SmoothedParam64,
    target: Ceiling,
}

impl CeilingGlide {
    /// A glide resting at `ceiling` at `sample_rate`.
    #[must_use]
    pub fn new(ceiling: Ceiling, sample_rate: NonZeroU32) -> Self {
        let span = f32::from(Ceiling::MAX) - f32::from(Ceiling::MIN);
        Self {
            value: SmoothedParam64::new(
                f64::from(f32::from(ceiling)),
                f64::from(span),
                consts::LIMITER_TRANSITION,
                sample_rate,
            ),
            target: ceiling,
        }
    }

    /// Move toward `ceiling` from the next frame on.
    pub fn set(&mut self, ceiling: Ceiling) {
        self.target = ceiling;
        self.value.set_value(f64::from(f32::from(ceiling)));
    }

    /// The ceiling while it rests; `None` while it moves.
    #[must_use]
    pub fn settled(&self) -> Option<f32> {
        self.value.has_settled().then(|| self.current())
    }

    /// The ceiling over the next frame.
    pub fn step(&mut self) -> f32 {
        if !self.value.has_settled() {
            self.value.next_smoothed();
            self.value.settle();
        }
        self.current()
    }

    delegate::delegate! {
        to self.value {
            /// Rest at the target at once.
            #[call(reset_to_target)]
            pub fn finish(&mut self);
            /// Keep the glide's time at `sample_rate`.
            #[call(update_sample_rate)]
            pub fn retune(&mut self, sample_rate: NonZeroU32);
        }
    }

    /// The lowest ceiling the frames before the next [`set`](Self::set) can hold.
    pub(super) fn lowest(&self) -> f32 {
        self.current().min(f32::from(self.target))
    }

    fn current(&self) -> f32 {
        self.value
            .current_value()
            .to_f32()
            .unwrap_or_else(|| f32::from(self.target))
    }
}
