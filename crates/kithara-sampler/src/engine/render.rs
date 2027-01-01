use std::{
    mem,
    num::{NonZeroU32, NonZeroUsize},
    ops::Range,
};

use kithara_command::{Due, Inbox, Step};
use kithara_signal::{AudioSpec, OutputContext, SessionFrame};

use super::{
    pool::{DfdPool, DfdPoolOps},
    state::State,
};
use crate::{
    Command, Refusal, SampleBacking, SlotConfig, SlotId, VoiceId, Voices, consts,
    voice::{DronePool, FilterSlot, VoiceRender},
};

/// Summary status returned by one [`crate::Sampler::render`] pass.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, fieldwork::Fieldwork)]
#[fieldwork(get, copy)]
#[non_exhaustive]
pub struct RenderReport {
    pub(crate) active_voices: usize,
    pub(crate) active_buses: u32,
    pub(crate) refusals: u32,
    pub(crate) last_failure: Option<(usize, Refusal)>,
    pub(crate) tail_failures: usize,
    pub(crate) tail_underruns: usize,
}

/// Live inbox admission for one range of an output block.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum BlockRange {
    /// Drain the live inbox before rendering.
    First,
    /// Use only commands admitted at the block boundary.
    Remaining,
}

/// A frame offset and atomic group in one sampler range.
#[derive(Clone, Copy, Debug)]
#[non_exhaustive]
pub struct Projected {
    offset: usize,
    group: usize,
    voice: VoiceId,
    attack: Option<(SlotId, f32)>,
}

impl Projected {
    /// Sort releases before attack groups and keep cycle registration order.
    #[must_use]
    pub const fn order(&self) -> (usize, bool, usize, u64) {
        (
            self.offset,
            self.attack.is_some(),
            self.group,
            self.voice.serial,
        )
    }

    /// Releases the gate of an earlier attack.
    #[must_use]
    pub const fn release(offset: usize, voice: VoiceId) -> Self {
        Self {
            offset,
            group: 0,
            voice,
            attack: None,
        }
    }

    #[must_use]
    pub const fn voice(self) -> VoiceId {
        self.voice
    }
}

/// Real-time render half owning active voices, DSP state, and bound slots.
#[non_exhaustive]
pub struct SamplerRender {
    channels: NonZeroUsize,
    next_cycle: u64,
    consumed: u64,
    engine: Engine,
    inbox: Inbox<Voices>,
}

impl SamplerRender {
    pub(super) fn new(
        channels: NonZeroUsize,
        inbox: Inbox<Voices>,
        dfd_pool: DfdPool,
        drones: DronePool,
        scratch: State,
        state: State,
        table: Vec<Option<SlotConfig>>,
    ) -> Self {
        let filters = (0..state.voices.len())
            .map(|_| FilterSlot::new(channels))
            .collect();
        Self {
            channels,
            next_cycle: consts::CYCLE_VOICE,
            consumed: consts::CYCLE_VOICE - 1,
            engine: Engine {
                dfd_pool,
                drones,
                scratch,
                state,
                filters,
                table,
            },
            inbox,
        }
    }

    pub(super) fn is_resident(&self) -> bool {
        self.engine
            .table
            .iter()
            .flatten()
            .all(|slot| matches!(slot.backing, SampleBacking::Resident(_)))
    }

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
        self.process_buses(output, planes, true, &[], true)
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
        self.process_buses(output, planes, false, &[], true)
    }

    /// Reserves a cycle identity. Velocity scales the slot gain at execution.
    #[must_use]
    pub fn attack(
        &mut self,
        offset: usize,
        group: usize,
        slot: SlotId,
        velocity: f32,
    ) -> Option<Projected> {
        let serial = self.next_cycle;
        self.next_cycle = serial.checked_add(1)?;
        Some(Projected {
            offset,
            group,
            voice: VoiceId {
                scope: Some(self.engine.state.bus_scope),
                serial,
            },
            attack: Some((slot, velocity)),
        })
    }

    #[must_use]
    pub fn voice_capacity(&self) -> usize {
        self.engine.state.voices.len()
    }

    #[must_use]
    pub fn is_sounding(&self, voice: VoiceId) -> bool {
        self.engine.state.slot_index_of(voice).is_some()
    }

    /// Renders ordered groups. Only the first range drains new live commands.
    ///
    /// # Errors
    /// Refuses invalid planes, offsets or event order.
    pub fn render_projected(
        &mut self,
        output: &OutputContext,
        planes: &mut [&mut [f32]],
        events: &[Projected],
        range: BlockRange,
    ) -> Result<RenderReport, RenderError> {
        self.process_buses(output, planes, true, events, range == BlockRange::First)
    }

    fn check_groups(&self, events: &[Projected], frames: usize) -> Result<u64, RenderError> {
        if events.last().is_some_and(|event| event.offset >= frames)
            || !events.is_sorted_by_key(Projected::order)
        {
            return Err(RenderError::Frames);
        }
        let mut consumed = self.consumed;
        for event in events {
            let id = event.voice;
            if id.scope != Some(self.engine.state.bus_scope)
                || !(consts::CYCLE_VOICE..self.next_cycle).contains(&id.serial)
            {
                return Err(RenderError::Identity);
            }
            if event.attack.is_some() {
                if id.serial <= consumed {
                    return Err(RenderError::Identity);
                }
                consumed = id.serial;
            }
        }
        Ok(consumed)
    }

    fn process_buses(
        &mut self,
        output: &OutputContext,
        planes: &mut [&mut [f32]],
        clear: bool,
        mut events: &[Projected],
        first: bool,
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
        self.consumed = self.check_groups(events, frames)?;
        if clear {
            for plane in &mut *planes {
                plane[..frames].fill(0.0);
            }
        }
        let mut report = RenderReport::default();
        let Self { engine, inbox, .. } = self;
        let process = |step: Step<'_, Voices>| match step {
            Step::Run(range) => engine.mix_groups(planes, range, output, &mut events, &mut report),
            Step::Due(due) => engine.execute(due, output),
        };
        let start = output.output_frames().start;
        if first {
            inbox.run_block(start, frames, process);
        } else {
            continue_block(inbox, start, frames, process);
        }
        report.active_voices = self.active_voices();
        Ok(report)
    }
}

