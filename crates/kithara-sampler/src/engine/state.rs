use std::{num::NonZeroU32, ops::Range};

use kithara_signal::OutputContext;

use crate::{
    Command, Direction, ModRoute, Refusal, SampleBacking, SamplerConfig, SlotId, Start, VoiceId,
    ZeroRateMode, consts,
    voice::{Span, Voice},
};

type Bank = [Option<SampleBacking>];

fn entry(table: &Bank, slot: SlotId) -> Result<&SampleBacking, Refusal> {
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
                range.start >= *lo && range.end <= *lo + clip.pcm().frames().get()
            });
        require(buffered, Refusal::Unbuffered(id))?;
    }
    Ok(Some(span))
}

pub(crate) struct State {
    pub(crate) dfd_busy: Vec<Option<VoiceId>>,
    pub(super) voices: Vec<Option<Voice>>,
    max_drones: usize,
    max_mod_routes: usize,
}

impl State {
    pub(super) fn new(cfg: &SamplerConfig) -> Self {
        Self {
            voices: vec![None; cfg.voices.get()],
            dfd_busy: vec![None; cfg.dfd_streams],
            max_drones: cfg.max_drone_voices.min(cfg.voices.get()),
            max_mod_routes: cfg.mod_routes,
        }
    }

    pub(super) fn copy_from(&mut self, other: &Self) {
        self.voices.copy_from_slice(&other.voices);
        self.dfd_busy.copy_from_slice(&other.dfd_busy);
    }

    pub(super) fn slot_index_of(&self, id: VoiceId) -> Option<usize> {
        self.voices
            .iter()
            .position(|entry| entry.is_some_and(|voice| voice.id == id))
    }

    pub(super) fn clear_finished(&mut self, idx: usize) -> Option<usize> {
        let stream = self.voices[idx].take()?.dfd?;
        self.dfd_busy[stream] = None;
        Some(stream)
    }

