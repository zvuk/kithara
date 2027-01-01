use std::{
    num::{NonZeroU32, NonZeroU64},
    ops::Range,
};

use kithara_signal::OutputContext;

use crate::{
    BusId, Command, Direction, ModRoute, Refusal, SampleBacking, SamplerConfig, SlotConfig, SlotId,
    Start, VoiceId, ZeroRateMode, consts,
    control::Trigger,
    voice::{Span, Voice},
};

type Bank = [Option<SlotConfig>];

fn entry(table: &Bank, slot: SlotId) -> Result<&SlotConfig, Refusal> {
    table
        .get(slot.0)
        .ok_or(Refusal::Slot(slot))?
        .as_ref()
        .ok_or(Refusal::Unbound(slot))
}

fn checked_span(
    item: &SampleBacking,
    id: VoiceId,
    range: Option<&Range<usize>>,
) -> Result<Option<Span>, Refusal> {
    let Some(range) = range else { return Ok(None) };
    let span = Span::within(range, item.frames()).ok_or(Refusal::Span(id))?;
    if let SampleBacking::Dfd(d) = item {
        let buffered = range.end <= d.head_frames()
            || d.loop_head().is_some_and(|(lo, clip)| {
                range.start >= *lo && range.end <= *lo + clip.region().len()
            });
        require(buffered, Refusal::Unbuffered(id))?;
    }
    Ok(Some(span))
}

pub(crate) struct State {
    pub(crate) dfd_busy: Vec<Option<VoiceId>>,
    pub(super) voices: Vec<Option<Voice>>,
    pub(super) routes: Vec<Vec<ModRoute>>,
    max_drones: usize,
    max_mod_routes: usize,
    pub(super) bus_scope: NonZeroU64,
    pub(super) bus_count: usize,
}

impl State {
    pub(super) fn new(cfg: &SamplerConfig, max_drones: usize, bus_scope: NonZeroU64) -> Self {
        Self {
            dfd_busy: vec![None; cfg.dfd_streams],
            voices: vec![None; cfg.voices.get()],
            routes: (0..cfg.voices.get())
                .map(|_| Vec::with_capacity(cfg.mod_routes))
                .collect(),
            max_drones,
            max_mod_routes: cfg.mod_routes,
            bus_scope,
            bus_count: cfg.buses.get(),
        }
    }

    pub(super) fn clear_finished(&mut self, idx: usize) -> Option<usize> {
        let stream = self.voices[idx].take()?.dfd?;
        self.dfd_busy[stream] = None;
        Some(stream)
    }

    pub(super) fn copy_from(&mut self, other: &Self) {
        self.voices.copy_from_slice(&other.voices);
        for (dst, src) in self.routes.iter_mut().zip(&other.routes) {
            dst.clone_from(src);
        }
        self.dfd_busy.copy_from_slice(&other.dfd_busy);
    }

    fn drone_slot(&self) -> Result<usize, Refusal> {
        (0..self.max_drones)
            .find(|&slot| !self.voices.iter().flatten().any(|v| v.drone == Some(slot)))
            .ok_or(Refusal::DroneVoices)
    }

    fn live_mut(&mut self, id: VoiceId) -> Result<&mut Voice, Refusal> {
        self.voices
            .iter_mut()
            .find_map(|entry| {
                entry
                    .as_mut()
                    .filter(|voice| voice.id == id && !voice.envelope.is_done())
            })
            .ok_or(Refusal::Unknown(id))
    }

    pub(super) fn release(&mut self, id: VoiceId, rate: NonZeroU32) -> Option<()> {
        let index = self.slot_index_of(id)?;
        let voice = self.voices[index].as_mut()?;
        voice.envelope.release(rate);
        Some(())
    }

    fn resolve_bus(&self, bus: Option<BusId>) -> Result<usize, Refusal> {
        match bus {
            None => Ok(0),
            Some(id) if id.scope == self.bus_scope && id.index < self.bus_count => Ok(id.index),
            Some(id) => Err(Refusal::Bus(id)),
        }
    }

    fn set_rate(&mut self, id: VoiceId, next: f64) -> Result<(), Refusal> {
        let v = self.live_mut(id)?;
        let (mode, streamed, current) = (v.zero_rate, v.dfd.is_some(), v.drone);
        validate_rate(id, next, mode, streamed)?;
        if next == 0.0 && current.is_none() {
            let slot = self.drone_slot()?;
            self.live_mut(id)?.drone = Some(slot);
        }
        self.live_mut(id)?.set_rate(next);
        Ok(())
    }