fn continue_block(
    inbox: &mut Inbox<Voices>,
    start: SessionFrame,
    frames: usize,
    mut process: impl FnMut(Step<'_, Voices>),
) {
    let mut cursor = 0;
    while let Some(due) = inbox.next_due(start, frames) {
        if due.offset() > cursor {
            process(Step::Run(cursor..due.offset()));
            cursor = due.offset();
        }
        process(Step::Due(due));
    }
    if cursor < frames {
        process(Step::Run(cursor..frames));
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
        self.commit();
        self.dfd_pool.attach(&self.state, commands);
        due.apply(());
    }

    fn commit(&mut self) {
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
    }

    fn mix_groups(
        &mut self,
        planes: &mut [&mut [f32]],
        range: Range<usize>,
        output: &OutputContext,
        events: &mut &[Projected],
        report: &mut RenderReport,
    ) {
        let mut cursor = range.start;
        while let Some(event) = events.first().filter(|event| event.offset < range.end) {
            let at = event.offset;
            if cursor < at {
                self.mix(
                    planes,
                    consts::DEFAULT_CHANNELS,
                    cursor..at,
                    output.sample_rate(),
                    report,
                );
            }
            let count = events.partition_point(|event| event.offset == at);
            let (now, rest) = events.split_at(count);
            self.apply_groups(now, output, report);
            *events = rest;
            cursor = at;
        }
        self.mix(
            planes,
            consts::DEFAULT_CHANNELS,
            cursor..range.end,
            output.sample_rate(),
            report,
        );
    }

    fn apply_groups(
        &mut self,
        now: &[Projected],
        output: &OutputContext,
        report: &mut RenderReport,
    ) {
        let (releases, attacks) = now.split_at(now.partition_point(|event| event.attack.is_none()));
        for event in releases {
            let _ = self.state.release(event.voice, output.sample_rate());
        }
        self.state.sweep_finished();
        let groups = attacks.chunk_by(|a, b| a.group == b.group);
        for group in groups {
            self.scratch.copy_from(&self.state);
            let admission = group.iter().try_for_each(|event| {
                let Some((slot, velocity)) = event.attack else {
                    return Ok(());
                };
                self.scratch
                    .attack(&self.table, event.voice, slot, velocity, output)
            });
            match admission {
                Ok(()) => self.commit(),
                Err(reason) => {
                    report.refusals = report.refusals.saturating_add(1);
                    report.last_failure = Some((group[0].group, reason));
                }
            }
        }
        for event in releases {
            if attacks
                .binary_search_by_key(&event.voice, |attack| attack.voice)
                .is_ok()
            {
                let _ = self.state.release(event.voice, output.sample_rate());
            }
        }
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
            report.active_buses |= 1_u32 << voice.bus;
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

/// Why a [`crate::Sampler::render`] call wrote no audio.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum RenderError {
    #[error("foreign or repeated cycle voice")]
    Identity,
    #[error("output frame span is not representable")]
    Frames,
    #[error("output exceeds the configured channel range")]
    Channels,
    #[error("output plane holds {len} frames; block requires {frames}")]
    Plane { frames: usize, len: usize },
    #[error("output has {planes} planes; sampler requires {buses} stereo buses")]
    Buses { buses: usize, planes: usize },
}