    pub(super) fn step(
        &mut self,
        table: &Bank,
        command: &Command,
        output: &OutputContext,
    ) -> Result<(), Refusal> {
        let rate = output.sample_rate();
        match command {
            Command::Start(start) => self.start(start, rate, entry(table, start.slot())?)?,
            Command::Release(id) => self.release(*id, rate)?,
            Command::Stop(id) => {
                self.clear_finished(self.slot_index_of(*id).ok_or(Refusal::Unknown(*id))?);
            }
            Command::Gain { .. }
            | Command::Rate { .. }
            | Command::Scrub { .. }
            | Command::Loop { .. } => self.step_motion(table, command)?,
            Command::Epoch(epoch) => require(*epoch == output.session_epoch(), Refusal::Epoch)?,
            Command::Bind { slot, .. } => {
                require(slot.0 < table.len(), Refusal::Slot(*slot))?;
                let removed = self
                    .voices
                    .iter_mut()
                    .filter_map(|e| e.take_if(|v| v.slot == *slot)?.dfd);
                for idx in removed {
                    self.dfd_busy[idx] = None;
                }
            }
            Command::Cancel(_) => {}
            _ => self.step_dsp(table, command, rate)?,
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
                v.scrub(*position, entry(table, v.slot)?.frames());
            }
            Command::Loop { voice, span } => {
                let v = self.live_mut(*voice)?;
                v.span = checked_span(entry(table, v.slot)?, *voice, span.as_ref())?;
            }
            _ => {}
        }
        Ok(())
    }

    fn step_dsp(
        &mut self,
        table: &Bank,
        command: &Command,
        rate: NonZeroU32,
    ) -> Result<(), Refusal> {
        let _ = table;
        match command {
            Command::Envelope { voice, adsr } => {
                require(adsr.is_valid(), Refusal::Envelope(*voice))?;
                self.live_mut(*voice)?.envelope.update(*adsr);
            }
            Command::Filter { voice, filter } => {
                require(filter.is_valid(rate), Refusal::Filter(*voice))?;
                self.live_mut(*voice)?.filter = *filter;
            }
            Command::Lfo { voice, lfo } => {
                require(lfo.is_valid(), Refusal::Lfo(*voice))?;
                self.live_mut(*voice)?
                    .lfo
                    .retarget(*lfo, f64::from(rate.get()));
            }
            Command::Modulate { voice, routes } => {
                self.live_mut(*voice)?;
                validate_routes(*voice, routes, self.max_mod_routes)?;
            }
            #[cfg(feature = "dfd")]
            Command::AttachTail { voice, tail } => {
                let v = self.live_mut(*voice)?;
                require(v.dfd.is_some(), Refusal::NotDfd(*voice))?;
                if let Some(tail) = tail {
                    let SampleBacking::Dfd(d) = entry(table, v.slot)? else {
                        return Err(Refusal::NotDfd(*voice));
                    };
                    require(tail.covers(d), Refusal::Tail)?;
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn live_mut(&mut self, id: VoiceId) -> Result<&mut Voice, Refusal> {
        self.voices
            .iter_mut()
            .find_map(|entry| entry.as_mut().filter(|voice| voice.id == id))
            .ok_or(Refusal::Unknown(id))
    }

    fn start(
        &mut self,
        start: &Start,
        rate: NonZeroU32,
        item: &SampleBacking,
    ) -> Result<(), Refusal> {
        let id = start.voice();
        let streamed = matches!(item, SampleBacking::Dfd(d) if !d.is_fully_resident());
        let rev_dfd = streamed && start.direction() == Direction::Reverse;
        require(!rev_dfd, Refusal::ReverseDfd(id))?;
        self.validate_rate(id, start.rate(), start.zero_rate(), streamed)?;
        validate_start_params(start, self.max_mod_routes, rate)?;
        let span = checked_span(item, id, start.span())?;
        let drone = (start.rate() == 0.0)
            .then(|| self.drone_slot())
            .transpose()?;
        let dfd = streamed
            .then(|| reserve_aux(&mut self.dfd_busy, id).ok_or(Refusal::DfdStreams))
            .transpose()?;
        let free = self
            .voices
            .iter_mut()
            .find(|e| e.is_none())
            .ok_or(Refusal::Voices)?;
        *free = Some(Voice::start(start, item.frames(), span, rate, dfd, drone));
        Ok(())
    }

    fn release(&mut self, id: VoiceId, rate: NonZeroU32) -> Result<(), Refusal> {
        let voice = self.live_mut(id)?;
        voice.envelope.release(rate);
        if voice.envelope.is_done() {
            self.clear_finished(self.slot_index_of(id).ok_or(Refusal::Unknown(id))?);
        }
        Ok(())
    }

    fn set_rate(&mut self, id: VoiceId, next: f64) -> Result<(), Refusal> {
        let v = self.live_mut(id)?;
        let (mode, streamed, current) = (v.zero_rate, v.dfd.is_some(), v.drone);
        self.validate_rate(id, next, mode, streamed)?;
        if next == 0.0 && current.is_none() {
            let slot = self.drone_slot()?;
            self.live_mut(id)?.drone = Some(slot);
        }
        self.live_mut(id)?.rate = next;
        Ok(())
    }

    fn drone_slot(&self) -> Result<usize, Refusal> {
        (0..self.max_drones)
            .find(|&slot| !self.voices.iter().flatten().any(|v| v.drone == Some(slot)))
            .ok_or(Refusal::DroneVoices)
    }

    fn validate_rate(
        &self,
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
}

fn validate_start_params(
    start: &Start,
    max_mod_routes: usize,
    rate: NonZeroU32,
) -> Result<(), Refusal> {
    let id = start.voice();
    require(start.gain().is_finite(), Refusal::Gain(id))?;
    require(start.adsr().is_valid(), Refusal::Envelope(id))?;
    require(start.filter().is_valid(rate), Refusal::Filter(id))?;
    require(start.lfo().is_valid(), Refusal::Lfo(id))?;
    validate_routes(id, start.routes(), max_mod_routes)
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
