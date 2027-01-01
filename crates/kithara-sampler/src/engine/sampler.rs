use std::{
    num::{NonZeroU64, NonZeroUsize},
    sync::atomic::{AtomicU64, Ordering},
};

use kithara_bufpool::{HasPool, PoolError, PoolRegion};
use kithara_command::{ChannelConfig, channel};
use kithara_config::Config;
use kithara_dsp::spectrum::SpectrumError;
use kithara_platform::sync::Arc;
use kithara_signal::{FrameCount, OutputContext};

use super::{RenderError, RenderReport, SamplerRender, pool::dfd_channel, state::State};
use crate::{BusId, Refusal, SamplerControl, SlotConfig, SlotId, Voices, consts, voice::DronePool};

/// Finite preallocated capacities of one sampler instance.
#[derive(Clone, Debug, Config)]
#[config(fields(value))]
#[non_exhaustive]
pub struct SamplerConfig {
    /// Maximum in-flight command batches.
    #[config(builder(default = consts::COMMANDS))]
    pub(crate) commands: NonZeroUsize,
    /// Forward horizon in frames beyond applied output end.
    #[config(builder(default = consts::HORIZON_FRAMES))]
    pub(crate) horizon: NonZeroUsize,
    /// Maximum bank slots. The default grows to fit the initial bank.
    pub(crate) slots: Option<NonZeroUsize>,
    /// Maximum concurrent voices; exceeding it refuses without stealing.
    #[config(builder(default = consts::VOICES))]
    pub(crate) voices: NonZeroUsize,
    /// Stereo output destinations sharing the voice pool (`1..=32`).
    #[config(builder(default = consts::BUSES))]
    pub(crate) buses: NonZeroUsize,
    /// Maximum concurrent DFD streaming tails.
    #[config(builder(default = consts::DFD_STREAMS))]
    pub(crate) dfd_streams: usize,
    /// Output channels with preallocated filter and drone state.
    #[config(builder(default = consts::DEFAULT_CHANNELS))]
    pub(crate) max_channels: usize,
    /// Optional bindings indexed by slot. Triggers check filter limits at the output rate.
    #[config(skip = "moved into the render bank", builder(default))]
    pub(crate) initial_slots: Vec<Option<SlotConfig>>,
    /// Maximum per-voice modulation routes.
    #[config(builder(default = consts::MOD_ROUTES))]
    pub(crate) mod_routes: usize,
}

/// Result of sampler preparation.
pub type SamplerResult<T> = Result<T, SamplerError>;

/// Owned sampler for offline rendering or transfer to separate threads.
#[derive(fieldwork::Fieldwork)]
#[fieldwork(opt_in, get_mut)]
#[non_exhaustive]
pub struct Sampler {
    registration: Arc<()>,
    #[field(get_mut)]
    control: SamplerControl,
    render: SamplerRender,
}

impl Sampler {
    /// # Errors
    /// Returns [`SamplerError`] for invalid capacities or slot defaults.
    pub fn new(config: SamplerConfig) -> SamplerResult<Self> {
        Self::prepare(config, 0, DronePool::default())
    }

