use std::num::{NonZeroU32, NonZeroUsize};

use kithara_bufpool::{HasPool, PoolRegion};
use kithara_effects::{
    DeckEffect, FxPrepareError, FxSlot, LimiterConfig,
    chorus::ChorusConfig,
    delay::{DelayTime, Feedback, FeedbackDelayConfig, FeedbackHighPass},
    phaser::PhaserConfig,
    reverb::ReverbConfig,
};
use kithara_platform::sync::Arc;
use kithara_play::FxRackSnapshot;
use num_traits::AsPrimitive;

use super::{LimiterNode, MetronomeNode, metronome::MetronomeConfig};
use crate::{PlayError, consts};

/// The session's FX rack: one effect definition per slot, in slot order.
pub type FxRack<S> = Vec<Arc<dyn FxSlot<S>>>;

/// Number of FX slots in the canonical production group FX rack.
pub const PRODUCTION_FX_SLOTS: usize = 4;

/// Builds the canonical 4-slot production FX rack (`Reverb`, `FeedbackDelay`, `Chorus`, `Phaser`)
/// sized for sample rates up to `max_sample_rate`.
///
/// # Panics
/// Panics only if an internal compile-time delay bound invariant is broken.
#[must_use]
pub fn production_fx_rack<S: HasPool<f32> + 'static>(max_sample_rate: NonZeroU32) -> FxRack<S> {
    let max_delay_frames = usize::try_from(max_sample_rate.get())
        .unwrap_or(usize::MAX)
        .min(8_388_608);
    let capacity = NonZeroUsize::new(max_delay_frames)
        .expect("invariant: positive max_sample_rate clamped to DelayTime ceiling is non-zero");
    let max_delay: f64 = max_delay_frames.as_();
    let initial_delay = (f64::from(max_sample_rate.get()) * 0.375)
        .round()
        .clamp(f64::from(DelayTime::MIN), max_delay);
    let delay = FeedbackDelayConfig::builder()
        .capacity(capacity)
        .time(
            DelayTime::checked(initial_delay)
                .expect("invariant: clamped delay time lies within DelayTime bounds"),
        )
        .feedback(Feedback::checked(0.45).expect("invariant: 0.45 lies in Feedback bounds"))
        .high_pass(
            FeedbackHighPass::checked(120.0)
                .expect("invariant: 120.0 Hz lies in FeedbackHighPass bounds"),
        )
        .build()
        .expect("invariant: clamped initial delay time fits prepared capacity");
    vec![
        Arc::new(ReverbConfig::default()),
        Arc::new(delay),
        Arc::new(ChorusConfig::default()),
        Arc::new(PhaserConfig::default()),
    ]
}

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

    /// Initial parameter snapshot and declared domains of the session FX rack.
    pub(crate) fn fx_snapshot(&self) -> FxRackSnapshot {
        FxRackSnapshot::from_slots(self.fx_rack.iter().map(|slot| slot.parameters()).collect())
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
