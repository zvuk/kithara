//! Encoder-delay resolution in decoded PCM frames.

use measurement::{DelayHead, measure};
pub use types::{
    DelayLevel, DelayProfile, DelayReason, DiscoveryFailure, EncoderDelay, EncoderDelays,
};

mod measurement;
mod resolve;
mod types;

#[cfg(test)]
mod resolution_tests;
#[cfg(test)]
mod tests;
