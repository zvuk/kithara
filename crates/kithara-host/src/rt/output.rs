use std::num::{NonZeroU32, NonZeroUsize};

use firewheel::node::NodeID;
use kithara_bufpool::{HasPool, PoolRegion};
use kithara_effects::{
    DeckEffect, FxPrepareError, FxSlot, FxSlotParam, LimiterConfig, MasterFx, MasterSlot, Switch,
    chorus::ChorusConfig,
    delay::{DelayTime, Feedback, FeedbackDelayConfig, FeedbackHighPass},
    glue_compressor::GlueCompressorConfig,
    graphic_eq::GraphicEqConfig,
    phaser::PhaserConfig,
    reverb::ReverbConfig,
    saturator::SaturatorConfig,
    spectral::{Longest, SpectralDelayConfig},
    sub_mono::SubMonoConfig,
    tone::ToneConfig,
};
use kithara_platform::sync::Arc;
use kithara_play::{FxRackSnapshot, FxSlotSnapshot};
use num_traits::AsPrimitive;

use super::{LimiterNode, LimiterReduction, MetronomeNode, SessionLimiter};
use crate::{HostSettings, PlayError, consts};

pub type FxRack<S> = Vec<Arc<dyn FxSlot<S>>>;

struct ProductionDelaySlot {
    capacity: NonZeroUsize,
    feedback: Feedback,
    high_pass: FeedbackHighPass,
    initial_rate: NonZeroU32,
}

impl ProductionDelaySlot {
    fn config_at(&self, rate: NonZeroU32) -> FeedbackDelayConfig {
        let max_d: f64 = self.capacity.get().as_();
        let raw_init = (f64::from(rate.get()) * 0.375).round();
        let init = raw_init.clamp(f64::from(DelayTime::MIN), max_d);
        let time = DelayTime::checked(init).expect("invariant: clamped delay time");
        FeedbackDelayConfig::builder()
            .capacity(self.capacity)
            .time(time)
            .feedback(self.feedback)
            .high_pass(self.high_pass)
            .build()
            .expect("invariant: clamped initial delay time fits prepared capacity")
    }
}

impl<S: HasPool<f32>> FxSlot<S> for ProductionDelaySlot {
    fn parameters(&self) -> Vec<FxSlotParam> {
        FxSlot::<S>::parameters(&self.config_at(self.initial_rate))
    }

    fn parameters_at(&self, rate: NonZeroU32) -> Vec<FxSlotParam> {
        FxSlot::<S>::parameters(&self.config_at(rate))
    }

    fn prepare(
        &self,
        rate: NonZeroU32,
        max_rate: NonZeroU32,
        pools: &PoolRegion<S>,
    ) -> Result<Box<dyn DeckEffect>, FxPrepareError> {
        FxSlot::<S>::prepare(&self.config_at(rate), rate, max_rate, pools)
    }
}

/// Builds the canonical 5-slot production FX rack
/// (`Reverb`, `FeedbackDelay`, `Chorus`, `Phaser`, `SpectralDelay`)
/// tuned to `sample_rate`. Delay storage and spectral history are sized
/// for sample rates up to `max_sample_rate`.
///
/// # Panics
/// Panics only if an internal compile-time delay bound invariant is broken.
#[must_use]
pub fn production_fx_rack<S: HasPool<f32> + 'static>(
    sample_rate: NonZeroU32,
    max_sample_rate: NonZeroU32,
) -> FxRack<S> {
    let cap_n = usize::try_from(max_sample_rate.get())
        .unwrap_or(usize::MAX)
        .min(8_388_608);
    let capacity = NonZeroUsize::new(cap_n).expect("invariant: positive max_sample_rate");
    let feedback = Feedback::checked(0.45).expect("invariant: 0.45 lies in Feedback");
    let high_pass =
        FeedbackHighPass::checked(120.0).expect("invariant: 120.0 Hz lies in FeedbackHighPass");
    let delay = ProductionDelaySlot {
        capacity,
        feedback,
        high_pass,
        initial_rate: sample_rate,
    };
    vec![
        Arc::new(ReverbConfig::default()),
        Arc::new(delay),
        Arc::new(ChorusConfig::default()),
        Arc::new(PhaserConfig::default()),
        Arc::new(production_spectral_slot(max_sample_rate)),
    ]
}

/// Builds the spectral slot with the history budget that `max_sample_rate` allows.
fn production_spectral_slot(max_sample_rate: NonZeroU32) -> SpectralDelayConfig {
    let budget = consts::PRODUCTION_SPECTRAL_BYTES;
    let share = u64::try_from(budget)
        .unwrap_or(u64::MAX)
        .saturating_mul(u64::from(consts::DEFAULT_MAX_SAMPLE_RATE.get()))
        / u64::from(max_sample_rate.get());
    let bytes = usize::try_from(share).unwrap_or(usize::MAX).min(budget);
    let max_delay = SpectralDelayConfig::max_delay_fitting(bytes, max_sample_rate);
    let longest = if max_delay < Longest::DEFAULT {
        max_delay
    } else {
        Longest::DEFAULT
    };
    SpectralDelayConfig::builder()
        .max_delay(max_delay)
        .longest(longest)
        .build()
        .expect("invariant: a fitted history is a valid configuration")
}

