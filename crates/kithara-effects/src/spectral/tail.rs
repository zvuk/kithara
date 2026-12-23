use std::num::NonZeroU32;

use num_traits::ToPrimitive;

use super::{Longest, SpectralDelayError};
use crate::{consts, delay::Feedback};

/// Convert the complete decay horizon to sample frames without hop rounding.
///
/// The horizon covers the analysis delay, the synthesis window that spreads
/// every delayed hop, and the bin delays of all repeats.
pub(super) fn tail_frames(
    latency: usize,
    longest: Longest,
    rate: NonZeroU32,
    feedback: Feedback,
) -> Result<u64, SpectralDelayError> {
    let latency = latency.to_u64().ok_or(SpectralDelayError::Geometry(rate))?;
    let repeats = tail_repeats(feedback)
        .to_f64()
        .ok_or(SpectralDelayError::Geometry(rate))?;
    let body = (f64::from(longest) * f64::from(rate.get()) * repeats)
        .ceil()
        .to_u64()
        .ok_or(SpectralDelayError::Geometry(rate))?;
    latency
        .checked_add(latency)
        .and_then(|window| window.checked_add(body))
        .ok_or(SpectralDelayError::Geometry(rate))
}

fn tail_repeats(feedback: Feedback) -> u64 {
    let gain = f64::from(f32::from(feedback));
    if gain <= 0.0 {
        return 1;
    }
    let ratio = consts::SPECTRAL_TAIL_FLOOR.ln() / gain.ln();
    ratio.ceil().to_u64().unwrap_or(1).max(1)
}
