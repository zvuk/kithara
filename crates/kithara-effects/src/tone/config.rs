use std::num::NonZeroU32;

use kithara_bufpool::PoolRegion;
use kithara_dsp::StatefulSample;
use kithara_signal::Sample;

use super::effect::{Tone, bands, parameter_domains};
use crate::{DeckEffect, FxPrepareError, FxSlot, FxSlotParam, TypedSlot, consts, eq::TypedCascade};

/// Definition of a stereo three-band tone control. Its LOW, MID and HIGH
/// gains start at unity.
#[derive(Clone, Copy, Debug, Default)]
#[non_exhaustive]
pub struct ToneConfig;

impl<S> FxSlot<S> for ToneConfig {
    /// The gains of LOW, MID and HIGH as amplitude ratios.
    fn parameters(&self) -> Vec<FxSlotParam> {
        FxSlotParam::from_domains(parameter_domains(), [1.0; consts::TONE_BANDS])
    }

    fn prepare(
        &self,
        rate: NonZeroU32,
        _: NonZeroU32,
        _: &PoolRegion<S>,
    ) -> Result<Box<dyn DeckEffect>, FxPrepareError> {
        Ok(Box::new(Tone::new(rate)))
    }
}

impl<S, T> FxSlot<S, Sample<T>> for TypedSlot<T, ToneConfig>
where
    T: StatefulSample,
    T::History: Send + PartialEq + num_traits::ToPrimitive,
{
    fn parameters(&self) -> Vec<FxSlotParam> {
        FxSlot::<S>::parameters(&self.config)
    }

    fn prepare(
        &self,
        rate: NonZeroU32,
        _: NonZeroU32,
        _: &PoolRegion<S>,
    ) -> Result<Box<dyn DeckEffect<Sample<T>>>, FxPrepareError> {
        let cascade = TypedCascade::<T, _>::new(rate, bands(), parameter_domains());
        Ok(Box::new(cascade))
    }
}
