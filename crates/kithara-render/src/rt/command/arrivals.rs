use kithara_command::{Due, LevelInbox, Target};
use kithara_signal::SessionFrame;
use kithara_sync::SessionAnchor;

use super::{
    super::{
        processor::Deck,
        track::{PlayerTrack, ReadPcm},
    },
    state::{Armed, EndAction, RenderClock, shifted_slot},
};
use crate::bridge::{
    DeckFxChange, DeckPart, DeckProtocol, DeckRefusal, Returned, Slot, SourceGeneration,
};

impl Deck {
    pub(crate) fn arrivals(&mut self, level: &mut LevelInbox<'_, DeckProtocol>) {
        self.release_armed(level);
        while let Some(deferred) = level.next_deferred() {
            let (from, action) = match deferred.commands() {
                [DeckPart::Chain { from, to }]
                | [DeckPart::Chain { from, to }, DeckPart::SourceGuard(_)] => {
                    (*from, EndAction::Chain { to: *to })
                }
                [DeckPart::Adopt { slot, segment }]
                | [DeckPart::Adopt { slot, segment }, DeckPart::SourceGuard(_)] => {
                    (*slot, EndAction::Adopt { segment: *segment })
                }
                _ => {
                    deferred.refuse(DeckRefusal::Deferral);
                    continue;
                }
            };
            if let Err(reason) = self.validate(deferred.commands()) {
                deferred.refuse(reason);
                continue;
            }
            if self.armed[from.index()].is_some() {
                deferred.refuse(DeckRefusal::Occupied { slot: from });
                continue;
            }
            if let Some(seq) = deferred.park() {
                self.armed[from.index()] = Some(Armed { seq, action });
            }
        }
    }

    pub(crate) fn fire_ended(
        &mut self,
        level: &mut LevelInbox<'_, DeckProtocol>,
        start: SessionFrame,
        at: SessionFrame,
        context_valid: bool,
        read_pcm: ReadPcm,
    ) {
        loop {
            let next =
                self.armed
                    .iter()
                    .enumerate()
                    .filter_map(|(index, armed)| {
                        let armed = (*armed)?;
                        let from = Slot::new(u16::try_from(index).ok()?);
                        (!matches!(armed.action, EndAction::ContinueSource { .. })
                            && self.tracks.at(from).is_some_and(|track| {
                                track.state() == crate::bridge::SlotState::Ended
                            }))
                        .then_some((index, armed))
                    })
                    .min_by_key(|(_, armed)| armed.seq);
            let Some((index, armed)) = next else { break };
            self.armed[index] = None;
            let Some(mut due) = level.resume(armed.seq, start, at) else {
                continue;
            };
            if let Err(refusal) = self.validate(due.commands()) {
                due.refuse(refusal);
                continue;
            }
            let seq = due.seq();
            let part = due.commands_mut().remove(0);
            self.interrupt_output(&mut due, &part);
            match &part {
                DeckPart::Chain { from, to } => {
                    self.interrupt_stop(&mut due, *from, 0);
                    if to != from {
                        self.interrupt_stop(&mut due, *to, 0);
                    }
                }
                _ => {
                    if let Some(slot) = shifted_slot(&part) {
                        self.interrupt_stop(&mut due, slot, 0);
                    }
                }
            }
            if let Some(returned) = self.apply(part, at, seq, context_valid, read_pcm, None) {
                due.commands_mut().push(returned);
            }
            due.apply(());
            self.resolve_armed(level, start, at);
        }
    }

    pub(in crate::rt) fn release_armed(&mut self, level: &LevelInbox<'_, DeckProtocol>) {
        for entry in &mut self.armed {
            if entry.is_some_and(|armed| !level.is_parked(armed.seq)) {
                *entry = None;
            }
        }
    }

    pub(crate) fn resolve_armed(
        &mut self,
        level: &mut LevelInbox<'_, DeckProtocol>,
        start: SessionFrame,
        at: SessionFrame,
    ) {
        self.retire_stale_armed(level, start, at);
        self.release_armed(level);
        for index in 0..self.armed.len() {
            let Some(armed) = self.armed[index] else {
                continue;
            };
            let from = Slot::new(u16::try_from(index).unwrap_or(u16::MAX));
            let refusal = if self.tracks.at(from).is_none() {
                Some(DeckRefusal::Empty { slot: from })
            } else {
                match armed.action {
                    EndAction::Chain { to } if self.tracks.at(to).is_none() => {
                        Some(DeckRefusal::Empty { slot: to })
                    }
                    EndAction::Adopt { segment }
                        if self
                            .tracks
                            .at(from)
                            .is_some_and(|track| segment <= track.segment()) =>
                    {
                        Some(DeckRefusal::Outdated { slot: from })
                    }
                    _ => None,
                }
            };
            if let Some(refusal) = refusal {
                self.armed[index] = None;
                if let Some(due) = level.resume(armed.seq, start, at) {
                    due.refuse(refusal);
                }
            }
        }
    }

