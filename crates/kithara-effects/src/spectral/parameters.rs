use kithara_derive::Ranged;

use super::SpectralDelayError;
use crate::{
    FxParamDescriptor, FxParamMapping, FxParamUnit, deck_effect::checked_domains, delay::Feedback,
};

/// Longest per-bin delay in seconds.
#[derive(Clone, Copy, Debug, PartialEq, PartialOrd, Ranged)]
#[ranged(min = 0.001, max = 2.0, default = 0.25)]
pub struct Longest(f64);

/// Delay tilt from lows last through equal times to highs last.
#[derive(Clone, Copy, Debug, PartialEq, PartialOrd, Ranged)]
#[ranged(min = -1.0, max = 1.0, default = 0.0)]
pub struct Tilt(f32);

/// Parameter identities in the effect's declared descriptor order.
#[derive(Clone, Copy, Debug)]
pub(super) enum SpectralParam {
    Longest,
    Tilt,
    Feedback,
}

impl TryFrom<usize> for SpectralParam {
    type Error = ();

    fn try_from(index: usize) -> Result<Self, Self::Error> {
        [Self::Longest, Self::Tilt, Self::Feedback]
            .get(index)
            .copied()
            .ok_or(())
    }
}

pub(super) fn parameter_domains(
    max_delay: Longest,
) -> Result<[FxParamDescriptor; 3], SpectralDelayError> {
    checked_domains([
        (
            f64::from(Longest::MIN)..=f64::from(max_delay),
            FxParamUnit::Seconds,
            FxParamMapping::Log,
        ),
        (
            f64::from(f32::from(Tilt::MIN))..=f64::from(f32::from(Tilt::MAX)),
            FxParamUnit::Ratio,
            FxParamMapping::Linear,
        ),
        (
            f64::from(f32::from(Feedback::MIN))..=f64::from(f32::from(Feedback::MAX)),
            FxParamUnit::Ratio,
            FxParamMapping::Linear,
        ),
    ])
    .ok_or(SpectralDelayError::ParameterDomain)
}