    pub(super) fn slot_index_of(&self, id: VoiceId) -> Option<usize> {
        self.voices.iter().position(|entry| {
            entry.is_some_and(|voice| voice.id == id && !voice.envelope.is_done())
        })
    }

    fn start(
        &mut self,
        command: &mut Start,
        config: &SlotConfig,
        velocity: f32,
        output: &OutputContext,
    ) -> Result<(), Refusal> {
        let mut resolved = command.resolve(config);
        resolved.gain *= velocity;
        let start = &resolved;
        let item = &config.backing;
        let rate = output.sample_rate();
        let id = start.voice;
        let (streamed, span, bus) = self.validate_start(start, Some(rate), item)?;
        let drone = (start.rate == 0.0).then(|| self.drone_slot()).transpose()?;
        let dfd = streamed
            .then(|| reserve_aux(&mut self.dfd_busy, id).ok_or(Refusal::DfdStreams))
            .transpose()?;
        let free = self
            .voices
            .iter()
            .position(Option::is_none)
            .ok_or(Refusal::Voices)?;
        self.routes[free].clear();
        self.routes[free].extend_from_slice(start.routes);
        self.voices[free] = Some(Voice::start(
            start,
            item.frames(),
            span,
            rate,
            dfd,
            drone,
            bus,
        ));
        if let Some(old) = &command.previous {
            require(old.epoch == output.session_epoch(), Refusal::Epoch)?;
            command.skipped = self.release(old.id, rate).is_none();
        }
        Ok(())
    }

    pub(super) fn attack(
        &mut self,
        table: &Bank,
        id: VoiceId,
        slot: SlotId,
        velocity: f32,
        output: &OutputContext,
    ) -> Result<(), Refusal> {
        let config = entry(table, slot)?;
        if !matches!(config.backing, SampleBacking::Resident(_)) {
            return Err(Refusal::Unbuffered(id));
        }
        let mut start = Start::new(slot);
        start.voice = id;
        self.start(&mut start, config, velocity, output)
    }

    pub(super) fn step(
        &mut self,
        table: &Bank,
        command: &mut Command,
        output: &OutputContext,
    ) -> Result<(), Refusal> {
        let rate = output.sample_rate();
        let update = matches!(command, Command::SetSlot { .. });
        match command {
            Command::Start(start) => {
                let config = entry(table, start.slot())?;
                self.start(start, config, 1.0, output)?;
            }
            Command::Release(id) => self.release(*id, rate).ok_or(Refusal::Unknown(*id))?,
            Command::Stop(id) => {
                self.clear_finished(self.slot_index_of(*id).ok_or(Refusal::Unknown(*id))?);
            }
            Command::Gain { .. }
            | Command::Rate { .. }
            | Command::Scrub { .. }
            | Command::Loop { .. } => self.step_motion(table, command)?,
            Command::Bind {
                slot,
                backing: config,
            }
            | Command::SetSlot { slot, config } => {
                let current = table.get(slot.0).ok_or(Refusal::Slot(*slot))?;
                if let Some(next) = config {
                    self.validate_slot(*slot, next, Some(rate))?;
                    if update
                        && current
                            .as_ref()
                            .is_some_and(|old| old.backing.same_source(&next.backing))
                    {
                        return Ok(());
                    }
                }
                let removed = self
                    .voices
                    .iter_mut()
                    .filter_map(|e| e.take_if(|v| v.slot == *slot)?.dfd);
                for idx in removed {
                    self.dfd_busy[idx] = None;
                }
            }
            _ => step_dsp(self, table, command, rate)?,
        }
        Ok(())
    }

    fn step_motion(&mut self, table: &Bank, command: &Command) -> Result<(), Refusal> {
        match command {
            Command::Gain { voice, gain } => {
                require(gain.is_finite(), Refusal::Gain(*voice))?;
                self.live_mut(*voice)?.gain = *gain;
            }
            Command::Rate { voice, rate: next } => self.set_rate(*voice, *next)?,
            Command::Scrub { voice, position } => {
                require(position.is_finite(), Refusal::Scrub(*voice))?;
                let v = self.live_mut(*voice)?;
                require(v.dfd.is_none(), Refusal::Unbuffered(*voice))?;
                v.scrub(*position, entry(table, v.slot)?.backing.frames());
            }
            Command::Loop { voice, span } => {
                let v = self.live_mut(*voice)?;
                v.span = checked_span(&entry(table, v.slot)?.backing, *voice, span.as_ref())?;
            }
            _ => {}
        }
        Ok(())
    }

    pub(super) fn sweep_finished(&mut self) {
        let finished = self
            .voices
            .iter_mut()
            .filter_map(|entry| entry.take_if(|voice| voice.envelope.is_done())?.dfd);
        for stream in finished {
            self.dfd_busy[stream] = None;
        }
    }

