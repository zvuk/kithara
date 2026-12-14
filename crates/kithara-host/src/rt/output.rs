use std::num::NonZeroU32;

use kithara_bufpool::{HasPool, PoolRegion};
use kithara_effects::{DeckEffect, FxPrepareError, FxSlot, LimiterConfig};
use kithara_platform::sync::Arc;
use num_traits::AsPrimitive;

use super::{LimiterNode, MetronomeNode, metronome::MetronomeConfig};
use crate::{PlayError, consts};

/// The session's FX rack: one effect definition per slot, in slot order.
pub(crate) type FxRack<S> = Vec<Arc<dyn FxSlot<S>>>;

/// The session output chain: the FX rack whose slots every deck and the
/// session's sends are built from, then after the mix the limiter and the
/// metronome whose click ducks the limited signal under it. Its processors
/// take their storage from the one region the chain holds.
#[derive_where::derive_where(Debug)]
#[derive(fieldwork::Fieldwork)]
#[fieldwork(opt_in, get)]
pub(crate) struct SessionOutput<S> {
    pub(crate) pools: PoolRegion<S>,
    limiter: LimiterConfig,
    #[derive_where(skip)]
    fx_rack: FxRack<S>,
    #[field(get, copy, vis = "pub(crate)")]
    max_sample_rate: NonZeroU32,
}

impl<S> SessionOutput<S> {
    /// The output chain a session starts with, storing into the pool region.
    pub(crate) fn new(
        limiter: LimiterConfig,
        fx_rack: FxRack<S>,
        max_sample_rate: NonZeroU32,
        sample_rate: NonZeroU32,
        pools: PoolRegion<S>,
    ) -> Result<Self, PlayError> {
        if max_sample_rate > consts::MAX_SAMPLE_RATE_CEILING {
            return Err(PlayError::InvalidParameter {
                name: "max_sample_rate".into(),
                value: max_sample_rate.get().as_(),
            });
        }
        let output = Self {
            pools,
            limiter,
            fx_rack,
            max_sample_rate,
        };
        output.check_sample_rate(sample_rate)?;
        Ok(output)
    }

    /// Checks a requested rate against the maximum this output chain serves.
    pub(crate) fn check_sample_rate(&self, sample_rate: NonZeroU32) -> Result<(), PlayError> {
        if sample_rate <= self.max_sample_rate {
            Ok(())
        } else {
            Err(PlayError::InvalidParameter {
                name: "sample_rate".into(),
                value: sample_rate.get().as_(),
            })
        }
    }

    /// The number of rack slots.
    pub(crate) fn fx_slots(&self) -> usize {
        self.fx_rack.len()
    }

    /// One processor per rack slot, in slot order, prepared at `rate` with
    /// storage for every rate a session serves.
    pub(crate) fn prepare_fx(
        &self,
        rate: NonZeroU32,
    ) -> Result<Vec<Box<dyn DeckEffect>>, FxPrepareError>
    where
        S: HasPool<f32>,
    {
        self.fx_rack
            .iter()
            .map(|slot| slot.prepare(rate, self.max_sample_rate, &self.pools))
            .collect()
    }

    /// The limiter, its lookahead storage for every rate a session serves taken
    /// once when its processor is built.
    pub(crate) fn limiter(&self) -> LimiterNode<S> {
        LimiterNode::new(self.limiter, self.max_sample_rate, self.pools.clone())
    }

    /// The metronome whose click `config` shapes, under the limiter's ceiling
    /// and trailing by its lookahead, its delay storage for every rate a
    /// session serves taken once when its processor is built.
    pub(crate) fn metronome(&self, config: MetronomeConfig) -> MetronomeNode<S> {
        MetronomeNode::new(
            config,
            self.limiter,
            self.max_sample_rate,
            self.pools.clone(),
        )
    }
}
