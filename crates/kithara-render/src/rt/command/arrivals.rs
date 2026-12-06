use kithara_command::{Due, LevelInbox, Target};
use kithara_signal::SessionFrame;
use kithara_sync::SessionAnchor;
use kithara_warp::RenderContext;

use super::{
    super::{
        processor::Deck,
        track::{PlayerTrack, ReadPcm},
    },
    state::{Armed, EndAction, shifted_slot},
};
use crate::{
    CrossfadeEnvelope,
    bridge::{DeckFxChange, DeckPart, DeckProtocol, DeckRefusal, Fade, Slot},
};

#[derive(Clone, Copy)]
pub(crate) enum RenderClock<'a, 'spans> {
    Live(Option<&'a RenderContext<'spans>>),
    Prepared,
}

impl RenderClock<'_, '_> {
    const fn is_valid(self) -> bool {
        match self {
            Self::Live(context) => context.is_some(),
            Self::Prepared => true,
        }
    }

    fn musical_anchor(
        self,
        commands: &[DeckPart],
        at: SessionFrame,
    ) -> Result<Option<SessionAnchor>, DeckRefusal> {
        let Self::Live(context) = self else {
            return Ok(None);
        };
        let mut musical = commands
            .iter()
            .filter_map(part_envelope)
            .filter(|envelope| envelope.beats().is_some())
            .peekable();
        if musical.peek().is_none() {
            return Ok(None);
        }
        let anchor = context
            .and_then(|context| context.anchor_at(at))
            .ok_or(DeckRefusal::CrossfadeClock)?;
        for envelope in musical {
            envelope
                .rebase_at(anchor, at)
                .ok_or(DeckRefusal::CrossfadeClock)?;
        }
        Ok(Some(anchor))
    }
}

fn part_envelope(part: &DeckPart) -> Option<CrossfadeEnvelope> {
    match part {
        DeckPart::Start {
            fade: Fade::Crossfade(envelope),
            ..
        }
        | DeckPart::Stop {
            fade: Fade::Crossfade(envelope),
            ..
        }
        | DeckPart::Fade { envelope, .. } => Some(*envelope),
        _ => None,
    }
}

fn part_envelope_mut(part: &mut DeckPart) -> Option<&mut CrossfadeEnvelope> {
    match part {
        DeckPart::Start {
            fade: Fade::Crossfade(envelope),
            ..
        }
        | DeckPart::Stop {
            fade: Fade::Crossfade(envelope),
            ..
        }
        | DeckPart::Fade { envelope, .. } => Some(envelope),
        _ => None,
    }
}

impl Deck {
    pub(crate) fn arrivals(&mut self, level: &mut LevelInbox<'_, DeckProtocol>) {
        self.release_armed(level);
        while let Some(deferred) = level.next_deferred() {
            let (from, action) = match deferred.commands() {
                [DeckPart::Chain { from, to }] => (*from, EndAction::Chain { to: *to }),
                [DeckPart::Adopt { slot, segment }] => {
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
        let musical_anchor = match clock.musical_anchor(due.commands(), due.at()) {
            Ok(anchor) => anchor,
            Err(reason) => {
                due.refuse(reason);
                return;
            }
        };
        let context_valid = clock.is_valid();
        if due
            .commands()
            .iter()
            .any(|part| matches!(part, DeckPart::Chain { .. }))
        {
            due.refuse(DeckRefusal::Deferral);
            return;
        }
        if let Err(reason) = self.validate(due.commands()) {
            due.refuse(reason);
            return;
        }
        if let Err(reason) = Self::validate_program_at(due.commands(), due.at()) {
            due.refuse(reason);
            return;
        }
        if !context_valid
            && due.commands().iter().any(|part| {
                matches!(
                    part,
                    DeckPart::GainProgram { .. } | DeckPart::Program { .. }
                )
            })
        {
            due.refuse(DeckRefusal::AxisRestarted);
            return;
        }
        let cut = match self.prepare_continuation(&mut due, context_valid, prefix) {
            Ok(super::continuation::Preparation::Ready(cut)) => cut,
            Ok(super::continuation::Preparation::Pending { from, prefix }) => {
                self.request_continuation_pcm(due.commands(), 0, |pcm, _, _| pcm.request_refill());
                let checked = due.at();
                self.armed[from.index()] = Some(Armed {
                    seq: due.defer(),
                    action: EndAction::ContinueSource {
                        epoch: self.epoch,
                        checked,
                        prefix,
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
        if let Some(anchor) = musical_anchor {
            for part in due.commands_mut() {
                if let Some(envelope) = part_envelope_mut(part)
                    && envelope.beats().is_some()
                    && let Some((rebased, _)) = envelope.rebase_at(anchor, at)
                {
                    *envelope = rebased;
                }
            }
        }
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

    pub(crate) fn resolve_armed(
        &mut self,
        level: &mut LevelInbox<'_, DeckProtocol>,
        start: SessionFrame,
        at: SessionFrame,
    ) {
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

    pub(in crate::rt) fn validate(&mut self, commands: &[DeckPart]) -> Result<(), DeckRefusal> {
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

    /// Check an FX change against the unit it names.
    fn validate_fx(&self, change: &DeckFxChange) -> Result<(), DeckRefusal> {
        let unit = change.unit();
        if unit >= self.render.fx_units() {
            return Err(DeckRefusal::MissingFxUnit { unit });
        }
        match change {
            DeckFxChange::Param { change, .. } if !self.render.accepts_fx(unit, *change) => {
                Err(DeckRefusal::RefusedFxParam { unit })
            }
            _ => Ok(()),
        }
    }
}
