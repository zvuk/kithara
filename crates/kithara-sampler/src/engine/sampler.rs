use std::{
    mem,
    num::{NonZeroU32, NonZeroUsize},
    ops::Range,
};

use kithara_command::{ChannelConfig, Due, Inbox, Step, channel};
use kithara_config::Config;
use kithara_signal::{FrameCount, OutputContext, SessionEpoch};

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
    /// Maximum concurrent voices; exceeding it refuses without stealing.
    #[config(builder(default = consts::VOICES))]
    pub(crate) voices: NonZeroUsize,
    /// Maximum bank slots.
    #[config(builder(default = consts::SLOTS))]
    pub(crate) slots: NonZeroUsize,
    /// Maximum in-flight command batches.
    #[config(builder(default = consts::COMMANDS))]
    pub(crate) commands: NonZeroUsize,
    /// Forward horizon in frames beyond applied output end.
    #[config(builder(default = consts::HORIZON_FRAMES))]
    pub(crate) horizon: NonZeroUsize,
    /// Maximum per-voice modulation routes.
    #[config(builder(default = consts::MOD_ROUTES))]
    pub(crate) mod_routes: usize,
    /// Maximum concurrent DFD streaming tails.
    #[config(builder(default = consts::DFD_STREAMS))]
    pub(crate) dfd_streams: usize,
    /// Maximum concurrent zero-rate `DronePad` voices (`0` allocates none).
    #[config(builder(default))]
    pub(crate) max_drone_voices: usize,
}

/// Summary status returned by one [`Sampler::render`] pass.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, fieldwork::Fieldwork)]
#[fieldwork(get)]
#[non_exhaustive]
pub struct RenderReport {
    #[field(copy)]
    pub(crate) active_voices: usize,
    #[field(copy)]
    pub(crate) tail_underruns: usize,
    #[field(copy)]
    pub(crate) tail_failures: usize,
}

/// Builds the [`Control`] and [`Sampler`] halves for `config`.
#[must_use]
pub fn sampler(config: SamplerConfig) -> (Control, Sampler) {
    let (sender, inbox) =
        channel::<Voices>(ChannelConfig::builder().capacity(config.commands).build());
    let (dfd_pool, retired) = dfd_channel(config.dfd_streams, config.commands.get());
    let (voices, slots, mod_cap) = (config.voices.get(), config.slots.get(), config.mod_routes);
    let control = Control::new(sender, FrameCount::new(config.horizon.get()), retired);
    let engine = Engine {
        state: State::new(&config),
        scratch: State::new(&config),
        table: vec![None; slots],
        routes: (0..voices).map(|_| Vec::with_capacity(mod_cap)).collect(),
        filters: (0..voices).map(|_| FilterSlot::default()).collect(),
        drones: DronePool::new(config.max_drone_voices),
        dfd_pool,
    };
    (
        control,
        Sampler {
            inbox,
            engine,
            epoch: None,
        },
    )
}

/// Real-time render half owning active voices, DSP state, and bound slots.
#[non_exhaustive]
pub struct Sampler {
    inbox: Inbox<Voices>,
    engine: Engine,
    epoch: Option<SessionEpoch>,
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
        if planes.is_empty() {
            return Err(RenderError::Channels);
        }
        for plane in planes.iter_mut() {
            let len = plane.len();
            plane
                .get_mut(..frames)
                .ok_or(RenderError::Plane { frames, len })?
                .fill(0.0);
        }
        let epoch = output.session_epoch();
        if self.epoch.is_some_and(|previous| previous != epoch) {
            self.inbox.refuse_timed(Refusal::Epoch);
        }
        self.epoch = Some(epoch);
        let mut report = RenderReport::default();
        let Self { inbox, engine, .. } = self;
        inbox.run_block(output.output_frames().start, frames, |step| match step {
            Step::Run(range) => engine.mix(planes, range, output.sample_rate(), &mut report),
            Step::Due(due) => engine.execute(due, output.sample_rate()),
        });
        report.active_voices = self.engine.state.voices().iter().flatten().count();
        Ok(report)
    }
}

struct Engine {
    state: State,
    scratch: State,
    table: Vec<Option<SampleBacking>>,
    routes: Vec<Vec<ModRoute>>,
    filters: Vec<FilterSlot>,
    drones: DronePool,
    dfd_pool: DfdPool,
}

