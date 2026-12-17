use std::num::NonZeroU32;

use kithara_bufpool::{PoolError, PoolRegion};

use crate::{
    DeckEffect, chorus::ChorusError, glue_compressor::GlueCompressorError, phaser::PhaserError,
    reverb::ReverbError, sub_mono::SubMonoError,
};

/// An immutable definition that prepares a fresh processor for each deck.
pub trait FxSlot<S>: Send + Sync {
    /// Prepares the processor off the audio thread using session resources.
    ///
    /// # Errors
    /// Returns the effect's preparation error.
    fn prepare(
        &self,
        rate: NonZeroU32,
        max_rate: NonZeroU32,
        pools: &PoolRegion<S>,
    ) -> Result<Box<dyn DeckEffect>, FxPrepareError>;
}

/// Failure to prepare a deck processor from a rack slot.
#[derive(Clone, Debug, thiserror::Error)]
#[non_exhaustive]
pub enum FxPrepareError {
    #[error(transparent)]
    Pool(#[from] PoolError),
    #[error(transparent)]
    Reverb(ReverbError),
    #[error(transparent)]
    Chorus(ChorusError),
    #[error(transparent)]
    Phaser(#[from] PhaserError),
    #[error(transparent)]
    SubMono(#[from] SubMonoError),
    #[error(transparent)]
    GlueCompressor(#[from] GlueCompressorError),
}

impl From<ReverbError> for FxPrepareError {
    fn from(error: ReverbError) -> Self {
        match error {
            ReverbError::Pool(pool) => Self::Pool(pool),
            other => Self::Reverb(other),
        }
    }
}

impl From<ChorusError> for FxPrepareError {
    fn from(error: ChorusError) -> Self {
        match error {
            ChorusError::Pool(pool) => Self::Pool(pool),
            other => Self::Chorus(other),
        }
    }
}