    fn prepare(
        config: SamplerConfig,
        drones_count: usize,
        drones: DronePool,
    ) -> SamplerResult<Self> {
        static NEXT_BUS_SCOPE: AtomicU64 = AtomicU64::new(1);
        let bus_count = config.validate_buses()?;
        let channels = config.channels()?;
        if bus_count > 1 && channels.get() < consts::DEFAULT_CHANNELS {
            return Err(SamplerError::Channels);
        }
        let bus_scope = NEXT_BUS_SCOPE
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |current| {
                (current != 0).then(|| current.wrapping_add(1))
            })
            .ok()
            .and_then(NonZeroU64::new)
            .ok_or(SamplerError::BusScope)?;
        let required = config.initial_slots.len();
        let slots = config
            .slots
            .map_or_else(|| consts::SLOTS.get().max(required), NonZeroUsize::get);
        if required > slots {
            return Err(SamplerError::Slots {
                required,
                capacity: slots,
            });
        }
        let state = State::new(&config, drones_count, bus_scope);
        for (index, slot) in config.initial_slots.iter().enumerate() {
            let Some(slot) = slot else { continue };
            state
                .validate_slot(SlotId(index), slot, None)
                .map_err(|reason| SamplerError::Slot {
                    slot: SlotId(index),
                    reason,
                })?;
        }
        let scratch = State::new(&config, drones_count, bus_scope);
        let (sender, inbox) =
            channel::<Voices>(ChannelConfig::builder().capacity(config.commands).build());
        let (dfd_pool, retired) = dfd_channel(config.dfd_streams, config.commands.get());
        let voices = config.voices.get();
        let mut table = config.initial_slots;
        table.resize_with(slots, || None);
        let buses: Box<[BusId]> = (0..bus_count)
            .map(|index| BusId {
                scope: bus_scope,
                index,
            })
            .collect();
        let control = SamplerControl::new(
            sender,
            FrameCount::new(config.horizon.get()),
            retired,
            slots
                .saturating_add(voices)
                .saturating_add(config.dfd_streams),
            buses,
        );
        Ok(Self {
            registration: Arc::clone(&control.registration),
            control,
            render: SamplerRender::new(channels, inbox, dfd_pool, drones, scratch, state, table),
        })
    }

    #[must_use]
    pub fn split(self) -> (SamplerControl, SamplerRender) {
        (self.control, self.render)
    }

    /// Assigns a unique registration identity before the bank mints voices.
    /// Refuses outstanding commands and mismatched control and render halves.
    #[must_use]
    pub fn split_resident(mut self) -> Option<(SamplerControl, SamplerRender)> {
        if !self.control.attach(&self.registration) || !self.render.is_resident() {
            return None;
        }
        Some(self.split())
    }

    /// # Errors
    /// Returns [`SamplerError`] for invalid configuration or spectral allocation failure.
    pub fn with_drones<S: HasPool<f32>>(
        config: SamplerConfig,
        max_drone_voices: usize,
        pools: &PoolRegion<S>,
    ) -> SamplerResult<Self> {
        config.validate_buses()?;
        let channels = config.channels()?;
        let count = max_drone_voices.min(config.voices.get());
        let drones = DronePool::try_new(count, channels.get(), pools)?;
        Self::prepare(config, count, drones)
    }

    delegate::delegate! {
        to self.control {
            #[must_use]
            pub fn buses(&self) -> &[BusId];

            #[must_use]
            pub fn bus(&self, index: usize) -> Option<BusId>;
        }
        to self.render {
            #[must_use]
            pub fn active_voices(&self) -> usize;

            /// Clears the requested frames before mixing.
            ///
            /// # Errors
            /// Returns [`RenderError`] for invalid output dimensions.
            pub fn render(
                &mut self,
                output: &OutputContext,
                planes: &mut [&mut [f32]],
            ) -> Result<RenderReport, RenderError>;

            /// Adds voices to existing output.
            ///
            /// # Errors
            /// Returns [`RenderError`] for invalid output dimensions.
            pub fn mix_into(
                &mut self,
                output: &OutputContext,
                planes: &mut [&mut [f32]],
            ) -> Result<RenderReport, RenderError>;

            /// Clears `2 * bus_count` stereo planes and renders each voice into its bus.
            ///
            /// # Errors
            /// Returns [`RenderError`] for invalid frame count, bus plane count, or plane length.
            pub fn render_buses(
                &mut self,
                output: &OutputContext,
                planes: &mut [&mut [f32]],
            ) -> Result<RenderReport, RenderError>;

            /// Mixes voices into `2 * bus_count` stereo planes without clearing.
            ///
            /// # Errors
            /// Returns [`RenderError`] for invalid frame count, bus plane count, or plane length.
            pub fn mix_into_buses(
                &mut self,
                output: &OutputContext,
                planes: &mut [&mut [f32]],
            ) -> Result<RenderReport, RenderError>;
        }
    }
}

impl SamplerConfig {
    fn channels(&self) -> SamplerResult<NonZeroUsize> {
        NonZeroUsize::new(self.max_channels)
            .filter(|n| n.get() <= consts::MAX_CHANNELS)
            .ok_or(SamplerError::Channels)
    }

    fn validate_buses(&self) -> SamplerResult<usize> {
        let requested = self.buses.get();
        if requested > consts::MAX_BUSES {
            return Err(SamplerError::Buses {
                requested,
                max: consts::MAX_BUSES,
            });
        }
        Ok(requested)
    }
}

/// Why off-RT sampler construction failed.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum SamplerError {
    #[error("initial bank needs {required} slots but capacity is {capacity}")]
    Slots { required: usize, capacity: usize },
    #[error("maximum channels must be in 1..=8")]
    Channels,
    #[error("buses ({requested}) must be in 1..={max}")]
    Buses { requested: usize, max: usize },
    #[error("bus scopes exhausted")]
    BusScope,
    #[error("invalid initial slot {slot:?}: {reason}")]
    Slot { slot: SlotId, reason: Refusal },
    #[error(transparent)]
    Pool(#[from] PoolError),
    #[error(transparent)]
    Spectrum(#[from] SpectrumError),
}
