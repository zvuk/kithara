use std::{num::NonZeroU32, ops::Range};

use crate::{
    Command, Direction, ModRoute, Refusal, SampleBacking, SamplerConfig, SlotId, Start, VoiceId,
    ZeroRateMode, consts,
    voice::{Span, Voice, VoiceSlots},
};

#[derive(Clone, Copy, Debug)]
struct SlotExtent {
    frames: usize,
    unbuffered_dfd: bool,
}

pub(crate) struct State {
    voices: Vec<Option<Voice>>,
    extents: Vec<Option<SlotExtent>>,
    pub(crate) dfd_busy: Vec<Option<VoiceId>>,
    pub(crate) drone_busy: Vec<Option<VoiceId>>,
    max_mod_routes: usize,
}

impl State {
    pub(crate) fn new(cfg: &SamplerConfig) -> Self {
        Self {
            voices: vec![None; cfg.voices.get()],
            extents: vec![None; cfg.slots.get()],
            dfd_busy: vec![None; cfg.dfd_streams],
            drone_busy: vec![None; cfg.max_drone_voices],
            max_mod_routes: cfg.mod_routes,
        }
    }

    pub(crate) fn copy_from(&mut self, other: &Self) {
        self.voices.copy_from_slice(&other.voices);
        self.extents.copy_from_slice(&other.extents);
        self.dfd_busy.copy_from_slice(&other.dfd_busy);
        self.drone_busy.copy_from_slice(&other.drone_busy);
        self.max_mod_routes = other.max_mod_routes;
    }

    pub(crate) fn voices(&self) -> &[Option<Voice>] {
        &self.voices
    }

    pub(crate) fn voices_mut(&mut self) -> &mut [Option<Voice>] {
        &mut self.voices
    }

    pub(crate) fn slot_index_of(&self, id: VoiceId) -> Option<usize> {
        self.voices
            .iter()
            .position(|entry| entry.is_some_and(|voice| voice.id == id))
    }

    pub(crate) fn clear_finished(&mut self, slot_idx: usize) -> Option<(VoiceId, VoiceSlots)> {
        let voice = self.voices.get_mut(slot_idx)?.take()?;
        free_aux(&mut self.dfd_busy, voice.slots.dfd);
        free_aux(&mut self.drone_busy, voice.slots.drone);
        Some((voice.id, voice.slots))
    }

    pub(crate) fn step(&mut self, command: &Command, rate: NonZeroU32) -> Result<(), Refusal> {
        match command {
            Command::Start(start) => self.start(start, rate),
            Command::Release(id) => self.release(*id, rate),
            Command::Stop(id) => {
                self.clear_finished(self.slot_index_of(*id).ok_or(Refusal::Unknown(*id))?);
                Ok(())
            }
            Command::Gain { voice, gain } => {
                require(gain.is_finite(), Refusal::Gain(*voice))?;
                self.live_mut(*voice)?.gain = *gain;
                Ok(())
            }
            Command::Rate { voice, rate: next } => self.set_rate(*voice, *next),
            Command::Scrub { voice, position } => self.scrub(*voice, *position),
            Command::Loop { voice, span } => self.set_loop(*voice, span.as_ref()),
            Command::Envelope { voice, adsr } => {
                require(adsr.is_valid(), Refusal::Envelope(*voice))?;
                self.live_mut(*voice)?.envelope.update(*adsr);
                Ok(())
            }
            Command::Filter { voice, filter } => {
                require(filter.is_valid(), Refusal::Filter(*voice))?;
                self.live_mut(*voice)?.filter = *filter;
                Ok(())
            }
            Command::Lfo { voice, lfo } => {
                require(lfo.is_valid(), Refusal::Lfo(*voice))?;
                self.live_mut(*voice)?
                    .lfo
                    .retarget(*lfo, f64::from(rate.get()));
                Ok(())
            }
            Command::Modulate { voice, routes } => {
                self.slot_index_of(*voice).ok_or(Refusal::Unknown(*voice))?;
                validate_routes(*voice, routes, self.max_mod_routes)
            }
            #[cfg(feature = "dfd")]
            Command::AttachTail { voice, .. } => require(
                self.live_mut(*voice)?.slots.dfd.is_some(),
                Refusal::NotDfd(*voice),
            ),
            Command::Bind { slot, backing } => self.bind(*slot, backing.as_ref()),
            Command::Cancel(_) => Ok(()),
        }
    }

    fn live_mut(&mut self, id: VoiceId) -> Result<&mut Voice, Refusal> {
        self.voices
            .iter_mut()
            .find_map(|entry| entry.as_mut().filter(|voice| voice.id == id))
            .ok_or(Refusal::Unknown(id))
    }