    pub(super) fn validate_slot(
        &self,
        slot: SlotId,
        config: &SlotConfig,
        rate: Option<NonZeroU32>,
    ) -> Result<(), Refusal> {
        let start = Start::new(slot);
        let trigger = start.resolve(config);
        self.validate_start(&trigger, rate, &config.backing)?;
        require(
            trigger.rate != 0.0 || self.max_drones != 0,
            Refusal::DroneVoices,
        )
    }

    fn validate_start(
        &self,
        start: &Trigger<'_>,
        rate: Option<NonZeroU32>,
        item: &SampleBacking,
    ) -> Result<(bool, Option<Span>, usize), Refusal> {
        let id = start.voice;
        let streamed = matches!(item, SampleBacking::Dfd(d) if !d.is_fully_resident());
        let rev_dfd = streamed && start.direction == Direction::Reverse;
        require(!rev_dfd, Refusal::ReverseDfd(id))?;
        validate_rate(id, start.rate, start.zero_rate, streamed)?;
        validate_start_params(start, self.max_mod_routes, rate)?;
        let span = checked_span(item, id, start.span)?;
        let bus = self.resolve_bus(start.bus)?;
        Ok((streamed, span, bus))
    }
}

fn step_dsp(
    state: &mut State,
    table: &Bank,
    command: &Command,
    rate: NonZeroU32,
) -> Result<(), Refusal> {
    let _ = table;
    match command {
        Command::Envelope { voice, adsr } => {
            require(adsr.is_valid(), Refusal::Envelope(*voice))?;
            state.live_mut(*voice)?.envelope.update(*adsr);
        }
        Command::Filter { voice, filter } => {
            require(filter.is_valid(Some(rate)), Refusal::Filter(*voice))?;
            state.live_mut(*voice)?.filter = *filter;
        }
        Command::Lfo { voice, lfo } => {
            require(lfo.is_valid(), Refusal::Lfo(*voice))?;
            state
                .live_mut(*voice)?
                .lfo
                .retarget(*lfo, f64::from(rate.get()));
        }
        Command::Modulate { voice, routes } => {
            let idx = state
                .slot_index_of(*voice)
                .ok_or(Refusal::Unknown(*voice))?;
            validate_routes(*voice, routes, state.max_mod_routes)?;
            state.routes[idx].clone_from(routes);
        }
        #[cfg(feature = "dfd")]
        Command::AttachTail { voice, tail } => {
            let v = state.live_mut(*voice)?;
            require(v.dfd.is_some(), Refusal::NotDfd(*voice))?;
            if let Some(tail) = tail {
                let SampleBacking::Dfd(d) = &entry(table, v.slot)?.backing else {
                    return Err(Refusal::NotDfd(*voice));
                };
                require(tail.covers(d), Refusal::Tail)?;
            }
        }
        _ => {}
    }
    Ok(())
}

fn validate_rate(
    id: VoiceId,
    rate: f64,
    mode: ZeroRateMode,
    streamed: bool,
) -> Result<(), Refusal> {
    if rate != 0.0 {
        return require(rate > 0.0 && rate <= consts::MAX_RATE, Refusal::Rate(id));
    }
    require(!streamed, Refusal::Unbuffered(id))?;
    require(mode == ZeroRateMode::DronePad, Refusal::Rate(id))
}

fn validate_start_params(
    start: &Trigger<'_>,
    max_mod_routes: usize,
    rate: Option<NonZeroU32>,
) -> Result<(), Refusal> {
    let id = start.voice;
    require(start.gain.is_finite(), Refusal::Gain(id))?;
    require(start.adsr.is_valid(), Refusal::Envelope(id))?;
    require(start.filter.is_valid(rate), Refusal::Filter(id))?;
    require(start.lfo.is_valid(), Refusal::Lfo(id))?;
    validate_routes(id, start.routes, max_mod_routes)
}

fn require(ok: bool, err: Refusal) -> Result<(), Refusal> {
    ok.then_some(()).ok_or(err)
}

fn validate_routes(id: VoiceId, routes: &[ModRoute], max: usize) -> Result<(), Refusal> {
    require(routes.len() <= max, Refusal::ModCapacity(id))?;
    require(routes.iter().all(ModRoute::is_valid), Refusal::ModRoute(id))
}

fn reserve_aux(table: &mut [Option<VoiceId>], id: VoiceId) -> Option<usize> {
    let idx = table.iter().position(Option::is_none)?;
    table[idx] = Some(id);
    Some(idx)
}