/// Builds the production master chain, all switched off: four assignable slots,
/// then the graphic EQ behind its own switch. Every slot offers the built-in
/// processors in menu order, and the slots start with one of each in that order.
#[must_use]
pub fn production_master_fx<S: 'static>() -> FxRack<S> {
    let slot = |initial| -> Arc<dyn FxSlot<S>> {
        Arc::new(
            MasterSlot::new(initial)
                .offer(MasterFx::Sub, SubMonoConfig::default())
                .offer(MasterFx::Tone, ToneConfig::default())
                .offer(MasterFx::Glue, GlueCompressorConfig::default())
                .offer(MasterFx::Drive, SaturatorConfig::default()),
        )
    };
    vec![
        slot(MasterFx::Sub),
        slot(MasterFx::Tone),
        slot(MasterFx::Glue),
        slot(MasterFx::Drive),
        Arc::new(Switch::new(GraphicEqConfig::default())),
    ]
}

/// The session output chain. It holds the FX rack whose slots every deck
/// and session send build from. On the mix follow the master chain,
/// limiter, and metronome ducking the limited signal. Processors take
/// storage from the chain's single region.
#[derive_where::derive_where(Debug)]
#[derive(fieldwork::Fieldwork)]
#[fieldwork(opt_in, get)]
pub(crate) struct SessionOutput<S> {
    pub(crate) pools: PoolRegion<S>,
    /// The session `MasterNode`, when an output chain exists.
    pub(crate) master_node_id: Option<NodeID>,
    limiter: LimiterConfig,
    #[derive_where(skip)]
    fx_rack: FxRack<S>,
    #[derive_where(skip)]
    master_fx: FxRack<S>,
    fx_snapshot: FxRackSnapshot,
    #[field(get, copy, vis = "pub(crate)")]
    max_sample_rate: NonZeroU32,
}

impl<S> SessionOutput<S> {
    pub(crate) fn new(
        limiter: LimiterConfig,
        fx_rack: FxRack<S>,
        master_fx: FxRack<S>,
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
        let fx_snapshot = FxRackSnapshot::new(
            fx_rack.iter().map(|slot| slot.parameters()),
            master_fx
                .iter()
                .map(|slot| (slot.parameters(), slot.choices())),
        );
        let output = Self {
            pools,
            master_node_id: None,
            limiter,
            fx_rack,
            master_fx,
            fx_snapshot,
            max_sample_rate,
        };
        output.check_sample_rate(sample_rate)?;
        Ok(output)
    }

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

    delegate::delegate! {
        to self.fx_rack {
            #[call(len)]
            pub(crate) fn fx_slots(&self) -> usize;
        }
    }

    pub(crate) fn fx_definitions(&self) -> (FxRack<S>, FxRack<S>) {
        (self.fx_rack.clone(), self.master_fx.clone())
    }

    pub(crate) fn fx_snapshot(&self) -> FxRackSnapshot {
        self.fx_snapshot.clone()
    }

    pub(crate) fn prepare_fx(
        &self,
        rate: NonZeroU32,
    ) -> Result<Vec<Box<dyn DeckEffect>>, FxPrepareError>
    where
        S: HasPool<f32>,
    {
        self.prepare_slots(&self.fx_rack, self.fx_snapshot.rack(), rate)
    }

    pub(crate) fn prepare_master_fx(
        &self,
        rate: NonZeroU32,
    ) -> Result<Vec<Box<dyn DeckEffect>>, FxPrepareError>
    where
        S: HasPool<f32>,
    {
        self.prepare_slots(&self.master_fx, self.fx_snapshot.master(), rate)
    }

    fn prepare_slots(
        &self,
        definitions: &FxRack<S>,
        declared: &[FxSlotSnapshot],
        rate: NonZeroU32,
    ) -> Result<Vec<Box<dyn DeckEffect>>, FxPrepareError>
    where
        S: HasPool<f32>,
    {
        definitions
            .iter()
            .enumerate()
            .map(|(idx, slot)| {
                let effect = slot.prepare(rate, self.max_sample_rate, &self.pools)?;
                let declared = declared.get(idx).map_or(&[][..], |s| s.cells());
                let actual = effect.parameters();
                let matches = declared.len() == actual.len()
                    && declared
                        .iter()
                        .zip(actual)
                        .all(|(param, desc)| param.descriptor() == desc);
                if !matches {
                    return Err(FxPrepareError::ParameterMismatch { slot: idx });
                }
                Ok(effect)
            })
            .collect()
    }

    pub(crate) fn limiter(
        &self,
        settings: HostSettings,
        reduction: LimiterReduction,
    ) -> LimiterNode<S, SessionLimiter> {
        LimiterNode::new(
            self.limiter_at(settings),
            settings.limiter_enabled(),
            self.max_sample_rate,
            self.pools.clone(),
            SessionLimiter::new(reduction),
        )
    }

    pub(crate) fn metronome(&self, settings: HostSettings) -> MetronomeNode<S> {
        MetronomeNode::new(
            settings.metronome(),
            self.limiter_at(settings),
            self.max_sample_rate,
            self.pools.clone(),
        )
    }

    pub(crate) fn limiter_at(&self, settings: HostSettings) -> LimiterConfig {
        LimiterConfig::builder()
            .ceiling(settings.limiter_ceiling())
            .release_ms(self.limiter.release_ms())
            .lookahead_ms(self.limiter.lookahead_ms())
            .build()
    }
}
