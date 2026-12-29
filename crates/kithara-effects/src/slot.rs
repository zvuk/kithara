use std::{marker::PhantomData, num::NonZeroU32};

use kithara_bufpool::{PoolError, PoolRegion};

use crate::{
    DeckEffect, FxChoices, FxParamDescriptor, MasterFx, chorus::ChorusError,
    glue_compressor::GlueCompressorError, limiter::LimiterError, phaser::PhaserError,
    reverb::ReverbError, saturator::SaturatorError, spectral::SpectralDelayError,
    sub_mono::SubMonoError,
};

/// One declared parameter of a rack slot: its immutable domain and initial value.
#[derive(Clone, Debug, PartialEq, fieldwork::Fieldwork)]
#[fieldwork(opt_in, get)]
#[non_exhaustive]
pub struct FxSlotParam {
    #[field(get)]
    descriptor: FxParamDescriptor,
    #[field(get, copy)]
    initial: f64,
}

impl FxSlotParam {
    /// Checks that `initial` belongs to `descriptor`.
    #[must_use]
    pub fn checked(descriptor: FxParamDescriptor, initial: f64) -> Option<Self> {
        descriptor.contains(initial).then_some(Self {
            descriptor,
            initial,
        })
    }

    pub(crate) fn from_domains<const N: usize>(
        domains: [FxParamDescriptor; N],
        values: [f64; N],
    ) -> Vec<Self> {
        domains
            .into_iter()
            .zip(values)
            .map(|(d, v)| {
                Self::checked(d, v).expect("invariant: config value fits declared domain")
            })
            .collect()
    }
}

/// Binds a slot to the unpacked DSP history of PCM representation `T`.
/// Use `StatefulSample::input` at graph entry and `output` at graph exit.
/// Adjacent effects share the same working planes.
#[derive(Clone, Copy, Debug)]
#[non_exhaustive]
pub struct TypedSlot<T, C> {
    pub(crate) config: C,
    sample: PhantomData<fn() -> T>,
}

impl<T, C> TypedSlot<T, C> {
    /// Selects the representation before preparation.
    #[must_use]
    pub const fn new(config: C) -> Self {
        Self {
            config,
            sample: PhantomData,
        }
    }
}

/// An immutable definition that prepares a fresh processor for each deck,
/// shared send or master chain position it serves.
pub trait FxSlot<S, W: crate::EffectFormat = f32>: Send + Sync {
    /// The processors this slot lets the user choose from, or `None` when its
    /// processor is fixed.
    fn choices(&self) -> Option<FxChoices> {
        None
    }

    /// Declared parameter domains and starting values of this slot, in index order.
    fn parameters(&self) -> Vec<FxSlotParam> {
        Vec::new()
    }

    /// Declared parameter domains and starting values of this slot for `rate`, in index order.
    ///
    /// These restate the schema [`Self::parameters`] declares: a session refuses
    /// to activate a slot whose negotiated parameters differ from it.
    fn parameters_at(&self, _rate: NonZeroU32) -> Vec<FxSlotParam> {
        self.parameters()
    }

    /// Prepares the processor off the audio thread using session resources.
    ///
    /// # Errors
    /// Returns the effect's preparation error.
    fn prepare(
        &self,
        rate: NonZeroU32,
        max_rate: NonZeroU32,
        pools: &PoolRegion<S>,
    ) -> Result<Box<dyn DeckEffect<W>>, FxPrepareError>;
}

/// Failure to prepare a deck processor from a rack slot.
#[derive(Clone, Debug, thiserror::Error)]
#[non_exhaustive]
pub enum FxPrepareError {
    #[error(transparent)]
    Stateful(#[from] kithara_dsp::filter::StatefulError),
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
    Saturator(#[from] SaturatorError),
    #[error("FX slot {slot} declared parameters disagree with prepared processor")]
    ParameterMismatch { slot: usize },
    #[error("FX choice {choice:?} parameters disagree with prepared processor")]
    ChoiceMismatch { choice: MasterFx },
    #[error(transparent)]
    GlueCompressor(#[from] GlueCompressorError),
    #[error(transparent)]
    SpectralDelay(SpectralDelayError),
    #[error(transparent)]
    Limiter(LimiterError),
}

impl From<LimiterError> for FxPrepareError {
    fn from(error: LimiterError) -> Self {
        match error {
            LimiterError::Pool(pool) => Self::Pool(pool),
            other => Self::Limiter(other),
        }
    }
}

impl From<SpectralDelayError> for FxPrepareError {
    fn from(error: SpectralDelayError) -> Self {
        match error {
            SpectralDelayError::Pool(pool) => Self::Pool(pool),
            other => Self::SpectralDelay(other),
        }
    }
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
