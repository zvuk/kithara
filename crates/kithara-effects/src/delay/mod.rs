mod comb;
#[cfg(test)]
mod comb_tests;
mod config;
mod effect;
mod error;
mod param;
mod typed;

pub use config::FeedbackDelayConfig;
pub use effect::FeedbackDelay;
pub(crate) use effect::delay_ramp_frames;
use error::CombError;
pub use param::{DelayTime, Feedback, FeedbackHighPass};