impl Engine {
    fn execute(&mut self, mut due: Due<'_, Voices>, rate: NonZeroU32) {
        self.scratch.copy_from(&self.state);
        match due
            .commands()
            .iter()
            .try_for_each(|command| self.scratch.step(command, rate))
        {
            Ok(()) => {
                self.reconcile_retired_pools();
                mem::swap(&mut self.state, &mut self.scratch);
                self.apply_side_effects(due.commands_mut());
                due.apply(());
            }
            Err(refusal) => due.refuse(refusal),
        }
    }

    fn reconcile_retired_pools(&mut self) {
        for (idx, _) in retired_aux(&self.state.dfd_busy, &self.scratch.dfd_busy) {
            self.dfd_pool.retire_slot(idx);
        }
        for (idx, old_id) in retired_aux(&self.state.drone_busy, &self.scratch.drone_busy) {
            self.drones.release(idx, old_id);
        }
    }

    fn apply_side_effects(&mut self, commands: &mut [Command]) {
        for command in commands {
            match command {
                Command::Start(start) => {
                    if let Some(idx) = self.state.slot_index_of(start.voice()) {
                        self.routes[idx].clear();
                        self.routes[idx].extend_from_slice(start.routes());
                        self.filters[idx].bind_voice(start.voice());
                    }
                }
                Command::Modulate { voice, routes } => {
                    if let Some(idx) = self.state.slot_index_of(*voice) {
                        self.routes[idx].clear();
                        self.routes[idx].extend_from_slice(routes);
                    }
                }
                #[cfg(feature = "dfd")]
                Command::AttachTail { voice, tail } => {
                    if let Some(idx) = self.state.slot_index_of(*voice)
                        && let Some(dfd_idx) = self.state.voices()[idx].and_then(|v| v.slots.dfd)
                    {
                        match tail.take() {
                            Some(t) => self.dfd_pool.install(dfd_idx, t),
                            None => self.dfd_pool.retire_slot(dfd_idx),
                        }
                    }
                }
                Command::Bind { slot, backing } => {
                    if let Some(entry) = self.table.get_mut(slot.0) {
                        mem::swap(entry, backing);
                    }
                }
                _ => {}
            }
        }
    }

    fn mix(
        &mut self,
        planes: &mut [&mut [f32]],
        range: Range<usize>,
        rate: NonZeroU32,
        report: &mut RenderReport,
    ) {
        for idx in 0..self.state.voices().len() {
            let Some(slot_id) = self.state.voices()[idx].map(|voice| voice.slot) else {
                continue;
            };
            let Some(Some(backing)) = self.table.get(slot_id.0) else {
                self.retire_finished_voice(idx);
                continue;
            };
            let step = {
                let mut ctx = VoiceRender {
                    backing,
                    routes: &self.routes[idx],
                    filter: &mut self.filters[idx],
                    drones: &mut self.drones,
                    dfd: &mut self.dfd_pool,
                    rate,
                };
                match self.state.voices_mut()[idx].as_mut() {
                    Some(voice) => voice.render(&mut ctx, planes, range.clone()),
                    None => continue,
                }
            };
            report.tail_underruns += step.underruns;
            report.tail_failures += step.failures;
            if !step.live {
                self.retire_finished_voice(idx);
            }
        }
    }

    fn retire_finished_voice(&mut self, idx: usize) {
        let Some((id, slots)) = self.state.clear_finished(idx) else {
            return;
        };
        if let Some(dfd_idx) = slots.dfd {
            self.dfd_pool.retire_slot(dfd_idx);
        }
        if let Some(drone_idx) = slots.drone {
            self.drones.release(drone_idx, id);
        }
        self.filters[idx].clear_owner();
        self.routes[idx].clear();
    }
}

fn retired_aux<'state>(
    old: &'state [Option<VoiceId>],
    next: &'state [Option<VoiceId>],
) -> impl Iterator<Item = (usize, VoiceId)> + 'state {
    old.iter()
        .zip(next)
        .enumerate()
        .filter_map(|(idx, (&prev, &curr))| prev.filter(|_| prev != curr).map(|id| (idx, id)))
}

/// Why a [`Sampler::render`] call wrote no audio.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum RenderError {
    #[error("output frame span is not representable")]
    Frames,
    #[error("output channel plane list is empty")]
    Channels,
    #[error("output plane holds {len} frames; block requires {frames}")]
    Plane { frames: usize, len: usize },
}