    fn start(&mut self, start: &Start, rate: NonZeroU32) -> Result<(), Refusal> {
        let id = start.voice();
        let extent = self.extent_of(start.slot())?;
        require(self.slot_index_of(id).is_none(), Refusal::Live(id))?;
        let rev_dfd = extent.unbuffered_dfd && start.direction() == Direction::Reverse;
        require(!rev_dfd, Refusal::ReverseDfd(id))?;
        validate_start_params(start, self.max_mod_routes)?;
        let span = start
            .span()
            .map(|r| Span::within(r, extent.frames).ok_or(Refusal::Span(id)))
            .transpose()?;
        let drone = self.reserve_drone_for_rate(id, start.rate(), start.zero_rate())?;
        let dfd = extent
            .unbuffered_dfd
            .then(|| reserve_aux(&mut self.dfd_busy, id).ok_or(Refusal::DfdStreams))
            .transpose()?;
        let free = self
            .voices
            .iter_mut()
            .find(|e| e.is_none())
            .ok_or(Refusal::Voices)?;
        *free = Some(Voice::start(
            start,
            extent.frames,
            span,
            (rate, VoiceSlots { dfd, drone }),
        ));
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
        let (zero_mode, has_drone) = {
            let voice = self.live_mut(id)?;
            (voice.zero_rate, voice.slots.drone)
        };
        if next == 0.0 && zero_mode == ZeroRateMode::DronePad {
            let drone = has_drone.map_or_else(
                || reserve_aux(&mut self.drone_busy, id).ok_or(Refusal::DroneVoices),
                Ok,
            )?;
            let voice = self.live_mut(id)?;
            voice.slots.drone = Some(drone);
            voice.rate = 0.0;
            return Ok(());
        }
        require(positive_rate(next), Refusal::Rate(id))?;
        self.live_mut(id)?.rate = next;
        Ok(())
    }

    fn scrub(&mut self, id: VoiceId, position: f64) -> Result<(), Refusal> {
        require(position.is_finite(), Refusal::Scrub(id))?;
        let frames = self.extent_of(self.live_mut(id)?.slot)?.frames;
        self.live_mut(id)?.scrub(position, frames);
        Ok(())
    }

    fn set_loop(&mut self, id: VoiceId, span: Option<&Range<usize>>) -> Result<(), Refusal> {
        let frames = self.extent_of(self.live_mut(id)?.slot)?.frames;
        self.live_mut(id)?.span = span
            .map(|range| Span::within(range, frames).ok_or(Refusal::Span(id)))
            .transpose()?;
        Ok(())
    }

    fn bind(&mut self, slot: SlotId, backing: Option<&SampleBacking>) -> Result<(), Refusal> {
        *self.extents.get_mut(slot.0).ok_or(Refusal::Slot(slot))? =
            backing.map(|item| SlotExtent {
                frames: item.frames(),
                unbuffered_dfd: item.is_unbuffered_dfd(),
            });
        while let Some(idx) = self
            .voices
            .iter()
            .position(|entry| entry.is_some_and(|voice| voice.slot == slot))
        {
            self.clear_finished(idx);
        }
        Ok(())
    }

    fn extent_of(&self, slot: SlotId) -> Result<SlotExtent, Refusal> {
        self.extents
            .get(slot.0)
            .copied()
            .ok_or(Refusal::Slot(slot))?
            .ok_or(Refusal::Unbound(slot))
    }

    fn reserve_drone_for_rate(
        &mut self,
        id: VoiceId,
        rate: f64,
        mode: ZeroRateMode,
    ) -> Result<Option<usize>, Refusal> {
        if rate == 0.0 && mode == ZeroRateMode::DronePad {
            return Ok(Some(
                reserve_aux(&mut self.drone_busy, id).ok_or(Refusal::DroneVoices)?,
            ));
        }
        require(positive_rate(rate), Refusal::Rate(id))?;
        Ok(None)
    }
}

fn validate_start_params(start: &Start, max_mod_routes: usize) -> Result<(), Refusal> {
    let id = start.voice();
    require(start.gain().is_finite(), Refusal::Gain(id))?;
    require(start.adsr().is_valid(), Refusal::Envelope(id))?;
    require(start.filter().is_valid(), Refusal::Filter(id))?;
    require(start.lfo().is_valid(), Refusal::Lfo(id))?;
    validate_routes(id, start.routes(), max_mod_routes)
}

fn require(ok: bool, err: Refusal) -> Result<(), Refusal> {
    ok.then_some(()).ok_or(err)
}

fn positive_rate(rate: f64) -> bool {
    rate.is_finite() && rate > 0.0 && rate <= consts::MAX_RATE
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

fn free_aux(table: &mut [Option<VoiceId>], index: Option<usize>) {
    if let Some(slot) = index.and_then(|idx| table.get_mut(idx)) {
        *slot = None;
    }
}
