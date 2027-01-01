use std::{
    mem,
    num::{NonZeroU32, NonZeroU64, NonZeroUsize},
    ops::Range,
    sync::atomic::{AtomicU64, Ordering},
};

use kithara_bufpool::{HasPool, PoolError, PoolRegion};
use kithara_command::{ChannelConfig, Due, Inbox, Step, channel};
use kithara_config::Config;
use kithara_dsp::spectrum::SpectrumError;
use kithara_platform::sync::Arc;
use kithara_signal::{AudioSpec, FrameCount, OutputContext, SessionFrame};

use super::{
    pool::{DfdPool, DfdPoolOps, dfd_channel},
    state::State,
};
use crate::{
    BusId, Command, Refusal, SampleBacking, SamplerControl, SlotConfig, SlotId, Voices, consts,
    voice::{DronePool, FilterSlot, VoiceRender},
};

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

/// Summary status returned by one [`Sampler::render`] pass.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, fieldwork::Fieldwork)]
#[fieldwork(get, copy)]
#[non_exhaustive]
pub struct RenderReport {
    pub(crate) active_voices: usize,
    pub(crate) tail_failures: usize,
    pub(crate) tail_underruns: usize,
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
        let engine = Engine {
            dfd_pool,
            drones,
            scratch,
            state,
            filters: (0..voices).map(|_| FilterSlot::new(channels)).collect(),
            table,
        };
        Ok(Self {
            registration: Arc::clone(&control.registration),
            control,
            render: SamplerRender {
                channels,
                engine,
                inbox,
            },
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
        if !self.control.attach(&self.registration)
            || self
                .render
                .engine
                .table
                .iter()
                .flatten()
                .any(|slot| !matches!(slot.backing, SampleBacking::Resident(_)))
        {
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

/// Real-time render half owning active voices, DSP state, and bound slots.
#[non_exhaustive]
pub struct SamplerRender {
    channels: NonZeroUsize,
    engine: Engine,
    inbox: Inbox<Voices>,
}

impl SamplerRender {
    /// Checks the negotiated stereo geometry before graph installation.
    #[must_use]
    pub fn supports_stereo(&self, rate: NonZeroU32) -> bool {
        self.channels.get() >= usize::from(AudioSpec::stereo(rate).channels())
            && self
                .engine
                .table
                .iter()
                .flatten()
                .all(|slot| slot.backing.spec().sample_rate == rate)
    }

    /// Fences both immediate and timed work at a session boundary.
    pub fn refuse_pending(&mut self, at: SessionFrame, reason: Refusal) {
        self.inbox.refuse_timed(reason);
        while let Some(due) = self.inbox.next_due(at, 1) {
            due.refuse(reason);
        }
    }

    /// Releases the active voices without changing the resident bank.
    pub fn stop_voices(&mut self) {
        let state = &mut self.engine.state;
        let streams = (0..state.voices.len()).filter_map(|index| state.clear_finished(index));
        for slot in streams {
            self.engine.dfd_pool.retire_slot(slot);
        }
    }

    #[must_use]
    pub fn active_voices(&self) -> usize {
        self.engine.state.voices.iter().flatten().count()
    }

    #[must_use]
    pub const fn bus_count(&self) -> usize {
        self.engine.state.bus_count
    }

    /// Adds voices to existing output.
    /// # Errors
    /// Returns [`RenderError`] for invalid output dimensions.
    pub fn mix_into(
        &mut self,
        output: &OutputContext,
        planes: &mut [&mut [f32]],
    ) -> Result<RenderReport, RenderError> {
        self.process(output, planes, false)
    }

    fn process(
        &mut self,
        output: &OutputContext,
        planes: &mut [&mut [f32]],
        clear: bool,
    ) -> Result<RenderReport, RenderError> {
        if self.bus_count() > 1 {
            return Err(RenderError::Buses {
                buses: self.bus_count(),
                planes: planes.len(),
            });
        }
        let frames = output.frame_count().ok_or(RenderError::Frames)?;
        if !(1..=self.channels.get()).contains(&planes.len()) {
            return Err(RenderError::Channels);
        }
        if let Some(plane) = planes.iter().find(|p| p.len() < frames) {
            return Err(RenderError::Plane {
                frames,
                len: plane.len(),
            });
        }
        if clear {
            for plane in &mut *planes {
                plane[..frames].fill(0.0);
            }
        }
        let mut report = RenderReport::default();
        let Self { engine, inbox, .. } = self;
        inbox.run_block(output.output_frames().start, frames, |step| match step {
            Step::Run(range) => engine.mix(
                planes,
                planes.len(),
                range,
                output.sample_rate(),
                &mut report,
            ),
            Step::Due(due) => engine.execute(due, output),
        });
        report.active_voices = self.active_voices();
        Ok(report)
    }

    /// Mixes active voices over `output` into `planes[..frames]`.
    ///
    /// # Errors
    /// Returns [`RenderError`] when the frame span, plane list, or plane length is invalid.
    pub fn render(
        &mut self,
        output: &OutputContext,
        planes: &mut [&mut [f32]],
    ) -> Result<RenderReport, RenderError> {
        self.process(output, planes, true)
    }

    /// Clears `2 * bus_count` stereo planes and renders each voice into its bus.
    ///
    /// # Errors
    /// Returns [`RenderError`] for invalid frame count, bus plane count, or plane length.
    pub fn render_buses(
        &mut self,
        output: &OutputContext,
        planes: &mut [&mut [f32]],
    ) -> Result<RenderReport, RenderError> {
        self.process_buses(output, planes, true)
    }

    /// Mixes voices into `2 * bus_count` stereo planes without clearing.
    ///
    /// # Errors
    /// Returns [`RenderError`] for invalid frame count, bus plane count, or plane length.
    pub fn mix_into_buses(
        &mut self,
        output: &OutputContext,
        planes: &mut [&mut [f32]],
    ) -> Result<RenderReport, RenderError> {
        self.process_buses(output, planes, false)
    }

    fn process_buses(
        &mut self,
        output: &OutputContext,
        planes: &mut [&mut [f32]],
        clear: bool,
    ) -> Result<RenderReport, RenderError> {
        let frames = output.frame_count().ok_or(RenderError::Frames)?;
        if self.channels.get() < consts::DEFAULT_CHANNELS {
            return Err(RenderError::Channels);
        }
        let buses = self.bus_count();
        if planes.len() != buses.saturating_mul(consts::DEFAULT_CHANNELS) {
            return Err(RenderError::Buses {
                buses,
                planes: planes.len(),
            });
        }
        if let Some(plane) = planes.iter().find(|p| p.len() < frames) {
            return Err(RenderError::Plane {
                frames,
                len: plane.len(),
            });
        }
        if clear {
            for plane in &mut *planes {
                plane[..frames].fill(0.0);
            }
        }
        let mut report = RenderReport::default();
        let Self { engine, inbox, .. } = self;
        inbox.run_block(output.output_frames().start, frames, |step| match step {
            Step::Run(range) => engine.mix(
                planes,
                consts::DEFAULT_CHANNELS,
                range,
                output.sample_rate(),
                &mut report,
            ),
            Step::Due(due) => engine.execute(due, output),
        });
        report.active_voices = self.active_voices();
        Ok(report)
    }
}

struct Engine {
    dfd_pool: DfdPool,
    drones: DronePool,
    scratch: State,
    state: State,
    filters: Vec<FilterSlot>,
    table: Vec<Option<SlotConfig>>,
}

impl Engine {
    fn execute(&mut self, mut due: Due<'_, Voices>, output: &OutputContext) {
        let batch = due
            .commands_mut()
            .first_mut()
            .expect("invariant: one envelope");
        if batch
            .epoch
            .is_some_and(|epoch| epoch != output.session_epoch())
        {
            return due.refuse(Refusal::Epoch);
        }
        batch.epoch = Some(output.session_epoch());
        let commands = &mut batch.commands;
        if !self.dfd_pool.admits(commands) {
            return due.refuse(Refusal::DfdStreams);
        }
        self.scratch.copy_from(&self.state);
        for index in 0..commands.len() {
            if let Err(reason) = self.scratch.step(&self.table, &mut commands[index], output) {
                for earlier in commands[..index].iter_mut().rev() {
                    self.swap_binding(earlier);
                }
                return due.refuse(reason);
            }
            self.swap_binding(&mut commands[index]);
        }
        self.scratch.sweep_finished();
        let changes = self.state.dfd_busy.iter().zip(&self.scratch.dfd_busy);
        let retired = changes
            .enumerate()
            .filter(|(_, (old, new))| old.is_some() && old != new);
        for (index, _) in retired {
            self.dfd_pool.retire_slot(index);
        }
        let acquired = self.scratch.voices.iter().flatten().filter_map(|voice| {
            let slot = voice.drone?;
            (!self
                .state
                .voices
                .iter()
                .flatten()
                .any(|old| old.id == voice.id && old.drone == Some(slot)))
            .then_some(slot)
        });
        for slot in acquired {
            self.drones.reset(slot);
        }
        mem::swap(&mut self.state, &mut self.scratch);
        self.dfd_pool.attach(&self.state, commands);
        due.apply(());
    }

    fn mix(
        &mut self,
        planes: &mut [&mut [f32]],
        stride: usize,
        range: Range<usize>,
        rate: NonZeroU32,
        report: &mut RenderReport,
    ) {
        for idx in 0..self.state.voices.len() {
            let Some(voice) = &mut self.state.voices[idx] else {
                continue;
            };
            let backing = self.table[voice.slot.0]
                .as_ref()
                .expect("invariant: unbind stops voices");
            let mut ctx = VoiceRender {
                dfd: &mut self.dfd_pool,
                drones: &mut self.drones,
                filter: &mut self.filters[idx],
                backing: &backing.backing,
                routes: &self.state.routes[idx],
                rate,
            };
            let offset = voice.bus * stride;
            let bus_planes = &mut planes[offset..offset + stride];
            let step = voice.render(&mut ctx, bus_planes, range.clone());
            report.tail_underruns += step.underruns;
            report.tail_failures += step.failures;
            if !step.live
                && let Some(slot) = self.state.clear_finished(idx)
            {
                self.dfd_pool.retire_slot(slot);
            }
        }
    }

    fn swap_binding(&mut self, command: &mut Command) {
        if let Command::Bind { slot, backing }
        | Command::SetSlot {
            slot,
            config: backing,
        } = command
        {
            mem::swap(&mut self.table[slot.0], backing);
        }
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

/// Why a [`Sampler::render`] call wrote no audio.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum RenderError {
    #[error("output frame span is not representable")]
    Frames,
    #[error("output exceeds the configured channel range")]
    Channels,
    #[error("output plane holds {len} frames; block requires {frames}")]
    Plane { frames: usize, len: usize },
    #[error("output has {planes} planes; sampler requires {buses} stereo buses")]
    Buses { buses: usize, planes: usize },
}