    pub(crate) fn take_due(
        &mut self,
        due: Due<'_, DeckProtocol>,
        clock: RenderClock<'_, '_>,
        read_pcm: ReadPcm,
    ) {
        self.take_due_with_prefix(due, clock, read_pcm, None);
    }

    pub(super) fn take_due_with_prefix(
        &mut self,
        mut due: Due<'_, DeckProtocol>,
        clock: RenderClock<'_, '_>,
        read_pcm: ReadPcm,
        prefix: Option<super::super::track::CutPrefix>,
    ) {
        let musical_anchor = match self.validate_due(due.commands(), due.at(), clock) {
            Ok(anchor) => anchor,
            Err(reason) => {
                due.refuse(reason);
                return;
            }
        };
        if matches!(due.commands(), [DeckPart::SwapSource { .. }]) {
            self.swap_due(due);
            return;
        }
        let context_valid = clock.is_valid();
        let cut = match self.prepare_continuation(&mut due, context_valid, prefix) {
            Ok(super::continuation::Preparation::Ready(cut)) => cut,
            Ok(super::continuation::Preparation::Pending { from, prefix }) => {
                self.request_continuation_pcm(due.commands(), 0, |pcm, _, _| pcm.request_refill());
                let checked = due.at();
                self.armed[from.index()] = Some(Armed {
                    seq: due.defer(),
                    action: EndAction::ContinueSource {
                        checked,
                        prefix,
                        epoch: self.epoch,
                    },
                });
                return;
            }
            Err(reason) => {
                due.refuse(reason);
                return;
            }
        };
        let at = due.at();
        RenderClock::rebase_parts(musical_anchor, due.commands_mut(), at);
        let seq = due.seq();
        let length = due.commands().len();
        for remaining in (0..length).rev() {
            let part = due.commands_mut().remove(0);
            self.interrupt_programs(&mut due, &part);
            if !cut.is_some_and(|cut| cut.carries(&part)) {
                self.interrupt_output(&mut due, &part);
            }
            if let Some(slot) = shifted_slot(&part) {
                self.interrupt_stop(&mut due, slot, remaining);
            }
            if let Some(returned) = self.apply(part, at, seq, context_valid, read_pcm, cut) {
                due.commands_mut().push(returned);
            }
        }
        if !self.output_finished(due.commands(), seq) {
            due.commit();
        } else {
            due.apply(());
        }
    }

    pub(in crate::rt) fn validate(&mut self, commands: &[DeckPart]) -> Result<(), DeckRefusal> {
        self.validate_source(commands)?;
        self.validate_output_programs(commands)?;
        self.validate_programs(commands)?;
        for (entry, slot) in self.held.iter_mut().zip(self.tracks.slots()) {
            *entry = self.tracks.at(slot).map(PlayerTrack::segment);
        }
        for part in commands {
            match part {
                DeckPart::Attach { slot, segment, .. } => {
                    let Some(entry) = self.held.get_mut(slot.index()) else {
                        return Err(DeckRefusal::Empty { slot: *slot });
                    };
                    if entry.is_some() {
                        return Err(DeckRefusal::Occupied { slot: *slot });
                    }
                    *entry = Some(*segment);
                }
                DeckPart::Detach { slot } => {
                    let Some(entry) = self
                        .held
                        .get_mut(slot.index())
                        .filter(|entry| entry.is_some())
                    else {
                        return Err(DeckRefusal::Empty { slot: *slot });
                    };
                    *entry = None;
                }
                DeckPart::Adopt { slot, segment } => {
                    let Some(entry) = self
                        .held
                        .get_mut(slot.index())
                        .filter(|entry| entry.is_some())
                    else {
                        return Err(DeckRefusal::Empty { slot: *slot });
                    };
                    if entry.is_some_and(|current| *segment <= current) {
                        return Err(DeckRefusal::Outdated { slot: *slot });
                    }
                    *entry = Some(*segment);
                }
                DeckPart::Replace { slot, segment, .. } => {
                    let Some(entry) = self.held.get_mut(slot.index()) else {
                        return Err(DeckRefusal::Empty { slot: *slot });
                    };
                    *entry = Some(*segment);
                }
                DeckPart::Start { slot, .. }
                | DeckPart::Stop { slot, .. }
                | DeckPart::Fade { slot, .. } => {
                    if !self.held.get(slot.index()).is_some_and(Option::is_some) {
                        return Err(DeckRefusal::Empty { slot: *slot });
                    }
                }
                DeckPart::Chain { from, to } => {
                    for slot in [*from, *to] {
                        if !self.held.get(slot.index()).is_some_and(Option::is_some) {
                            return Err(DeckRefusal::Empty { slot });
                        }
                    }
                }
                DeckPart::Fx(change) => {
                    self.validate_fx(change)?;
                }
                DeckPart::ContinueSource { .. }
                | DeckPart::SourceGuard(_)
                | DeckPart::SwapSource { .. }
                | DeckPart::Clock { .. }
                | DeckPart::Mix(_)
                | DeckPart::OutputMeter(_)
                | DeckPart::Eq(_)
                | DeckPart::GainProgram { .. }
                | DeckPart::Program { .. }
                | DeckPart::Returned(_) => {}
            }
        }
        Ok(())
    }

