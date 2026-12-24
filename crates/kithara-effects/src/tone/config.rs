use std::num::NonZeroU32;

use kithara_bufpool::PoolRegion;

use super::effect::{Tone, parameter_domains};
use crate::{DeckEffect, FxPrepareError, FxSlot, FxSlotParam, consts};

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
