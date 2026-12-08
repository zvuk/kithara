use std::num::NonZeroUsize;

use kithara_config::Config;
use kithara_dsp::delay::DelayError;
use num_traits::AsPrimitive;

use super::{DelayTime, Feedback, FeedbackHighPass};

/// The history a [`FeedbackDelay`](super::FeedbackDelay) is prepared with and
/// the parameters it starts at.
#[derive(Clone, Copy, Debug, PartialEq, Config)]
#[config(construction, validate_builder, patch(validate = Self::validated, error = DelayError), fields(get(copy)))]
#[non_exhaustive]
pub struct FeedbackDelayConfig {
    /// Frames of history each channel holds: the longest delay.
    capacity: NonZeroUsize,
    time: DelayTime,
    feedback: Feedback,
    high_pass: FeedbackHighPass,
}

impl FeedbackDelayConfig {
    fn validated(self) -> Result<Self, DelayError> {
        if f64::from(self.time) > self.capacity.get().as_() {
            return Err(DelayError::OutOfRange);
        }
        Ok(self)
    }
}