    /// Admits a batch by the generation of the active source. A swap stands
    /// alone and names the active generation. Any other source command MUST
    /// carry the active guard, except before the deck's first swap.
    pub(in crate::rt) fn validate_source(&self, commands: &[DeckPart]) -> Result<(), DeckRefusal> {
        if commands
            .iter()
            .any(|part| matches!(part, DeckPart::SwapSource { .. }))
        {
            let [DeckPart::SwapSource { expected, next, .. }] = commands else {
                return Err(DeckRefusal::InvalidSource);
            };
            if *expected != self.generation {
                return Err(DeckRefusal::StaleGeneration);
            }
            if next.get() != self.generation.get().saturating_add(1) {
                return Err(DeckRefusal::InvalidSource);
            }
            return Ok(());
        }
        match source_guard(commands) {
            Some(guard) if guard != self.generation => Err(DeckRefusal::StaleGeneration),
            None if self.generation != SourceGeneration::INITIAL
                && commands.iter().any(DeckPart::source_bound) =>
            {
                Err(DeckRefusal::StaleGeneration)
            }
            _ => Ok(()),
        }
    }

    /// Applies a standalone swap batch; the displaced state leaves in the receipt.
    fn swap_due(&mut self, mut due: Due<'_, DeckProtocol>) {
        let part = due.commands_mut().remove(0);
        match part {
            DeckPart::SwapSource {
                expected,
                next,
                mut prepared,
            } => {
                if let Err(reason) = self.swap_source(&mut due, &mut prepared, next) {
                    due.commands_mut().push(DeckPart::SwapSource {
                        expected,
                        next,
                        prepared,
                    });
                    due.refuse(reason);
                    return;
                }
                due.commands_mut()
                    .push(DeckPart::Returned(Returned::Source(prepared)));
                due.apply(());
            }
            other => {
                due.commands_mut().push(other);
                due.refuse(DeckRefusal::InvalidSource);
            }
        }
    }

    /// Refuses the parked deferrals of a displaced source.
    fn retire_stale_armed(
        &mut self,
        level: &mut LevelInbox<'_, DeckProtocol>,
        start: SessionFrame,
        at: SessionFrame,
    ) {
        for entry in &mut self.stale_armed {
            if let Some(armed) = entry.take()
                && let Some(due) = level.resume(armed.seq, start, at)
            {
                due.refuse(DeckRefusal::StaleGeneration);
            }
        }
    }

    fn validate_due(
        &mut self,
        commands: &[DeckPart],
        at: SessionFrame,
        clock: RenderClock<'_, '_>,
    ) -> Result<Option<SessionAnchor>, DeckRefusal> {
        let musical_anchor = clock.musical_anchor(commands, at)?;
        if commands
            .iter()
            .any(|part| matches!(part, DeckPart::Chain { .. }))
        {
            return Err(DeckRefusal::Deferral);
        }
        self.validate(commands)?;
        Self::validate_program_at(commands, at)?;
        if !clock.is_valid()
            && commands.iter().any(|part| {
                matches!(
                    part,
                    DeckPart::GainProgram { .. } | DeckPart::Program { .. }
                )
            })
        {
            return Err(DeckRefusal::AxisRestarted);
        }
        Ok(musical_anchor)
    }

    /// Check an FX change against the unit it names.
    fn validate_fx(&self, change: &DeckFxChange) -> Result<(), DeckRefusal> {
        let unit = change.unit();
        if unit >= self.render.fx_units() {
            Err(DeckRefusal::MissingFxUnit { unit })
        } else {
            Ok(())
        }
    }
}

fn source_guard(commands: &[DeckPart]) -> Option<SourceGeneration> {
    commands.iter().find_map(|part| match part {
        DeckPart::SourceGuard(generation) => Some(*generation),
        _ => None,
    })
}
