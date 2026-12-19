use std::num::NonZeroU32;

use bon::bon;
use kithara_bufpool::PoolRegion;

use super::{
    BANDS, BandLevelWriter,
    effect::{GraphicEq, parameter_domains},
};
use crate::{DeckEffect, FxPrepareError, FxSlot, FxSlotParam};

/// Definition of a stereo graphic EQ. Its preamp and ten band gains start at
/// 0 dB. With a level writer, each processor it prepares measures its band
/// peaks into that writer.
#[derive(Clone, Debug, Default)]
#[non_exhaustive]
pub struct GraphicEqConfig {
    levels: Option<BandLevelWriter>,
}

#[bon]
impl GraphicEqConfig {
    #[builder(builder_type(vis = "pub"), start_fn(name = builder, vis = "pub"), finish_fn(vis = "pub"))]
    const fn new(levels: Option<BandLevelWriter>) -> Self {
        Self { levels }
    }
}

impl<S> FxSlot<S> for GraphicEqConfig {
    /// The preamp at index 0, then the band gains in ascending frequency order.
    fn parameters(&self) -> Vec<FxSlotParam> {
        FxSlotParam::from_domains(parameter_domains(), [0.0; BANDS + 1])
    }

    fn prepare(
        &self,
        rate: NonZeroU32,
        _: NonZeroU32,
        _: &PoolRegion<S>,
    ) -> Result<Box<dyn DeckEffect>, FxPrepareError> {
        Ok(Box::new(GraphicEq::try_new(rate, self.levels.clone())?))
    }
}
