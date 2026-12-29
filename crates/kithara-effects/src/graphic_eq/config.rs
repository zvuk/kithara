use std::num::NonZeroU32;

use kithara_bufpool::PoolRegion;
use kithara_dsp::StatefulSample;
use kithara_signal::Sample;

use super::effect::{GraphicEq, bands, parameter_domains};
use crate::{DeckEffect, FxPrepareError, FxSlot, FxSlotParam, TypedSlot, consts, eq::TypedCascade};

/// Definition of a stereo graphic EQ. Its preamp and ten band gains start at
/// 0 dB.
#[derive(Clone, Copy, Debug, Default)]
#[non_exhaustive]
pub struct GraphicEqConfig;

impl<S> FxSlot<S> for GraphicEqConfig {
    /// The preamp at index 0, then the band gains in ascending frequency order.
    fn parameters(&self) -> Vec<FxSlotParam> {
        FxSlotParam::from_domains(parameter_domains(), [0.0; consts::GRAPHIC_EQ_BANDS + 1])
    }

    fn prepare(
        &self,
        rate: NonZeroU32,
        _: NonZeroU32,
        _: &PoolRegion<S>,
    ) -> Result<Box<dyn DeckEffect>, FxPrepareError> {
        Ok(Box::new(GraphicEq::new(rate)))
    }
}

impl<S, T> FxSlot<S, Sample<T>> for TypedSlot<T, GraphicEqConfig>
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
