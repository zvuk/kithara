use std::{
    mem,
    num::{NonZeroU32, NonZeroUsize},
    ops::Range,
};

use kithara_bufpool::{HasPool, PoolError, PoolRegion};
use kithara_command::{ChannelConfig, Due, Inbox, Step, channel};
use kithara_config::Config;
use kithara_dsp::spectrum::SpectrumError;
use kithara_signal::{FrameCount, OutputContext};

use super::{
    pool::{DfdPool, dfd_channel},
    state::State,
};
use crate::{
    Command, Control, ModRoute, Refusal, SampleBacking, VoiceId, Voices, consts,
    voice::{DronePool, FilterSlot, VoiceRender},
};

/// Finite preallocated capacities of one sampler instance.
#[derive(Clone, Copy, Debug, Config)]
#[config(fields(value))]
#[non_exhaustive]
pub struct SamplerConfig {
    /// Maximum in-flight command batches.
    #[config(builder(default = consts::COMMANDS))]
    pub(crate) commands: NonZeroUsize,
    /// Forward horizon in frames beyond applied output end.
    #[config(builder(default = consts::HORIZON_FRAMES))]
    pub(crate) horizon: NonZeroUsize,
    /// Maximum bank slots.
    #[config(builder(default = consts::SLOTS))]
    pub(crate) slots: NonZeroUsize,
    /// Maximum concurrent voices; exceeding it refuses without stealing.
    #[config(builder(default = consts::VOICES))]
    pub(crate) voices: NonZeroUsize,
    /// Maximum concurrent DFD streaming tails.
    #[config(builder(default = consts::DFD_STREAMS))]
    pub(crate) dfd_streams: usize,
    /// Maximum concurrent `DronePad` voices, including fade-outs.
    #[config(builder(default))]
    pub(crate) max_drone_voices: usize,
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

/// Builds the [`Control`] and [`Sampler`] halves for `config`.
/// # Errors
/// Returns [`SamplerError`] when spectral setup or pooled buffer allocation fails.
pub fn sampler<S: HasPool<f32>>(
    config: SamplerConfig,
    pools: &PoolRegion<S>,
) -> Result<(Control, Sampler), SamplerError> {
    let drones = DronePool::try_new(config.max_drone_voices.min(config.voices.get()), pools)?;
    let (sender, inbox) =
        channel::<Voices>(ChannelConfig::builder().capacity(config.commands).build());
    let (dfd_pool, retired) = dfd_channel(config.dfd_streams, config.commands.get());
    let (voices, slots, mod_cap) = (config.voices.get(), config.slots.get(), config.mod_routes);
    let control = Control::new(
        sender,
        FrameCount::new(config.horizon.get()),
        retired,
        slots
            .saturating_add(voices)
            .saturating_add(config.dfd_streams),
    );
    let engine = Engine {
        dfd_pool,
        drones,
        scratch: State::new(&config),
        state: State::new(&config),
        filters: (0..voices).map(|_| FilterSlot::default()).collect(),
        routes: (0..voices).map(|_| Vec::with_capacity(mod_cap)).collect(),
        table: vec![None; slots],
    };
    Ok((control, Sampler { engine, inbox }))
}

/// Real-time render half owning active voices, DSP state, and bound slots.
#[non_exhaustive]
pub struct Sampler {
    engine: Engine,
    inbox: Inbox<Voices>,
}

impl Sampler {
    /// Mixes active voices over `output` into `planes[..frames]`.
    ///
    /// # Errors
    /// Returns [`RenderError`] when the frame span, plane list, or plane length is invalid.
    pub fn render(
        &mut self,
        output: &OutputContext,
        planes: &mut [&mut [f32]],
    ) -> Result<RenderReport, RenderError> {
        let frames = output.frame_count().ok_or(RenderError::Frames)?;
        if !(1..=consts::MAX_CHANNELS).contains(&planes.len()) {
            return Err(RenderError::Channels);
        }
        for plane in planes.iter_mut() {
            let len = plane.len();
            plane
                .get_mut(..frames)
                .ok_or(RenderError::Plane { frames, len })?
                .fill(0.0);
        }
        let mut report = RenderReport::default();
        let Self { engine, inbox } = self;
        inbox.run_block(output.output_frames().start, frames, |step| match step {
            Step::Run(range) => engine.mix(planes, range, output.sample_rate(), &mut report),
            Step::Due(due) => engine.execute(due, output),
        });
        report.active_voices = self.engine.state.voices.iter().flatten().count();
        Ok(report)
    }
}

struct Engine {
    dfd_pool: DfdPool,
    drones: DronePool,
    scratch: State,
    state: State,
    filters: Vec<FilterSlot>,
    routes: Vec<Vec<ModRoute>>,
    table: Vec<Option<SampleBacking>>,
}

impl Engine {
    fn execute(&mut self, mut due: Due<'_, Voices>, output: &OutputContext) {
        if !self.dfd_pool.admits(due.commands()) {
            return due.refuse(Refusal::DfdStreams);
        }
        self.scratch.copy_from(&self.state);
        let commands = due.commands_mut();
        for index in 0..commands.len() {
            if let Err(reason) = self.scratch.step(&self.table, &commands[index], output) {
                for earlier in commands[..index].iter_mut().rev() {
                    self.swap_binding(earlier);
                }
                return due.refuse(reason);
            }
            self.swap_binding(&mut commands[index]);
        }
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
        self.apply_side_effects(commands);
        due.apply(());
    }

    fn swap_binding(&mut self, command: &mut Command) {
        if let Command::Bind { slot, backing } = command {
            mem::swap(&mut self.table[slot.0], backing);
        }
    }

    fn apply_side_effects(&mut self, commands: &mut [Command]) {
        for command in commands {
            match command {
                Command::Start(start) => self.set_routes(start.voice(), start.routes()),
                Command::Modulate { voice, routes } => self.set_routes(*voice, routes),
                #[cfg(feature = "dfd")]
                Command::AttachTail { voice, tail } => {
                    if let Some(idx) = self.state.slot_index_of(*voice)
                        && let Some(dfd_idx) = self.state.voices[idx].and_then(|v| v.dfd)
                    {
                        match tail.take() {
                            Some(t) => self.dfd_pool.install(dfd_idx, t),
                            None => self.dfd_pool.retire_slot(dfd_idx),
                        }
                    }
                }
                _ => {}
            }
        }
    }

    fn set_routes(&mut self, voice: VoiceId, routes: &[ModRoute]) {
        if let Some(idx) = self.state.slot_index_of(voice) {
            self.routes[idx].clear();
            self.routes[idx].extend_from_slice(routes);
        }
    }

    fn mix(
        &mut self,
        planes: &mut [&mut [f32]],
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
                backing,
                routes: &self.routes[idx],
                filter: &mut self.filters[idx],
                drones: &mut self.drones,
                dfd: &mut self.dfd_pool,
                rate,
            };
            let step = voice.render(&mut ctx, planes, range.clone());
            report.tail_underruns += step.underruns;
            report.tail_failures += step.failures;
            if !step.live
                && let Some(slot) = self.state.clear_finished(idx)
            {
                self.dfd_pool.retire_slot(slot);
            }
        }
    }
}

/// Why off-RT sampler construction failed.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum SamplerError {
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
    #[error("output requires one to eight planes")]
    Channels,
    #[error("output plane holds {len} frames; block requires {frames}")]
    Plane { frames: usize, len: usize },
}
