use core::num::NonZeroU32;

use kithara_dsp::param::SmoothedParam64;
use num_traits::ToPrimitive;

use super::Ceiling;
use crate::consts;

/// Frame-by-frame limiter ceiling moving toward its target. Holds each
/// [`PeakLimiter`](super::PeakLimiter) output frame under this ceiling.
/// It moves in decibels, so a step near the lowest
/// ceiling takes as long and moves as smoothly as one near full scale.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CeilingGlide {
    /// The natural logarithm of the ceiling.
    level: SmoothedParam64,
    target: Ceiling,
}

impl CeilingGlide {
    /// A glide resting at `ceiling` at `sample_rate`.
    #[must_use]
    pub fn new(ceiling: Ceiling, sample_rate: NonZeroU32) -> Self {
        Self {
            level: SmoothedParam64::new(
                Self::logarithm(ceiling),
                Self::logarithm(Ceiling::MAX) - Self::logarithm(Ceiling::MIN),
                consts::LIMITER_TRANSITION,
                sample_rate,
            ),
            target: ceiling,
        }
    }

    /// Move toward `ceiling` from the next frame on.
    pub fn set(&mut self, ceiling: Ceiling) {
        self.target = ceiling;
        self.level.set_value(Self::logarithm(ceiling));
    }

    /// The ceiling while it rests; `None` while it moves.
    #[must_use]
    pub fn settled(&self) -> Option<f32> {
        let target = f32::from(self.target);
        self.level.has_settled().then_some(target)
    }

    pub(super) fn settled_f64(&self) -> Option<f64> {
        self.level
            .has_settled()
            .then(|| f64::from(f32::from(self.target)))
    }

    /// The ceiling over the next frame.
    pub fn step(&mut self) -> f32 {
        if !self.level.has_settled() {
            self.level.next_smoothed();
            self.level.settle();
        }
        self.current()
    }

    pub(super) fn step_f64(&mut self) -> f64 {
        if !self.level.has_settled() {
            self.level.next_smoothed();
            self.level.settle();
        }
        self.current_f64()
    }

    delegate::delegate! {
        to self.level {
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

    pub(super) fn current_f64(&self) -> f64 {
        self.settled_f64()
            .unwrap_or_else(|| self.level.current_value().exp())
    }

    fn current(&self) -> f32 {
        self.settled().unwrap_or_else(|| {
            self.level
                .current_value()
                .exp()
                .to_f32()
                .unwrap_or_else(|| f32::from(self.target))
        })
    }

    /// The natural logarithm of `ceiling`, the scale the glide moves on.
    fn logarithm(ceiling: Ceiling) -> f64 {
        f64::from(f32::from(ceiling)).ln()
    }
}
