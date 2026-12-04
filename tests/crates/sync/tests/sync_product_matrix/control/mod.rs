#[cfg(not(target_os = "android"))]
mod keylock;
mod laws;
mod reference;
mod sampling;
#[cfg(test)]
mod tests;

#[cfg(not(target_os = "android"))]
pub(super) use keylock::KeylockReference;
pub(super) use laws::{AppliedCurve, analytic_parts, applied_curves};
pub(super) use reference::{
    CONTROL_GAIN, DecodedCapture, DecodedRecorder, MixDeckInput, SourceSpeeds, capture,
    check_physical_mix, compare_pcm, physical_source_speed,
};
