use std::num::{NonZeroU32, NonZeroUsize};

use kithara_bufpool::{HasPool, PoolRegion};
use kithara_effects::{
    DeckEffect, FxPrepareError, FxSlot, FxSlotParam, LimiterConfig, Switch,
    chorus::ChorusConfig,
    delay::{DelayTime, Feedback, FeedbackDelayConfig, FeedbackHighPass},
    glue_compressor::GlueCompressorConfig,
    graphic_eq::{BANDS, BandLevelReader, GraphicEqConfig, band_levels},
    phaser::PhaserConfig,
    reverb::ReverbConfig,
    saturator::SaturatorConfig,
    sub_mono::SubMonoConfig,
};
use kithara_platform::sync::Arc;
use kithara_play::{FxRackSnapshot, FxSlotAddress, FxSlotSnapshot};
use num_traits::AsPrimitive;

use super::{LimiterNode, LimiterReduction, MetronomeNode, SessionLimiter};
use crate::{HostSettings, PlayError, consts};

/// Session FX definitions: one per slot, in slot order.
pub type FxRack<S> = Vec<Arc<dyn FxSlot<S>>>;

/// Effects the mix passes through ahead of ducking, in slot order. Only the
/// production chain can carry the reader of its graphic EQ band levels; a
/// chain made from an [`FxRack`] carries none.
#[derive_where::derive_where(Clone, Default)]
#[derive(fieldwork::Fieldwork)]
#[fieldwork(get, vis = "pub(crate)")]
pub struct MasterFx<S> {
    slots: FxRack<S>,
    band_levels: Option<MasterBandLevels>,
}

impl<S> From<FxRack<S>> for MasterFx<S> {
    fn from(slots: FxRack<S>) -> Self {
        Self {
            slots,
            band_levels: None,
        }
    }
}

/// The band level reader of the graphic EQ in a master chain, with the
/// address of the switched slot that holds the EQ.
#[derive(Clone, Debug)]
pub(crate) struct MasterBandLevels {
    reader: BandLevelReader,
    slot: FxSlotAddress,
}

impl MasterBandLevels {
    /// The band peaks since the last read while `fx` confirms the EQ on. While
    /// it is off, `None`, and the peaks stay. The switch declares Enabled last.
    pub(crate) fn take(&self, fx: &FxRackSnapshot) -> Option<[f32; BANDS]> {
        let enabled = fx.slot(self.slot).and_then(|slot| slot.params().last());
        let on = enabled.is_some_and(|enabled| enabled.value() == 1.0);
        on.then(|| self.reader.take())
    }
}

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

/// Builds the canonical 4-slot production FX rack (`Reverb`, `FeedbackDelay`, `Chorus`, `Phaser`)
/// tuned to `sample_rate` with delay storage sized for sample rates up to `max_sample_rate`.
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
    ]
}

/// Whether the graphic EQ of the production master chain measures its band
/// levels for the session reader.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum MasterEqMeter {
    /// No reader and no band-pass work.
    #[default]
    Off,
    /// Ten band-pass filters measure the EQ output for the session reader.
    On,
}

/// Builds the fixed production master chain: sub-mono, glue compressor,
/// saturator and graphic EQ, each behind its own switch, all switched off.
/// With `meter` on, the chain carries the reader of its EQ band levels.
#[must_use]
pub fn production_master_fx<S>(meter: MasterEqMeter) -> MasterFx<S> {
    let (writer, reader) = (meter == MasterEqMeter::On).then(band_levels).unzip();
    let mut slots: FxRack<S> = vec![
        Arc::new(Switch::new(SubMonoConfig::default())),
        Arc::new(Switch::new(GlueCompressorConfig::default())),
        Arc::new(Switch::new(SaturatorConfig::default())),
    ];
    let slot = FxSlotAddress::Master(slots.len());
    let eq = GraphicEqConfig::builder().maybe_levels(writer).build();
    slots.push(Arc::new(Switch::new(eq)));
    let band_levels = reader.map(|reader| MasterBandLevels { reader, slot });
    MasterFx { slots, band_levels }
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
    /// The output chain a session starts with, storing into the pool region.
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
        let declared = |slot: &Arc<dyn FxSlot<S>>| slot.parameters();
        let fx_snapshot =
            FxRackSnapshot::new(fx_rack.iter().map(declared), master_fx.iter().map(declared));
        let output = Self {
            pools,
            limiter,
            fx_rack,
            master_fx,
            fx_snapshot,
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

    delegate::delegate! {
        to self.fx_rack {
            /// The number of rack slots.
            #[call(len)]
            pub(crate) fn fx_slots(&self) -> usize;
        }
    }

    /// Clones the rack and master slot handles so first activation can
    /// resolve rate-dependent defaults.
    pub(crate) fn fx_definitions(&self) -> (FxRack<S>, FxRack<S>) {
        (self.fx_rack.clone(), self.master_fx.clone())
    }

    /// Initial parameter snapshot and declared domains of the session FX slots.
    pub(crate) fn fx_snapshot(&self) -> FxRackSnapshot {
        self.fx_snapshot.clone()
    }

    /// One processor per rack slot, in slot order, prepared at `rate`; see
    /// [`Self::prepare_slots`].
    pub(crate) fn prepare_fx(
        &self,
        rate: NonZeroU32,
    ) -> Result<Vec<Box<dyn DeckEffect>>, FxPrepareError>
    where
        S: HasPool<f32>,
    {
        self.prepare_slots(&self.fx_rack, self.fx_snapshot.rack(), rate)
    }

    /// One processor per master slot, in signal order, prepared at `rate`;
    /// see [`Self::prepare_slots`].
    pub(crate) fn prepare_master_fx(
        &self,
        rate: NonZeroU32,
    ) -> Result<Vec<Box<dyn DeckEffect>>, FxPrepareError>
    where
        S: HasPool<f32>,
    {
        self.prepare_slots(&self.master_fx, self.fx_snapshot.master(), rate)
    }

    /// One processor per definition, prepared at `rate` with storage for
    /// every rate a session serves and checked against the `declared`
    /// parameter domains of its slot.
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
                let declared = declared.get(idx).map_or(&[][..], |s| s.params());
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

    /// Builds the limiter at `settings`' ceiling and on state, reporting
    /// gain into `reduction`. Lookahead storage for every rate a session
    /// serves is taken once when built.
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

    /// Builds the metronome with `settings`' shape, under the limiter's
    /// ceiling and trailing by its lookahead. Delay storage for every rate
    /// a session serves is taken once when built.
    pub(crate) fn metronome(&self, settings: HostSettings) -> MetronomeNode<S> {
        MetronomeNode::new(
            settings.metronome(),
            self.limiter_at(settings),
            self.max_sample_rate,
            self.pools.clone(),
        )
    }

    /// The limiter definition with the ceiling of `settings`.
    fn limiter_at(&self, settings: HostSettings) -> LimiterConfig {
        LimiterConfig::builder()
            .ceiling(settings.limiter_ceiling())
            .release_ms(self.limiter.release_ms())
            .lookahead_ms(self.limiter.lookahead_ms())
            .build()
    }
}
